//! Behavior tests for the MCAP adapter, driven by real MCAP files written with the `mcap` crate.

use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;

use veridex_core::adapter::mcap::McapAdapter;
use veridex_core::adapter::{
    default_registry, Adapter, Coverage, Detection, IngestError, IngestOptions, Source,
};
use veridex_core::cdm::{Modality, ProvenanceClass};
use veridex_core::check::Check;
use veridex_core::checks::autonomy::{RigSync, SequenceComplete};
use veridex_core::checks::temporal::ClockSkew;

/// One channel's messages: (schema_name, topic, message_encoding, log_times_ns).
struct Chan {
    schema: &'static str,
    topic: &'static str,
    times: Vec<u64>,
}

/// Build an in-memory MCAP file from the given channels and return its bytes.
fn build_mcap(channels: &[Chan]) -> Vec<u8> {
    build_mcap_payload(channels, b"payload")
}

/// Like [`build_mcap`], but every message carries `payload` as its data bytes — so tests can vary
/// frame *content* while holding structure (channels, timestamps) fixed.
fn build_mcap_payload(channels: &[Chan], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut writer = mcap::Writer::new(Cursor::new(&mut out)).expect("writer");
        for chan in channels {
            let schema_id = writer
                .add_schema(chan.schema, "ros2msg", b"")
                .expect("add schema");
            let channel_id = writer
                .add_channel(schema_id, chan.topic, "cdr", &BTreeMap::new())
                .expect("add channel");
            for (seq, &t) in chan.times.iter().enumerate() {
                writer
                    .write_to_known_channel(
                        &mcap::records::MessageHeader {
                            channel_id,
                            sequence: seq as u32,
                            log_time: t,
                            publish_time: t,
                        },
                        payload,
                    )
                    .expect("write message");
            }
        }
        writer.finish().expect("finish");
    }
    out
}

fn write_temp_mcap(bytes: &[u8]) -> tempfile::TempPath {
    use std::io::Write;
    let mut f = tempfile::Builder::new()
        .suffix(".mcap")
        .tempfile()
        .expect("temp file");
    f.write_all(bytes).expect("write");
    f.flush().expect("flush");
    f.into_temp_path()
}

#[test]
fn detects_mcap_by_extension() {
    let a = McapAdapter;
    assert_eq!(
        a.detect(&Source::Local("recording.mcap".into())),
        Detection::Yes {
            version: Some("0".into())
        }
    );
    assert_eq!(
        a.detect(&Source::Local("data.parquet".into())),
        Detection::No
    );
}

#[test]
fn maps_channels_to_streams_and_messages_to_frames() {
    let bytes = build_mcap(&[
        Chan {
            schema: "sensor_msgs/msg/Image",
            topic: "/camera/image",
            times: vec![0, 33_000_000, 66_000_000],
        },
        Chan {
            schema: "sensor_msgs/msg/JointState",
            topic: "/joint_states",
            times: vec![0, 20_000_000, 40_000_000, 60_000_000],
        },
    ]);
    let path = write_temp_mcap(&bytes);

    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");

    let d = &ingested.dataset;
    assert_eq!(d.episodes.len(), 1, "MCAP maps to a single episode");
    let ep = &d.episodes[0];
    assert_eq!(ep.streams.len(), 2);

    // Streams are canonicalized by name; find by topic.
    let cam = ep
        .streams
        .iter()
        .find(|s| s.name == "/camera/image")
        .unwrap();
    assert_eq!(cam.modality, Modality::Video);
    assert_eq!(cam.frames.len(), 3);
    assert_eq!(cam.clock_id, "mcap-log");
    assert_eq!(cam.frames[1].ts, 33_000_000);

    let joints = ep
        .streams
        .iter()
        .find(|s| s.name == "/joint_states")
        .unwrap();
    assert_eq!(joints.modality, Modality::ScalarState);
    assert_eq!(joints.frames.len(), 4);

    // Episode envelope spans all messages.
    assert_eq!(ep.start_ts, Some(0));
    assert_eq!(ep.end_ts, Some(66_000_000));
}

#[test]
fn av_rig_message_types_map_to_the_autonomy_modalities() {
    // A ROS 2 autonomy rig: LiDAR, IMU, GNSS, ego-odometry, and a CAN channel. Each schema name must
    // classify to its rig modality (A1), not fall back to the generic ScalarState.
    let bytes = build_mcap(&[
        Chan {
            schema: "sensor_msgs/msg/PointCloud2",
            topic: "/lidar/points",
            times: vec![0, 100_000_000],
        },
        Chan {
            schema: "sensor_msgs/msg/Imu",
            topic: "/imu/data",
            times: vec![0, 10_000_000],
        },
        Chan {
            schema: "sensor_msgs/msg/NavSatFix",
            topic: "/gps/fix",
            times: vec![0, 200_000_000],
        },
        Chan {
            schema: "nav_msgs/msg/Odometry",
            topic: "/odom",
            times: vec![0, 50_000_000],
        },
        Chan {
            schema: "can_msgs/msg/Frame",
            topic: "/can/rx",
            times: vec![0, 5_000_000],
        },
    ]);
    let path = write_temp_mcap(&bytes);

    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");
    let ep = &ingested.dataset.episodes[0];
    let modality = |name: &str| {
        ep.streams
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("stream {name} missing"))
            .modality
    };
    assert_eq!(modality("/lidar/points"), Modality::PointCloud);
    assert_eq!(modality("/imu/data"), Modality::Imu);
    assert_eq!(modality("/gps/fix"), Modality::Gnss);
    assert_eq!(modality("/odom"), Modality::EgoPose);
    assert_eq!(modality("/can/rx"), Modality::CanSignal);
}

#[test]
fn an_injected_single_sensor_sync_drift_is_flagged_on_an_av_rig() {
    // A rig where camera/LiDAR/GNSS span ~1.0 s but the IMU is cut to ~0.70 s — a single-sensor sync
    // drift of ~0.30 s. The duration-based cross-stream skew check must flag it and name the IMU.
    let bytes = build_mcap(&[
        Chan {
            schema: "sensor_msgs/msg/Image",
            topic: "/camera/image",
            times: (0..31).map(|i| i * 33_000_000).collect(),
        },
        Chan {
            schema: "sensor_msgs/msg/PointCloud2",
            topic: "/lidar/points",
            times: (0..11).map(|i| i * 100_000_000).collect(),
        },
        Chan {
            schema: "sensor_msgs/msg/NavSatFix",
            topic: "/gps/fix",
            times: (0..11).map(|i| i * 100_000_000).collect(),
        },
        Chan {
            schema: "sensor_msgs/msg/Imu",
            topic: "/imu/data",
            times: (0..101).map(|i| i * 7_000_000).collect(),
        },
    ]);
    let path = write_temp_mcap(&bytes);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");

    // This is a rig (4 AV-native sensors), so the rig-wide check reports the drift as a single
    // finding naming the drifted IMU...
    let rig = RigSync::default().run(&ingested.dataset);
    assert_eq!(
        rig.len(),
        1,
        "one rig-wide sync finding, not O(n^2) pairwise"
    );
    assert_eq!(rig[0].code, "AUTONOMY.RIG_SYNC");
    assert!(
        rig[0].message.contains("/imu/data"),
        "the drifted sensor must be named: {}",
        rig[0].message
    );
    // ...and the pairwise clock-skew check stays quiet on a rig (RigSync supersedes it).
    assert!(
        ClockSkew::default().run(&ingested.dataset).is_empty(),
        "pairwise CLOCK_SKEW must not double-report on a rig"
    );
}

#[test]
fn header_library_is_extracted_as_recorder_provenance() {
    // The `mcap` writer stamps its library into the header; the adapter surfaces it as honest
    // `recorder` provenance (class Known) and as `mcap_library` dataset metadata.
    let bytes = build_mcap(&[Chan {
        schema: "sensor_msgs/msg/Image",
        topic: "/cam",
        times: vec![0, 1],
    }]);
    let path = write_temp_mcap(&bytes);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");

    let recorder = ingested
        .dataset
        .provenance
        .iter()
        .flat_map(|r| &r.elements)
        .find(|e| e.key == "recorder")
        .expect("recorder provenance extracted from header");
    assert!(recorder.value.as_deref().unwrap_or("").contains("mcap"));
    assert!(ingested
        .dataset
        .metadata
        .iter()
        .any(|(k, _)| k == "mcap_library"));
    assert!(ingested
        .report
        .mapped_fields
        .iter()
        .any(|f| f.contains("header.library -> provenance.recorder")));
}

/// Build an MCAP carrying one channel plus a Metadata record and a calibration Attachment, to
/// exercise the richer provenance extraction.
fn build_mcap_with_provenance() -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut w = mcap::Writer::new(Cursor::new(&mut out)).expect("writer");
        let schema = w
            .add_schema("sensor_msgs/msg/Image", "ros2msg", b"")
            .unwrap();
        let chan = w
            .add_channel(schema, "/cam", "cdr", &BTreeMap::new())
            .unwrap();
        for (seq, &t) in [0u64, 1].iter().enumerate() {
            w.write_to_known_channel(
                &mcap::records::MessageHeader {
                    channel_id: chan,
                    sequence: seq as u32,
                    log_time: t,
                    publish_time: t,
                },
                b"payload",
            )
            .unwrap();
        }
        let mut meta = BTreeMap::new();
        meta.insert("license".to_string(), "CC-BY-4.0".to_string());
        meta.insert("sensor".to_string(), "ZED2i".to_string());
        meta.insert("operator".to_string(), "alice".to_string());
        meta.insert("site".to_string(), "lab-3".to_string()); // not a known provenance key
        w.write_metadata(&mcap::records::Metadata {
            name: "recording_info".to_string(),
            metadata: meta,
        })
        .expect("write metadata");
        w.attach(&mcap::Attachment {
            log_time: 0,
            create_time: 0,
            name: "calibration.yaml".to_string(),
            media_type: "application/yaml".to_string(),
            data: (b"" as &[u8]).into(),
        })
        .expect("attach");
        w.finish().expect("finish");
    }
    out
}

#[test]
fn metadata_records_and_attachments_become_provenance() {
    let path = write_temp_mcap(&build_mcap_with_provenance());
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");
    let elem = |key: &str| {
        ingested
            .dataset
            .provenance
            .iter()
            .flat_map(|r| &r.elements)
            .find(|e| e.key == key)
            .cloned()
    };
    let prov = |key: &str| elem(key).and_then(|e| e.value.clone());

    // Well-known metadata keys map to typed provenance (class Known).
    assert_eq!(prov("license").as_deref(), Some("CC-BY-4.0"));
    assert_eq!(prov("sensor").as_deref(), Some("ZED2i"));
    assert_eq!(prov("annotator").as_deref(), Some("alice")); // "operator" → annotator
                                                             // The calibration attachment supplies the calibration element.
    assert_eq!(prov("calibration").as_deref(), Some("calibration.yaml"));
    // It is inferred from the attachment *name*, not extracted content, so it's Asserted, not Known.
    assert_eq!(
        elem("calibration").map(|e| e.class),
        Some(veridex_core::cdm::ProvenanceClass::Asserted)
    );
    assert_eq!(
        elem("license").map(|e| e.class),
        Some(veridex_core::cdm::ProvenanceClass::Known)
    );

    // Every metadata key/value is preserved (even the non-mapped "site").
    assert!(ingested
        .dataset
        .metadata
        .iter()
        .any(|(k, v)| k == "mcap_meta.recording_info.site" && v == "lab-3"));
}

#[test]
fn report_declares_fidelity_and_omissions() {
    let bytes = build_mcap(&[Chan {
        schema: "sensor_msgs/msg/Image",
        topic: "/cam",
        times: vec![0, 1],
    }]);
    let path = write_temp_mcap(&bytes);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");

    let r = &ingested.report;
    assert_eq!(r.format_id, "mcap");
    assert_eq!(r.coverage, Coverage::Full);
    assert!(!r.mapped_fields.is_empty());
    // The message bytes are fingerprinted into the frame content hash — disclosed as mapped.
    assert!(r.mapped_fields.iter().any(|m| m.contains("content_hash")));
    // MCAP has no episode concept or declared rates — these must be disclosed as omitted.
    assert!(r.omitted_fields.iter().any(|f| f.contains("episode")));
    assert!(r.omitted_fields.iter().any(|f| f.contains("rate")));
    // publish_time / sequence exist in MCAP but not in the CDM.
    assert!(r
        .unmapped_fields
        .iter()
        .any(|u| u.source_path.contains("publish_time")));
}

#[test]
fn ingested_mcap_flows_through_the_engine() {
    // Camera spans 1000 ms, robot 1500 ms, both recorded at 100 Hz => a clock-skew error via the
    // standard engine. The cadence matters: the span comparison allows for each stream's own sampling
    // period, so two-frame streams could not evidence the drift.
    let dense = |span_ns: i64| -> Vec<u64> {
        (0..=(span_ns / 10_000_000))
            .map(|i| (i * 10_000_000) as u64)
            .collect()
    };
    let bytes = build_mcap(&[
        Chan {
            schema: "sensor_msgs/msg/Image",
            topic: "/cam",
            times: dense(1_000_000_000),
        },
        Chan {
            schema: "sensor_msgs/msg/JointState",
            topic: "/robot",
            times: dense(1_500_000_000),
        },
    ]);
    let path = write_temp_mcap(&bytes);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");

    let engine = veridex_core::checks::default_engine().unwrap();
    let hash = veridex_core::content_hash(&ingested.dataset);
    let verdict = engine.run(&ingested.dataset, hash, &veridex_core::RunConfig::default());
    assert!(verdict
        .findings
        .iter()
        .any(|f| f.code == "TEMPORAL.CLOCK_SKEW"));
}

#[test]
fn a_late_starting_channel_trips_start_offset_not_clock_skew() {
    // Both channels span the same 1000 ms, but the robot comes online 300 ms late. All MCAP channels
    // share the `mcap-log` clock, so the diverging start is a START_OFFSET; equal durations mean no
    // CLOCK_SKEW. Proves the shared-clock assignment makes START_OFFSET reachable end-to-end.
    let bytes = build_mcap(&[
        Chan {
            schema: "sensor_msgs/msg/Image",
            topic: "/cam",
            times: vec![0, 1_000_000_000],
        },
        Chan {
            schema: "sensor_msgs/msg/JointState",
            topic: "/robot",
            times: vec![300_000_000, 1_300_000_000],
        },
    ]);
    let path = write_temp_mcap(&bytes);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");

    let engine = veridex_core::checks::default_engine().unwrap();
    let hash = veridex_core::content_hash(&ingested.dataset);
    let verdict = engine.run(&ingested.dataset, hash, &veridex_core::RunConfig::default());
    assert!(verdict
        .findings
        .iter()
        .any(|f| f.code == "TEMPORAL.START_OFFSET"));
    assert!(
        !verdict
            .findings
            .iter()
            .any(|f| f.code == "TEMPORAL.CLOCK_SKEW"),
        "equal durations must not trip clock skew"
    );
}

#[test]
fn re_ingesting_the_same_bytes_yields_the_same_content_hash() {
    let bytes = build_mcap(&[Chan {
        schema: "sensor_msgs/msg/JointState",
        topic: "/j",
        times: vec![0, 10, 20],
    }]);
    let p1 = write_temp_mcap(&bytes);
    let p2 = write_temp_mcap(&bytes);
    // Content hash is over the CDM, which uses file_stem as the id; use the same stem by design of
    // the test: different temp names differ, so compare the episodes/streams structure via a
    // normalized id instead.
    let mut a = McapAdapter
        .ingest(&Source::Local(p1.to_path_buf()), &IngestOptions::default())
        .unwrap()
        .dataset;
    let mut b = McapAdapter
        .ingest(&Source::Local(p2.to_path_buf()), &IngestOptions::default())
        .unwrap()
        .dataset;
    a.id = "fixed".into();
    b.id = "fixed".into();
    assert_eq!(
        veridex_core::content_hash(&a),
        veridex_core::content_hash(&b)
    );
}

#[test]
fn frames_carry_a_content_hash_of_the_message_bytes() {
    let bytes = build_mcap(&[Chan {
        schema: "sensor_msgs/msg/JointState",
        topic: "/j",
        times: vec![0, 10, 20],
    }]);
    let path = write_temp_mcap(&bytes);
    let d = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .unwrap()
        .dataset;
    // Every frame is fingerprinted, and identical message bytes hash identically.
    let hashes: Vec<[u8; 32]> = d.episodes[0].streams[0]
        .frames
        .iter()
        .map(|f| {
            f.value_ref
                .content_hash
                .expect("frame carries a content hash")
        })
        .collect();
    assert_eq!(hashes.len(), 3);
    assert!(
        hashes.iter().all(|h| *h == hashes[0]),
        "same payload → same hash"
    );
}

#[test]
fn different_frame_content_changes_the_cdm_hash() {
    // Structure held fixed (same channels + timestamps); only the message payload differs. Because
    // frames now carry a content hash that feeds canonicalization, the CDM content hash must differ —
    // so a tampered recording can no longer verify against a certificate bound to the original.
    let chans = [Chan {
        schema: "sensor_msgs/msg/JointState",
        topic: "/j",
        times: vec![0, 10, 20],
    }];
    let p1 = write_temp_mcap(&build_mcap_payload(&chans, b"original"));
    let p2 = write_temp_mcap(&build_mcap_payload(&chans, b"tampered"));
    let mut a = McapAdapter
        .ingest(&Source::Local(p1.to_path_buf()), &IngestOptions::default())
        .unwrap()
        .dataset;
    let mut b = McapAdapter
        .ingest(&Source::Local(p2.to_path_buf()), &IngestOptions::default())
        .unwrap()
        .dataset;
    // Normalize the id (from the temp file stem) so only frame content differs.
    a.id = "fixed".into();
    b.id = "fixed".into();
    assert_ne!(
        veridex_core::content_hash(&a),
        veridex_core::content_hash(&b),
        "differing frame content must change the CDM hash"
    );
}

#[test]
fn a_frame_dropping_sensor_is_flagged_incomplete_end_to_end() {
    // A rig where LiDAR and GNSS record 20 steady 100 ms ticks, but the IMU (nominally 100 ms too)
    // loses 5 of its 20 messages — a 25% aggregate drop with no single huge gap. The messages that
    // did arrive keep the numbers the publisher gave them, holes and all, which is what a real
    // dropping transport leaves behind: renumbering them 0..14 would describe a publisher that never
    // sent those five, which is a different thing entirely and the one shape no recorder produces.
    let full: Vec<(u32, u64)> = (0..20u32).map(|i| (i, i as u64 * 100_000_000)).collect();
    let dropped: Vec<(u32, u64)> = full
        .iter()
        .filter(|(i, _)| ![3u32, 7, 11, 15, 17].contains(i))
        .copied()
        .collect();
    let mut out = Vec::new();
    {
        let mut writer = mcap::Writer::new(Cursor::new(&mut out)).expect("writer");
        for (schema, topic, msgs) in [
            ("sensor_msgs/msg/PointCloud2", "/lidar/points", &full),
            ("sensor_msgs/msg/NavSatFix", "/gps/fix", &full),
            ("sensor_msgs/msg/Imu", "/imu/data", &dropped),
        ] {
            let schema_id = writer.add_schema(schema, "ros2msg", b"").expect("schema");
            let channel_id = writer
                .add_channel(schema_id, topic, "cdr", &BTreeMap::new())
                .expect("channel");
            for (seq, t) in msgs {
                writer
                    .write_to_known_channel(
                        &mcap::records::MessageHeader {
                            channel_id,
                            sequence: *seq,
                            log_time: *t,
                            publish_time: *t,
                        },
                        b"payload",
                    )
                    .expect("write");
            }
        }
        writer.finish().expect("finish");
    }
    let path = write_temp_mcap(&out);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");
    let f = SequenceComplete::default().run(&ingested.dataset);
    assert_eq!(f.len(), 1, "only the dropping sensor is flagged: {f:?}");
    // Counted from the publisher's numbering, not estimated from the cadence: the numbers are
    // there, so the estimate never runs on this stream.
    assert_eq!(f[0].code, "AUTONOMY.SEQUENCE_DROPPED");
    assert!(
        f[0].message.contains("/imu/data"),
        "names the incomplete sensor: {}",
        f[0].message
    );
    assert!(
        f[0].message.contains("numbered 20") && f[0].message.contains("holds 15"),
        "reports the count, not a fraction alone: {}",
        f[0].message
    );
}

#[test]
fn without_a_publishers_numbering_the_cadence_estimate_still_answers() {
    // The same rig from a publisher that never used `sequence`. Nothing counted the messages, so the
    // check falls back to what the timing implies — which is the whole reason that estimate exists,
    // and why it must not be removed now that a measurement is available for some sources.
    let full: Vec<u64> = (0..20).map(|i| i * 100_000_000).collect();
    let dropped: Vec<u64> = full
        .iter()
        .enumerate()
        .filter(|(i, _)| ![3usize, 7, 11, 15, 17].contains(i))
        .map(|(_, t)| *t)
        .collect();
    let mut out = Vec::new();
    {
        let mut writer = mcap::Writer::new(Cursor::new(&mut out)).expect("writer");
        for (schema, topic, times) in [
            ("sensor_msgs/msg/PointCloud2", "/lidar/points", &full),
            ("sensor_msgs/msg/NavSatFix", "/gps/fix", &full),
            ("sensor_msgs/msg/Imu", "/imu/data", &dropped),
        ] {
            let schema_id = writer.add_schema(schema, "ros2msg", b"").expect("schema");
            let channel_id = writer
                .add_channel(schema_id, topic, "cdr", &BTreeMap::new())
                .expect("channel");
            for t in times {
                writer
                    .write_to_known_channel(
                        &mcap::records::MessageHeader {
                            channel_id,
                            sequence: 0, // the field left at its default
                            log_time: *t,
                            publish_time: *t,
                        },
                        b"payload",
                    )
                    .expect("write");
            }
        }
        writer.finish().expect("finish");
    }
    let path = write_temp_mcap(&out);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");
    let f = SequenceComplete::default().run(&ingested.dataset);
    assert_eq!(f.len(), 1, "only the dropping sensor is flagged: {f:?}");
    assert_eq!(f[0].code, "AUTONOMY.SEQUENCE_COMPLETE");
    assert!(
        f[0].message.contains("/imu/data"),
        "names the incomplete sensor: {}",
        f[0].message
    );
}

// ---- ROS message-body decode (CDR) end-to-end ----

/// A minimal CDR (little-endian, ROS 2 default) writer for building message-body fixtures.
struct Cdr {
    buf: Vec<u8>,
}
impl Cdr {
    fn new() -> Cdr {
        Cdr {
            buf: vec![0x00, 0x01, 0x00, 0x00],
        }
    }
    fn align(&mut self, n: usize) {
        while (self.buf.len() - 4) % n != 0 {
            self.buf.push(0);
        }
    }
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn u32(&mut self, v: u32) {
        self.align(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.align(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn f64(&mut self, v: f64) {
        self.align(8);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn string(&mut self, s: &str) {
        self.u32((s.len() + 1) as u32);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
    }
    fn header(&mut self, frame: &str) {
        self.u32(0);
        self.u32(0);
        self.string(frame);
    }
}

/// Build an MCAP where each channel carries one custom-payload message at t=0.
fn build_mcap_one_shot(channels: &[(&str, &str, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut w = mcap::Writer::new(Cursor::new(&mut out)).expect("writer");
        for (schema, topic, payload) in channels {
            let sid = w.add_schema(schema, "ros2msg", b"").unwrap();
            let cid = w.add_channel(sid, topic, "cdr", &BTreeMap::new()).unwrap();
            w.write_to_known_channel(
                &mcap::records::MessageHeader {
                    channel_id: cid,
                    sequence: 0,
                    log_time: 0,
                    publish_time: 0,
                },
                payload,
            )
            .unwrap();
        }
        w.finish().unwrap();
    }
    out
}

/// A complete `sensor_msgs/msg/PointCloud2` body: header, `height`/`width`, four `PointField`s, and
/// the `is_bigendian`/`point_step`/`row_step`/`data` tail.
///
/// The tail is what makes it a cloud rather than a prefix that looks like one. The point-count
/// decode checks the message's own length invariants — `row_step` covers a row of `width` points and
/// `data` is `row_step × height` bytes — precisely so a stubbed or mislabelled body cannot be read
/// as a real count, so a fixture that stops after the fields is not a `PointCloud2` and must not be
/// used to prove anything about counts.
fn point_cloud2(height: u32, width: u32) -> Vec<u8> {
    point_cloud2_record(
        height,
        width,
        &[("x", 7), ("y", 7), ("z", 7), ("intensity", 7)],
    )
}

/// The same `PointCloud2`, with the per-point record spelled out: `(name, datatype)` per field, each
/// four bytes wide and laid out in order. Lets a test write the layouts a real publisher gets wrong
/// — the coordinates under another spelling, a datatype outside the eight the message defines, one
/// name used twice — without touching anything else about the message.
fn point_cloud2_record(height: u32, width: u32, fields: &[(&str, u8)]) -> Vec<u8> {
    let point_step: u32 = 4 * fields.len() as u32;
    let mut pc = Cdr::new();
    pc.header("lidar");
    pc.u32(height);
    pc.u32(width);
    pc.u32(fields.len() as u32);
    for (i, (name, datatype)) in fields.iter().enumerate() {
        pc.string(name);
        pc.u32(i as u32 * 4);
        pc.u8(*datatype);
        pc.u32(1);
    }
    pc.u8(0); // is_bigendian
    pc.u32(point_step);
    let row_step = point_step * width;
    pc.u32(row_step);
    let data_len = row_step * height;
    pc.u32(data_len);
    pc.buf.resize(pc.buf.len() + data_len as usize, 0);
    pc.buf
}

/// The same record, with the byte offset of each field chosen by the caller — so a test can write a
/// record whose fields *share* bytes, which is the one layout fault the offsets alone can express.
fn point_cloud2_record_at(
    height: u32,
    width: u32,
    fields: &[(&str, u8, u32)],
    point_step: u32,
) -> Vec<u8> {
    let mut pc = Cdr::new();
    pc.header("lidar");
    pc.u32(height);
    pc.u32(width);
    pc.u32(fields.len() as u32);
    for (name, datatype, offset) in fields {
        pc.string(name);
        pc.u32(*offset);
        pc.u8(*datatype);
        pc.u32(1);
    }
    pc.u8(0); // is_bigendian
    pc.u32(point_step);
    let row_step = point_step * width;
    pc.u32(row_step);
    let data_len = row_step * height;
    pc.u32(data_len);
    pc.buf.resize(pc.buf.len() + data_len as usize, 0);
    pc.buf
}

/// Runs the standard catalog over an MCAP holding `n` copies of one `PointCloud2` body, and returns
/// the findings. Every layout test needs the same four lines, and the point of each is the real
/// adapter plus the real engine: the claim is that everything *else* passes on these clouds.
fn layout_findings(body: Vec<u8>, copies: usize) -> Vec<veridex_core::check::Finding> {
    let messages: Vec<_> = (0..copies)
        .map(|_| ("sensor_msgs/msg/PointCloud2", "/lidar/points", body.clone()))
        .collect();
    let bytes = build_mcap_one_shot(&messages);
    let path = write_temp_mcap(&bytes);
    let d = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest")
        .dataset;
    let engine = veridex_core::checks::default_engine().expect("the standard catalog");
    let hash = veridex_core::content_hash(&d);
    engine
        .run(&d, hash, &veridex_core::RunConfig::default())
        .findings
}

#[test]
fn a_cloud_whose_coordinates_are_not_named_x_y_z_is_caught_end_to_end() {
    // A publisher that spelled the coordinate fields `X`, `Y`, `Z`. The cloud is well-formed in
    // every other respect — the stride covers the record, the payload is the length it declares,
    // every sweep carries its thousand points at the sensor's cadence — so the density check, the
    // decode check and both timing families pass, and before this check nothing in the report
    // mentioned that no loader can find the geometry.
    let findings = layout_findings(
        point_cloud2_record(1, 1000, &[("X", 7), ("Y", 7), ("Z", 7), ("intensity", 7)]),
        2,
    );
    let geom: Vec<_> = findings
        .iter()
        .filter(|f| f.code == "AUTONOMY.POINT_CLOUD_NO_GEOMETRY")
        .collect();
    assert_eq!(geom.len(), 1, "{findings:?}");
    let msg = &geom[0].message;
    assert!(msg.contains("/lidar/points"), "{msg}");
    // The cause, named: the data is there under another spelling, which is a republish rather than
    // a re-record.
    assert!(msg.contains("`X`, `Y`, `Z`"), "{msg}");
    // And the point of the check: the clouds themselves are healthy, so nothing else says anything.
    assert!(
        !findings
            .iter()
            .any(|f| f.code.starts_with("AUTONOMY.POINT_CLOUD_EMPTY")
                || f.code == "AUTONOMY.POINT_CLOUD_UNMEASURED"),
        "{findings:?}"
    );
}

#[test]
fn a_cloud_field_with_a_datatype_nothing_can_size_is_caught_end_to_end() {
    // `PointField.datatype` of 9 — outside the eight the message defines. The coordinates are named
    // correctly and the payload is present; what is unreadable is the record's own width, so the
    // bytes cannot be split into points at all. The point-count decoder already declined such a
    // body (it cannot compute the stride either), which left the density family abstaining with no
    // stated cause; this is the finding that states it.
    let findings = layout_findings(
        point_cloud2_record(1, 1000, &[("x", 7), ("y", 7), ("z", 9)]),
        2,
    );
    let untyped: Vec<_> = findings
        .iter()
        .filter(|f| f.code == "AUTONOMY.POINT_CLOUD_FIELD_UNTYPED")
        .collect();
    assert_eq!(untyped.len(), 1, "{findings:?}");
    assert!(untyped[0].message.contains("`z`"), "{}", untyped[0].message);
    // The geometry is named, so the record is not accused of missing it.
    assert!(
        !findings
            .iter()
            .any(|f| f.code == "AUTONOMY.POINT_CLOUD_NO_GEOMETRY"),
        "{findings:?}"
    );
}

#[test]
fn a_cloud_that_declares_one_field_twice_is_caught_end_to_end() {
    // Two `intensity` fields in one record. Both are inside the stride and neither overlaps the
    // other, so the message satisfies every invariant the point-count decoder checks and the cloud
    // reads as healthy — while a consumer resolving `intensity` by name reaches one of the two
    // columns and cannot address the other, and which one is up to the library.
    let findings = layout_findings(
        point_cloud2_record(
            1,
            1000,
            &[
                ("x", 7),
                ("y", 7),
                ("z", 7),
                ("intensity", 7),
                ("intensity", 7),
            ],
        ),
        2,
    );
    let dup: Vec<_> = findings
        .iter()
        .filter(|f| f.code == "AUTONOMY.POINT_CLOUD_DUPLICATE_FIELD")
        .collect();
    assert_eq!(dup.len(), 1, "{findings:?}");
    assert!(dup[0].message.contains("`intensity`"), "{}", dup[0].message);
    assert_eq!(dup[0].severity, veridex_core::check::Severity::Warning);
}

#[test]
fn a_cloud_whose_fields_read_the_same_bytes_is_caught_end_to_end() {
    // `intensity` starts two bytes into `z`'s float32. Every invariant the point-count decoder
    // checks still holds — the fields are inside the stride, the row and data lengths agree, the
    // bytes are there — and the record's names, dtypes, order and point count are all exactly what
    // a correct cloud declares. One of the two columns is the other's bytes, and nothing but the
    // offsets can say so.
    //
    // Run through the real adapter and the real engine, because the claim is that everything *else*
    // passes: before this, the reader declined the body outright and the cloud was reported as one
    // whose bytes the recording lost.
    let findings = layout_findings(
        point_cloud2_record_at(
            1,
            1000,
            &[("x", 7, 0), ("y", 7, 4), ("z", 7, 8), ("intensity", 7, 10)],
            16,
        ),
        2,
    );
    let overlap: Vec<_> = findings
        .iter()
        .filter(|f| f.code == "AUTONOMY.POINT_FIELDS_OVERLAP")
        .collect();
    assert_eq!(overlap.len(), 1, "{findings:?}");
    assert_eq!(overlap[0].severity, veridex_core::check::Severity::Error);
    assert!(
        overlap[0].message.contains("`intensity` and `z`"),
        "the pair is named, in a stable order: {}",
        overlap[0].message
    );
    // And the cloud is otherwise read: the body decoded, so nothing reports it as lost bytes and
    // the point count reached the CDM.
    for code in [
        "AUTONOMY.MESSAGE_BODY_UNDECODED",
        "AUTONOMY.POINT_CLOUD_EMPTY",
        "AUTONOMY.POINT_CLOUD_NO_GEOMETRY",
    ] {
        assert!(
            !findings.iter().any(|f| f.code == code),
            "{code} must not fire on a cloud whose only fault is its offsets: {findings:?}"
        );
    }

    // A record whose fields merely sit side by side, with padding, is silent — the ordinary case.
    let padded = layout_findings(
        point_cloud2_record_at(
            1,
            1000,
            &[("x", 7, 0), ("y", 7, 4), ("z", 7, 8), ("intensity", 7, 16)],
            20,
        ),
        2,
    );
    assert!(
        !padded
            .iter()
            .any(|f| f.code == "AUTONOMY.POINT_FIELDS_OVERLAP"),
        "{padded:?}"
    );
}

#[test]
fn a_cloud_that_declares_no_point_record_at_all_is_caught_end_to_end() {
    // `fields` of length zero: a publisher that filled in the dimensions and the payload and never
    // described what a point is. The bytes are there and nothing can be read out of them.
    let findings = layout_findings(point_cloud2_record(1, 0, &[]), 2);
    let geom: Vec<_> = findings
        .iter()
        .filter(|f| f.code == "AUTONOMY.POINT_CLOUD_NO_GEOMETRY")
        .collect();
    assert_eq!(geom.len(), 1, "{findings:?}");
    assert!(
        geom[0].message.contains("declares no fields at all"),
        "{}",
        geom[0].message
    );
}

#[test]
fn a_lidar_that_published_only_empty_clouds_is_caught_end_to_end() {
    // The same well-formed `PointCloud2` the working fixture writes, with `width` of zero: the
    // schema, the frame, the timestamps and the rate of a healthy LiDAR and no points. Run through
    // the real adapter and the real engine, because the whole claim is that everything *else*
    // passes on it — a unit test on a hand-built CDM cannot show that.
    let bytes = build_mcap_one_shot(&[
        (
            "sensor_msgs/msg/PointCloud2",
            "/lidar/points",
            point_cloud2(1, 0),
        ),
        (
            "sensor_msgs/msg/PointCloud2",
            "/lidar/points",
            point_cloud2(1, 0),
        ),
    ]);
    let path = write_temp_mcap(&bytes);
    let d = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest")
        .dataset;

    let counts = d.episodes[0].streams[0]
        .observed_point_counts
        .expect("point counts decoded");
    assert_eq!(counts.message_count, 2);
    assert_eq!(counts.empty, 2);
    assert_eq!(counts.max, 0);

    let engine = veridex_core::checks::default_engine().expect("the standard catalog");
    let hash = veridex_core::content_hash(&d);
    let verdict = engine.run(&d, hash, &veridex_core::RunConfig::default());
    let empty: Vec<_> = verdict
        .findings
        .iter()
        .filter(|f| f.code == "AUTONOMY.POINT_CLOUD_EMPTY")
        .collect();
    assert_eq!(empty.len(), 1, "{:?}", verdict.findings);
    assert!(
        empty[0].message.contains("/lidar/points"),
        "{}",
        empty[0].message
    );
}

#[test]
fn a_lidar_whose_bodies_did_not_survive_the_recording_is_not_graded_on_the_survivors() {
    // The defect, end to end through the real adapter and the real engine: the point count is
    // believed only when a message's own length invariants hold, and a body that fails them was
    // dropped without trace. So a stream of five sweeps, four of them cut short of the payload they
    // declare, summarized the one that survived -- a full cloud -- and the whole report said
    // nothing about `/lidar/points` at all. Every other family still passes on it, which is why a
    // unit test on a hand-built CDM cannot show this.
    let whole = point_cloud2(1, 1024);
    let cut = {
        let mut b = point_cloud2(1, 1024);
        b.truncate(b.len() - 64); // short of the `data` bytes the header declares
        b
    };
    let bytes = build_mcap_one_shot(&[
        ("sensor_msgs/msg/PointCloud2", "/lidar/points", whole),
        ("sensor_msgs/msg/PointCloud2", "/lidar/points", cut.clone()),
        ("sensor_msgs/msg/PointCloud2", "/lidar/points", cut.clone()),
        ("sensor_msgs/msg/PointCloud2", "/lidar/points", cut.clone()),
        ("sensor_msgs/msg/PointCloud2", "/lidar/points", cut),
    ]);
    let path = write_temp_mcap(&bytes);
    let d = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest")
        .dataset;

    let counts = d.episodes[0].streams[0]
        .observed_point_counts
        .expect("point counts decoded");
    // What the CDM said, and all it said: one message, full, clean.
    assert_eq!(counts.message_count, 1);
    assert_eq!(counts.empty, 0);
    // What it now also says, beside that summary: five bodies were tried and four did not decode.
    let decodes = d.episodes[0].streams[0]
        .observed_body_decodes
        .expect("body decodes recorded");
    assert_eq!(decodes.attempted, 5);
    assert_eq!(decodes.failed, 4);

    let engine = veridex_core::checks::default_engine().expect("the standard catalog");
    let hash = veridex_core::content_hash(&d);
    let verdict = engine.run(&d, hash, &veridex_core::RunConfig::default());
    let undecoded: Vec<_> = verdict
        .findings
        .iter()
        .filter(|f| f.code == "AUTONOMY.MESSAGE_BODY_UNDECODED")
        .collect();
    assert_eq!(undecoded.len(), 1, "{:?}", verdict.findings);
    assert!(
        undecoded[0].message.contains("/lidar/points"),
        "{}",
        undecoded[0].message
    );
    // Not the abstention: the source states a count per message and this run read them. Saying the
    // stream "carries no per-message point count" would send the reader to a format that reads more,
    // about a stream that was read.
    assert!(
        !verdict
            .findings
            .iter()
            .any(|f| f.code == "AUTONOMY.POINT_CLOUD_UNMEASURED"),
        "{:?}",
        verdict.findings
    );
}

#[test]
fn a_truncated_sweep_changes_the_content_hash() {
    // The rule the rest of the CDM follows: a field a check fails a stream on has to be bound, or a
    // certificate issued over the whole recording verifies against the truncated one. The two
    // datasets here differ in nothing else -- same topic, same schema, same message count, same
    // timestamps, same layout, and the surviving sweeps are byte-identical.
    let whole_body = point_cloud2(1, 1024);
    let mut cut_body = whole_body.clone();
    cut_body.truncate(cut_body.len() - 64);

    let ingest = |second: Vec<u8>| {
        let bytes = build_mcap_one_shot(&[
            (
                "sensor_msgs/msg/PointCloud2",
                "/lidar/points",
                point_cloud2(1, 1024),
            ),
            ("sensor_msgs/msg/PointCloud2", "/lidar/points", second),
        ]);
        let path = write_temp_mcap(&bytes);
        let d = McapAdapter
            .ingest(
                &Source::Local(path.to_path_buf()),
                &IngestOptions::default(),
            )
            .expect("ingest")
            .dataset;
        veridex_core::content_hash(&d)
    };

    assert_ne!(
        ingest(whole_body),
        ingest(cut_body),
        "a recording that lost a sweep's payload must not hash as the recording that kept it"
    );
}

/// Build a one-channel MCAP whose messages carry the given `(sequence, log_time)` pairs — so a test
/// can punch holes in the publisher's numbering while leaving the timeline evenly spaced.
fn build_mcap_numbered(schema: &str, topic: &str, msgs: &[(u32, u64)]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut writer = mcap::Writer::new(Cursor::new(&mut out)).expect("writer");
        let schema_id = writer.add_schema(schema, "ros2msg", b"").expect("schema");
        let channel_id = writer
            .add_channel(schema_id, topic, "cdr", &BTreeMap::new())
            .expect("channel");
        for (seq, t) in msgs {
            writer
                .write_to_known_channel(
                    &mcap::records::MessageHeader {
                        channel_id,
                        sequence: *seq,
                        log_time: *t,
                        publish_time: *t,
                    },
                    b"payload",
                )
                .expect("write");
        }
        writer.finish().expect("finish");
    }
    out
}

#[test]
fn a_hole_in_the_publishers_numbering_is_read_as_the_messages_it_lost() {
    // Every fifth message never reached the file, and the recorder wrote what did arrive on an
    // exactly even 10 Hz timeline — which is what a real dropping transport looks like once the
    // frames are buffered and flushed. The timing carries no trace of the loss at all; the
    // publisher's own counter carries all of it.
    let msgs: Vec<(u32, u64)> = (0..50u32)
        .filter(|i| i % 5 != 0)
        .enumerate()
        .map(|(n, i)| (i, n as u64 * 100_000_000))
        .collect();
    let path = write_temp_mcap(&build_mcap_numbered(
        "sensor_msgs/msg/PointCloud2",
        "/lidar/points",
        &msgs,
    ));
    let d = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest")
        .dataset;
    let q = d.episodes[0].streams[0]
        .observed_sequence
        .expect("the publisher numbered its messages");
    assert_eq!(q.message_count, 40);
    assert_eq!(q.missing, 9, "nine holes between the forty that arrived");
    assert_eq!(q.non_increasing, 0);
}

#[test]
fn a_publisher_that_never_used_the_counter_is_not_a_publisher_that_lost_everything() {
    // The other convention: `sequence` left at its default on every message. Reading that as
    // "n − 1 messages went missing" would invent a total loss out of an unused field.
    let msgs: Vec<(u32, u64)> = (0..10u64).map(|n| (0, n * 100_000_000)).collect();
    let path = write_temp_mcap(&build_mcap_numbered(
        "sensor_msgs/msg/PointCloud2",
        "/lidar/points",
        &msgs,
    ));
    let d = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest")
        .dataset;
    assert!(d.episodes[0].streams[0].observed_sequence.is_none());
}

#[test]
fn a_camera_losing_a_fifth_of_its_messages_moves_nothing_but_the_count() {
    // The demo rig twice: as recorded, and with a camera whose transport dropped one message in
    // five. The publisher numbered every one of them and the survivors keep the times they were
    // published at, which is what a real dropping transport leaves behind.
    //
    // The assertion is the whole claim of the measured path: the two reports differ by exactly one
    // finding. Nineteen percent of a camera is missing and not one timing check — rate, gap, jitter,
    // rig sync, start/end offset — notices, because none of them can: what is missing left no trace
    // in the timeline. Only the publisher's own count says so.
    let dir = tempfile::tempdir().expect("tempdir");
    let codes = |variant: &str| -> Vec<String> {
        let path = dir.path().join(format!("{variant}.mcap"));
        veridex_demo::mcap::write(&path, variant).expect("write the demo rig");
        let d = McapAdapter
            .ingest(&Source::Local(path.clone()), &IngestOptions::default())
            .expect("ingest")
            .dataset;
        let engine = veridex_core::checks::default_engine().expect("the standard catalog");
        let hash = veridex_core::content_hash(&d);
        let mut codes: Vec<String> = engine
            .run(&d, hash, &veridex_core::RunConfig::default())
            .findings
            .into_iter()
            .map(|f| f.code)
            .collect();
        codes.sort();
        codes
    };

    let healthy = codes("av");
    let lossy = codes("av-lossy-camera");
    let added: Vec<&String> = lossy.iter().filter(|c| !healthy.contains(c)).collect();
    let removed: Vec<&String> = healthy.iter().filter(|c| !lossy.contains(c)).collect();
    assert_eq!(
        added,
        ["AUTONOMY.SEQUENCE_DROPPED"].iter().collect::<Vec<_>>(),
        "losing a fifth of a camera must add exactly the finding that counts it"
    );
    assert!(
        removed.is_empty(),
        "and must take nothing away: {removed:?}"
    );
}

#[test]
fn a_calibration_channel_is_not_a_measurement_that_went_unread() {
    // The demo rig publishes a `CameraInfo` and a transform tree. Neither measures the world, and
    // both used to be typed `ScalarState` — the joint-position modality — so the statistical family
    // named them among the streams that might hold "a saturated actuator, a NaN, a stuck sensor",
    // burying the three streams that genuinely went unread in a list of five.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("av.mcap");
    veridex_demo::mcap::write(&path, "av").expect("write the demo rig");
    let d = McapAdapter
        .ingest(&Source::Local(path.clone()), &IngestOptions::default())
        .expect("ingest")
        .dataset;

    let modality_of = |name: &str| {
        d.episodes[0]
            .streams
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("stream {name}"))
            .modality
    };
    assert_eq!(
        modality_of("/camera/camera_info"),
        veridex_core::cdm::Modality::Calibration
    );
    assert_eq!(
        modality_of("/tf_static"),
        veridex_core::cdm::Modality::Calibration
    );

    let engine = veridex_core::checks::default_engine().expect("the standard catalog");
    let hash = veridex_core::content_hash(&d);
    let verdict = engine.run(&d, hash, &veridex_core::RunConfig::default());
    let unmeasured = verdict
        .findings
        .iter()
        .find(|f| f.code == "STATISTICAL.UNMEASURED_VALUES")
        .expect("the abstention still fires for the streams that were genuinely unread");
    for named in ["/camera/camera_info", "/tf_static"] {
        assert!(
            !unmeasured.message.contains(named),
            "a calibration channel is not an unread measurement: {}",
            unmeasured.message
        );
    }
    assert!(
        unmeasured.message.contains("/lidar/points"),
        "the streams that did go unread are still named: {}",
        unmeasured.message
    );

    // And the excluded content is not unexamined — it reached the calibration the autonomy rules
    // grade, which is what makes the exclusion an improvement rather than a blind spot.
    let calibration = d.calibration.as_ref().expect("calibration decoded");
    assert!(!calibration.transforms.is_empty(), "the transform tree");
    assert_eq!(calibration.intrinsics.len(), 1, "the camera's intrinsics");
}

#[test]
fn a_sensor_that_never_stamped_its_data_is_caught_end_to_end() {
    // The demo rig, twice: once as recorded, once with a LiDAR driver that never set
    // `header.stamp`. Nothing else differs — the clouds are full, on time, in the right frame, and
    // the bag's own log times are identical — so this is the whole claim in one diff: every other
    // check reads the recorder's clock and passes either way, and only `autonomy.sensor-clock`
    // reports that the rig's sync result is about the recording host rather than about its sensors.
    let dir = tempfile::tempdir().expect("tempdir");
    let codes_for = |variant: &str| -> Vec<veridex_core::check::Finding> {
        let path = dir.path().join(format!("{variant}.mcap"));
        veridex_demo::mcap::write(&path, variant).expect("write the demo rig");
        let d = McapAdapter
            .ingest(&Source::Local(path.clone()), &IngestOptions::default())
            .expect("ingest")
            .dataset;
        let engine = veridex_core::checks::default_engine().expect("the standard catalog");
        let hash = veridex_core::content_hash(&d);
        engine
            .run(&d, hash, &veridex_core::RunConfig::default())
            .findings
            .into_iter()
            .filter(|f| f.check_id == "autonomy.sensor-clock")
            .collect()
    };

    // A rig whose sensors stamp their own data has nothing to report — not even the abstention,
    // because every one of its sensor streams was read.
    let healthy = codes_for("av");
    assert!(healthy.is_empty(), "{healthy:?}");

    let unstamped = codes_for("av-unstamped");
    assert_eq!(unstamped.len(), 1, "{unstamped:?}");
    assert_eq!(unstamped[0].code, "AUTONOMY.SENSOR_CLOCK_UNSET");
    assert_eq!(unstamped[0].severity, veridex_core::check::Severity::Error);
    assert!(
        unstamped[0].message.contains("/lidar/points"),
        "{}",
        unstamped[0].message
    );
    assert!(
        unstamped[0].message.contains("stamped none of its"),
        "{}",
        unstamped[0].message
    );
}

#[test]
fn ros_message_bodies_populate_the_autonomy_cdm_end_to_end() {
    // PointCloud2 with x/y/z/intensity fields.
    let pc = point_cloud2(1, 1000);
    // CameraInfo with fx=600, fy=600, cx=320, cy=240.
    let mut cam = Cdr::new();
    cam.header("cam");
    cam.u32(480);
    cam.u32(640);
    cam.string("plumb_bob");
    cam.u32(0); // no distortion coeffs
    for v in [600.0, 0.0, 320.0, 0.0, 600.0, 240.0, 0.0, 0.0, 1.0] {
        cam.f64(v);
    }
    // Odometry pose at (1,2,3).
    let mut odom = Cdr::new();
    odom.header("odom");
    odom.string("base_link");
    for v in [1.0, 2.0, 3.0, 0.0, 0.0, 0.0, 1.0] {
        odom.f64(v);
    }
    // TF: base_link -> lidar.
    let mut tf = Cdr::new();
    tf.u32(1);
    tf.header("base_link");
    tf.string("lidar");
    for v in [0.5, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0] {
        tf.f64(v);
    }

    let bytes = build_mcap_one_shot(&[
        ("sensor_msgs/msg/PointCloud2", "/lidar/points", pc),
        ("sensor_msgs/msg/CameraInfo", "/cam/info", cam.buf),
        ("nav_msgs/msg/Odometry", "/odom", odom.buf),
        ("tf2_msgs/msg/TFMessage", "/tf", tf.buf),
    ]);
    let path = write_temp_mcap(&bytes);
    let d = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest")
        .dataset;

    // point_fields on the LiDAR stream.
    let lidar = d.episodes[0]
        .streams
        .iter()
        .find(|s| s.name == "/lidar/points")
        .unwrap();
    let pf = lidar.point_fields.as_ref().expect("point_fields decoded");
    let names: Vec<&str> = pf.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["x", "y", "z", "intensity"]);
    // And how many points each cloud actually held (`height × width`, stated in the message header
    // ahead of the bulk blob). The layout says what a record looks like; this says whether there
    // were any — a LiDAR whose driver lost its sensor publishes the same layout forever with
    // `width` of zero.
    let counts = lidar
        .observed_point_counts
        .expect("point counts decoded per message");
    assert_eq!(counts.message_count, 1);
    assert_eq!(counts.max, 1000);
    assert_eq!(counts.empty, 0);

    // Calibration: intrinsics + the transform tree.
    let calib = d.calibration.as_ref().expect("calibration decoded");
    assert_eq!(calib.intrinsics.len(), 1);
    assert_eq!(calib.intrinsics[0].fx, 600.0);
    // The image the matrix was computed for, stated in the same message and carried through: `cx`
    // and `cy` are pixel coordinates, and without these nothing says which image they index. The
    // decoder read both fields and discarded them, which left `AUTONOMY.CALIBRATION_IMPLAUSIBLE`
    // unable to judge a principal point that the source itself puts outside its own image.
    assert_eq!(calib.intrinsics[0].width, Some(640));
    assert_eq!(calib.intrinsics[0].height, Some(480));
    // And the model the coefficients belong to, which is what says how many of them there should
    // be. Read and discarded before, which left a truncated `d` array indistinguishable from a
    // complete one.
    assert_eq!(
        calib.intrinsics[0].distortion_model.as_deref(),
        Some("plumb_bob")
    );
    assert_eq!(calib.transforms.len(), 1);
    assert_eq!(calib.transforms[0].parent_frame, "base_link");
    assert_eq!(calib.transforms[0].child_frame, "lidar");

    // ...and the body frame the trajectory is *of*, from the same message's `child_frame_id`. The
    // stream's own `frame_id` is the reference frame the poses are expressed in; this is the
    // vehicle they are poses of, and the frame every sensor's extrinsics hang off. It was decoded
    // and discarded, which left nothing able to ask whether the trajectory and the sensors describe
    // the same vehicle.
    assert_eq!(d.episodes[0].ego_frame.as_deref(), Some("base_link"));

    // Ego trajectory.
    let ego = d.episodes[0].ego_poses.as_ref().expect("ego_poses decoded");
    assert_eq!(ego.len(), 1);
    assert_eq!(ego[0].pose.translation, [1.0, 2.0, 3.0]);

    // A recording that carries its own extrinsics and intrinsics identifies the calibration that
    // produced it — better than a reference to one, because these values are in the CDM and in its
    // content hash. Reported as *missing* provenance, a rig with a complete transform tree scored
    // zero on the element whose stated risk that tree is what removes.
    let calibration = d.provenance[0]
        .elements
        .iter()
        .find(|e| e.key == "calibration")
        .expect("in-band calibration is recorded as provenance");
    assert_eq!(calibration.class, veridex_core::cdm::ProvenanceClass::Known);
    let value = calibration.value.as_deref().unwrap_or_default();
    assert!(
        value.contains("in-band") && value.contains("1 transform") && value.contains("1 camera"),
        "the value names what the recording holds: {value}"
    );
}

/// The element is recorded from *decoded content*, so a recording with no calibration in it gets
/// none. Provenance Veridex made up is worse than provenance it does not have.
#[test]
fn a_recording_without_calibration_is_not_given_a_calibration_element() {
    let bytes = build_mcap(&[Chan {
        schema: "sensor_msgs/msg/Imu",
        topic: "/imu/data",
        times: vec![0, 100_000_000],
    }]);
    let path = write_temp_mcap(&bytes);
    let d = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest")
        .dataset;
    assert!(d.calibration.is_none());
    assert!(!d.provenance[0]
        .elements
        .iter()
        .any(|e| e.key == "calibration"));
}

#[test]
fn a_teleporting_ego_trajectory_is_flagged_end_to_end() {
    use veridex_core::checks::autonomy::EgoPoseContinuity;

    // Three Odometry messages: smooth, then a 500 m jump in 100 ms (a teleport).
    let poses = [(0u64, 0.0f64), (100_000_000, 0.1), (200_000_000, 500.0)];
    let mut out = Vec::new();
    {
        let mut w = mcap::Writer::new(Cursor::new(&mut out)).expect("writer");
        let sid = w
            .add_schema("nav_msgs/msg/Odometry", "ros2msg", b"")
            .unwrap();
        let cid = w
            .add_channel(sid, "/odom", "cdr", &BTreeMap::new())
            .unwrap();
        for (seq, (t, x)) in poses.iter().enumerate() {
            let mut c = Cdr::new();
            c.header("odom");
            c.string("base_link");
            for v in [*x, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0] {
                c.f64(v);
            }
            w.write_to_known_channel(
                &mcap::records::MessageHeader {
                    channel_id: cid,
                    sequence: seq as u32,
                    log_time: *t,
                    publish_time: *t,
                },
                &c.buf,
            )
            .unwrap();
        }
        w.finish().unwrap();
    }
    let path = write_temp_mcap(&out);
    let d = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest")
        .dataset;
    let ego = d.episodes[0].ego_poses.as_ref().expect("ego_poses decoded");
    assert_eq!(ego.len(), 3);
    let f = EgoPoseContinuity::default().run(&d);
    assert_eq!(f.len(), 1, "the teleport must be flagged");
    assert_eq!(f[0].code, "AUTONOMY.EGO_POSE_CONTINUITY");
}

#[test]
fn a_rig_without_a_transform_tree_is_flagged_incomplete_end_to_end() {
    use veridex_core::checks::autonomy::CalibrationCompleteness;
    // A rig with LiDAR + GNSS + IMU (3 AV-native sensors, LiDAR is a spatial sensor) but no TF or
    // CameraInfo messages, so no calibration is decoded — fusion is impossible.
    let bytes = build_mcap(&[
        Chan {
            schema: "sensor_msgs/msg/PointCloud2",
            topic: "/lidar/points",
            times: vec![0, 100_000_000, 200_000_000],
        },
        Chan {
            schema: "sensor_msgs/msg/NavSatFix",
            topic: "/gps/fix",
            times: vec![0, 100_000_000, 200_000_000],
        },
        Chan {
            schema: "sensor_msgs/msg/Imu",
            topic: "/imu/data",
            times: vec![0, 100_000_000, 200_000_000],
        },
    ]);
    let path = write_temp_mcap(&bytes);
    let d = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest")
        .dataset;
    assert!(d.calibration.is_none(), "no TF/CameraInfo → no calibration");
    let f = CalibrationCompleteness.run(&d);
    assert!(
        f.iter()
            .any(|x| x.code == "AUTONOMY.CALIBRATION_INCOMPLETE"),
        "a spatial rig with no transform tree must be flagged"
    );
}

#[test]
fn autonomy_provenance_keys_are_extracted() {
    use veridex_core::cdm::ProvenanceClass;
    let mut out = Vec::new();
    {
        let mut w = mcap::Writer::new(Cursor::new(&mut out)).expect("writer");
        let s = w.add_schema("sensor_msgs/msg/Imu", "ros2msg", b"").unwrap();
        let c = w.add_channel(s, "/imu", "cdr", &BTreeMap::new()).unwrap();
        w.write_to_known_channel(
            &mcap::records::MessageHeader {
                channel_id: c,
                sequence: 0,
                log_time: 0,
                publish_time: 0,
            },
            b"x",
        )
        .unwrap();
        let mut meta = BTreeMap::new();
        meta.insert("firmware_version".to_string(), "sensorOS 4.2".to_string());
        meta.insert("vehicle_id".to_string(), "av-07".to_string());
        meta.insert("drive_id".to_string(), "2026-08-15-run3".to_string());
        meta.insert("region".to_string(), "us-ca-sf".to_string());
        meta.insert("map_version".to_string(), "hd-map-1.9".to_string());
        meta.insert("consent_status".to_string(), "obtained".to_string());
        meta.insert("redaction".to_string(), "faces+plates".to_string());
        w.write_metadata(&mcap::records::Metadata {
            name: "rig_info".to_string(),
            metadata: meta,
        })
        .expect("write metadata");
        w.finish().expect("finish");
    }
    let path = write_temp_mcap(&out);
    let d = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest")
        .dataset;
    let el = |key: &str| {
        d.provenance
            .iter()
            .flat_map(|r| &r.elements)
            .find(|e| e.key == key)
            .cloned()
    };
    for (key, val) in [
        ("firmware", "sensorOS 4.2"),
        ("platform", "av-07"),
        ("drive", "2026-08-15-run3"),
        ("region", "us-ca-sf"),
        ("map_version", "hd-map-1.9"),
        ("consent", "obtained"),
        ("redaction", "faces+plates"),
    ] {
        let e = el(key).unwrap_or_else(|| panic!("provenance `{key}` not extracted"));
        assert_eq!(e.value.as_deref(), Some(val), "value for {key}");
        assert_eq!(e.class, ProvenanceClass::Known, "class for {key}");
    }
}

#[test]
fn scenario_metadata_becomes_episode_labels() {
    let mut out = Vec::new();
    {
        let mut w = mcap::Writer::new(Cursor::new(&mut out)).expect("writer");
        let s = w.add_schema("sensor_msgs/msg/Imu", "ros2msg", b"").unwrap();
        let c = w.add_channel(s, "/imu", "cdr", &BTreeMap::new()).unwrap();
        w.write_to_known_channel(
            &mcap::records::MessageHeader {
                channel_id: c,
                sequence: 0,
                log_time: 0,
                publish_time: 0,
            },
            b"x",
        )
        .unwrap();
        let mut meta = BTreeMap::new();
        meta.insert("weather".to_string(), "rain".to_string());
        meta.insert("tod".to_string(), "night".to_string()); // → time_of_day
        w.write_metadata(&mcap::records::Metadata {
            name: "scene".to_string(),
            metadata: meta,
        })
        .expect("write metadata");
        w.finish().expect("finish");
    }
    let path = write_temp_mcap(&out);
    let d = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest")
        .dataset;
    let label = |key: &str| {
        d.episodes[0]
            .labels
            .iter()
            .find(|l| l.key == key)
            .map(|l| l.value.clone())
    };
    assert_eq!(label("weather").as_deref(), Some("rain"));
    assert_eq!(label("time_of_day").as_deref(), Some("night"));
    // And the descriptive report picks them up.
    let cov = veridex_core::scenario::coverage(&d);
    assert_eq!(cov.len(), 2);
}

/// Sum of the *declared* uncompressed size of every chunk in an MCAP file, read from the chunk
/// headers without unpacking them — the same figure the adapter's budget charges.
fn declared_chunk_bytes(bytes: &[u8]) -> u64 {
    mcap::read::LinearReader::new(bytes)
        .expect("linear reader")
        .filter_map(|rec| match rec {
            Ok(mcap::records::Record::Chunk { header, .. }) => Some(header.uncompressed_size),
            _ => None,
        })
        .sum()
}

/// Rewrite every little-endian occurrence of `from` (the chunk header's declared uncompressed size,
/// which the chunk index repeats) to `to`, so a test can forge a decompression bomb's *claim*
/// without having to produce gigabytes of real data.
fn forge_declared_size(bytes: &mut [u8], from: u64, to: u64) -> usize {
    let (from, to) = (from.to_le_bytes(), to.to_le_bytes());
    let mut patched = 0;
    for i in 0..bytes.len().saturating_sub(8) {
        if bytes[i..i + 8] == from {
            bytes[i..i + 8].copy_from_slice(&to);
            patched += 1;
        }
    }
    patched
}

/// Without the budget this file does not merely cost memory: the MCAP reader keeps asking for the
/// 8 GiB the header promises and spins indefinitely on a few hundred bytes. The refusal has to come
/// before the reader is handed the file, which is why the budget is charged off the chunk headers.
#[test]
fn a_chunk_declaring_a_huge_expansion_is_refused_before_it_is_unpacked() {
    let mut bytes = build_mcap(&[Chan {
        topic: "/camera",
        schema: "sensor_msgs/msg/Image",
        times: vec![1_000, 2_000, 3_000],
    }]);
    let declared = declared_chunk_bytes(&bytes);
    assert!(declared > 0, "the fixture writer must produce a chunk");
    // Claim 8 GiB of contents inside a file of a few hundred bytes.
    assert!(forge_declared_size(&mut bytes, declared, 8 * 1024 * 1024 * 1024) > 0);
    let path = write_temp_mcap(&bytes);

    let err = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect_err("a chunk claiming 8 GiB must be refused");
    match err {
        veridex_core::adapter::IngestError::DecompressionBudgetExceeded {
            format_id,
            limit,
            requested,
        } => {
            assert_eq!(format_id, "mcap");
            assert_eq!(requested, 8 * 1024 * 1024 * 1024);
            assert!(
                limit < requested,
                "the budget must be the binding constraint"
            );
        }
        other => panic!("expected a decompression-budget error, got {other:?}"),
    }
}

#[test]
fn an_ordinary_recording_is_well_inside_the_decompression_budget() {
    let bytes = build_mcap_payload(
        &[Chan {
            topic: "/camera",
            schema: "sensor_msgs/msg/Image",
            times: vec![1_000, 2_000, 3_000],
        }],
        &[7u8; 4096],
    );
    let path = write_temp_mcap(&bytes);
    McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("a real recording must ingest under the default budget");
}

/// A `tf2_msgs/msg/TFMessage` CDR body: one identity `TransformStamped` per `(parent, child)` edge.
fn tf_body(edges: &[(&str, &str)]) -> Vec<u8> {
    let mut buf: Vec<u8> = vec![0x00, 0x01, 0x00, 0x00];
    let align = |buf: &mut Vec<u8>, n: usize| {
        while (buf.len() - 4) % n != 0 {
            buf.push(0)
        }
    };
    let u32v = |buf: &mut Vec<u8>, v: u32| {
        align(buf, 4);
        buf.extend_from_slice(&v.to_le_bytes());
    };
    let strv = |buf: &mut Vec<u8>, s: &str| {
        u32v(buf, (s.len() + 1) as u32);
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
    };
    let f64v = |buf: &mut Vec<u8>, v: f64| {
        align(buf, 8);
        buf.extend_from_slice(&v.to_le_bytes());
    };
    u32v(&mut buf, edges.len() as u32);
    for (parent, child) in edges {
        u32v(&mut buf, 0);
        u32v(&mut buf, 0);
        strv(&mut buf, parent);
        strv(&mut buf, child);
        for v in [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0] {
            f64v(&mut buf, v);
        }
    }
    buf
}

/// A minimal header-first CDR body naming `frame_id`, with a varying payload tail.
fn header_body(frame_id: &str, payload: u64) -> Vec<u8> {
    let mut buf: Vec<u8> = vec![0x00, 0x01, 0x00, 0x00];
    buf.extend_from_slice(&0u32.to_le_bytes()); // stamp.sec
    buf.extend_from_slice(&0u32.to_le_bytes()); // stamp.nanosec
    buf.extend_from_slice(&((frame_id.len() + 1) as u32).to_le_bytes());
    buf.extend_from_slice(frame_id.as_bytes());
    buf.push(0);
    buf.extend_from_slice(&payload.to_le_bytes());
    buf
}

/// Write a four-sensor rig MCAP whose sensors stamp the given frames, with `tf_edges` as the static
/// transform tree.
fn write_framed_rig(
    path: &std::path::Path,
    sensor_frames: &[(&str, &str, &str)],
    tf_edges: &[(&str, &str)],
) {
    let mut out = Vec::new();
    {
        let mut w = mcap::Writer::new(Cursor::new(&mut out)).unwrap();
        let tf_schema = w
            .add_schema("tf2_msgs/msg/TFMessage", "ros2msg", b"")
            .unwrap();
        let tf_channel = w
            .add_channel(tf_schema, "/tf_static", "cdr", &BTreeMap::new())
            .unwrap();
        w.write_to_known_channel(
            &mcap::records::MessageHeader {
                channel_id: tf_channel,
                sequence: 0,
                log_time: 0,
                publish_time: 0,
            },
            &tf_body(tf_edges),
        )
        .unwrap();

        for (i, (schema, topic, frame)) in sensor_frames.iter().enumerate() {
            let sid = w.add_schema(schema, "ros2msg", b"").unwrap();
            let cid = w.add_channel(sid, topic, "cdr", &BTreeMap::new()).unwrap();
            for seq in 0..11u32 {
                let t = seq as u64 * 100_000_000;
                w.write_to_known_channel(
                    &mcap::records::MessageHeader {
                        channel_id: cid,
                        sequence: seq,
                        log_time: t,
                        publish_time: t,
                    },
                    &header_body(frame, ((i as u64) << 32) | seq as u64),
                )
                .unwrap();
            }
        }
        w.finish().unwrap();
    }
    fs::write(path, &out).unwrap();
}

/// Ingest an MCAP file into the CDM, canonicalized as the pipeline does.
fn ingest_rig(path: &std::path::Path) -> veridex_core::cdm::Dataset {
    let mut d = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .unwrap()
        .dataset;
    d.canonicalize_order();
    d
}

/// The rig's sensors, as (schema, topic, declared frame).
const RIG_SENSORS: &[(&str, &str, &str)] = &[
    ("sensor_msgs/msg/Image", "/camera/image", "camera_front"),
    ("sensor_msgs/msg/PointCloud2", "/lidar/points", "lidar_top"),
    ("sensor_msgs/msg/NavSatFix", "/gps/fix", "gnss"),
    ("sensor_msgs/msg/Imu", "/imu/data", "imu_link"),
];

#[test]
fn sensor_frames_are_decoded_from_message_headers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rig.mcap");
    write_framed_rig(
        &path,
        RIG_SENSORS,
        &[("base_link", "camera_front"), ("base_link", "lidar_top")],
    );

    let d = ingest_rig(&path);
    let frames: Vec<(&str, Option<&str>)> = d.episodes[0]
        .streams
        .iter()
        .map(|s| (s.name.as_str(), s.frame_id.as_deref()))
        .collect();
    assert!(
        frames.contains(&("/lidar/points", Some("lidar_top")))
            && frames.contains(&("/camera/image", Some("camera_front"))),
        "each sensor's header.frame_id reaches the CDM: {frames:?}"
    );
}

#[test]
fn a_lidar_stranded_from_the_camera_is_caught_end_to_end() {
    // The miscalibration class the reprojection check exists for, through the real adapter: the TF
    // tree is well-formed and the LiDAR is in it, but nothing joins `lidar_mount` to `base_link`, so
    // no chain of transforms reaches the camera.
    let dir = tempfile::tempdir().unwrap();

    let good = dir.path().join("good.mcap");
    write_framed_rig(
        &good,
        RIG_SENSORS,
        &[
            ("base_link", "camera_front"),
            ("base_link", "lidar_top"),
            ("base_link", "gnss"),
            ("base_link", "imu_link"),
        ],
    );
    let codes = |p: &std::path::Path| -> Vec<String> {
        let d = ingest_rig(p);
        let engine = veridex_core::checks::default_engine().unwrap();
        let hash = veridex_core::content_hash(&d);
        engine
            .run(&d, hash, &veridex_core::RunConfig::default())
            .findings
            .iter()
            .map(|f| f.code.clone())
            .collect()
    };
    assert!(
        !codes(&good)
            .iter()
            .any(|c| c.starts_with("AUTONOMY.SENSOR_FRAME")),
        "a correctly wired rig raises nothing"
    );

    let bad = dir.path().join("bad.mcap");
    write_framed_rig(
        &bad,
        RIG_SENSORS,
        &[
            ("base_link", "camera_front"),
            ("lidar_mount", "lidar_top"),
            ("base_link", "gnss"),
            ("base_link", "imu_link"),
        ],
    );
    assert!(
        codes(&bad).contains(&"AUTONOMY.SENSOR_FRAME_UNRELATED".to_string()),
        "the stranded LiDAR is flagged: {:?}",
        codes(&bad)
    );

    // And the two rigs do not hash alike — the frame the sensor claims is bound into the CDM hash,
    // so a certificate for the wired rig cannot verify against the stranded one.
    assert_ne!(
        veridex_core::content_hash(&ingest_rig(&good)),
        veridex_core::content_hash(&ingest_rig(&bad))
    );
}

#[test]
fn a_frame_with_two_parents_is_caught_end_to_end() {
    // Through the real adapter: two nodes each publish a transform for `lidar_top`, one from
    // `base_link` and one from a `lidar_mount` that is itself parented to `base_link`. The bag is
    // otherwise perfect — the tree is one connected component, every sensor declares a frame the
    // tree knows, and every sensor reaches the camera — so `AUTONOMY.CALIBRATION_INCOMPLETE` and
    // every `AUTONOMY.SENSOR_FRAME_*` code stay silent, which is exactly what makes the defect
    // invisible without this check. The adapter keys transforms by `(parent, child)`, so the two
    // conflicting edges both survive ingest as distinct parents for one frame.
    let dir = tempfile::tempdir().unwrap();
    let codes = |p: &std::path::Path| -> Vec<String> {
        let d = ingest_rig(p);
        let engine = veridex_core::checks::default_engine().unwrap();
        let hash = veridex_core::content_hash(&d);
        engine
            .run(&d, hash, &veridex_core::RunConfig::default())
            .findings
            .iter()
            .map(|f| f.code.clone())
            .collect()
    };

    let wired = &[
        ("base_link", "camera_front"),
        ("base_link", "lidar_mount"),
        ("lidar_mount", "lidar_top"),
        ("base_link", "gnss"),
        ("base_link", "imu_link"),
    ];
    let good = dir.path().join("one-parent.mcap");
    write_framed_rig(&good, RIG_SENSORS, wired);
    assert!(
        !codes(&good).contains(&"AUTONOMY.CALIBRATION_AMBIGUOUS".to_string()),
        "one parent per frame raises nothing: {:?}",
        codes(&good)
    );

    let mut doubled = wired.to_vec();
    doubled.push(("base_link", "lidar_top"));
    let bad = dir.path().join("two-parents.mcap");
    write_framed_rig(&bad, RIG_SENSORS, &doubled);
    let bad_codes = codes(&bad);
    assert!(
        bad_codes.contains(&"AUTONOMY.CALIBRATION_AMBIGUOUS".to_string()),
        "the doubly-parented LiDAR is flagged: {bad_codes:?}"
    );
    // And nothing else moved: the second parent is invisible to every other check, because they
    // all read the frame graph undirected and it is the same graph. (Both rigs also report
    // `AUTONOMY.CALIBRATION_INCOMPLETE` — this fixture writes no `CameraInfo` — which is precisely
    // why "some calibration finding fired" is not evidence the ambiguity was seen.)
    let mut only_in_bad: Vec<&String> = bad_codes
        .iter()
        .filter(|c| !codes(&good).contains(c))
        .collect();
    only_in_bad.sort();
    assert_eq!(
        only_in_bad,
        vec![&"AUTONOMY.CALIBRATION_AMBIGUOUS".to_string()],
        "the two rigs differ by exactly this finding: {bad_codes:?}"
    );
}

#[test]
fn an_absurdly_long_frame_name_is_declined_rather_than_retained() {
    // The CDR reader's slice is bounded by the message body, but invalid UTF-8 expands 3x on the way
    // out (each bad byte becomes a 3-byte U+FFFD) and the decoded string is *retained* in the CDM,
    // while the ingest budget charges the raw body. 63 channels each carrying 1 MiB of 0xFF measured
    // 198 MB retained from a 19.8 KB file — right past the budget meant to cap exactly that.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("longname.mcap");
    let mut out = Vec::new();
    {
        let mut w = mcap::Writer::new(Cursor::new(&mut out)).unwrap();
        let sid = w.add_schema("sensor_msgs/Image", "ros2msg", b"").unwrap();
        let cid = w
            .add_channel(sid, "/camera", "cdr", &BTreeMap::new())
            .unwrap();
        // A header whose frame_id is 1 MiB of invalid UTF-8.
        let mut body: Vec<u8> = vec![0x00, 0x01, 0x00, 0x00];
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        let n = 1024 * 1024usize;
        body.extend_from_slice(&(n as u32).to_le_bytes());
        body.extend(std::iter::repeat(0xFFu8).take(n));
        w.write_to_known_channel(
            &mcap::records::MessageHeader {
                channel_id: cid,
                sequence: 0,
                log_time: 0,
                publish_time: 0,
            },
            &body,
        )
        .unwrap();
        w.finish().unwrap();
    }
    fs::write(&path, &out).unwrap();

    let d = ingest_rig(&path);
    let retained: usize = d.episodes[0]
        .streams
        .iter()
        .filter_map(|s| s.frame_id.as_ref().map(|f| f.len()))
        .sum();
    assert_eq!(
        retained, 0,
        "a megabyte-long frame name is not a frame name; it must be declined, not retained"
    );
}

/// Run `f` on a worker thread, failing the test if it does not finish within `secs`.
///
/// The two budget tests below timed themselves with an `Instant::elapsed()` assertion placed
/// *after* the call they were timing. That assertion can only fire once the call returns — so on
/// the exact failure it names, a refusal that never comes because the process is busy growing, it
/// never runs at all. The test does not go red; it hangs. Removing the budget charge made one of
/// them run 26 minutes of CPU without returning. In CI that is a job that burns its whole time
/// budget and reports a timeout, which is not a failure anyone can read back to a cause.
fn within<T: Send + 'static>(secs: u64, what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(std::time::Duration::from_secs(secs)) {
        Ok(v) => v,
        // The worker is left running; the test process is failing and about to exit anyway.
        Err(_) => panic!(
            "{what} did not finish within {secs}s — the bound this test exists to prove is gone"
        ),
    }
}

#[test]
fn a_corrupt_chunk_stream_is_refused_rather_than_unpacked_forever() {
    // The chunk *record header* declares an uncompressed size, and the decompression budget charges
    // the sum of those — which bounds an honest file and not a corrupt one, because the compressed
    // stream inside the chunk carries its own length claims and the reader trusts those. One flipped
    // byte inside the zstd frame of the 7,756-byte demo log, with the record header still declaring
    // a truthful 17 KB, sent the reader into an allocation loop that had passed 700 MB after five
    // minutes and was still going — under both ingest budgets and under a 2 GB address-space limit.
    // Not a slow check and not an error: a process that grows until it is killed.
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("good.mcap");
    veridex_demo::mcap::write(&good, "av").expect("write the demo rig recording");

    let bytes = std::fs::read(&good).unwrap();
    // The clean file still ingests, so the new pre-pass is not refusing valid chunks.
    default_registry()
        .ingest(&Source::Local(good.clone()), &IngestOptions::default())
        .expect("a well-formed chunked MCAP still ingests");

    // A byte inside the first chunk's *compressed payload*, past the region the chunk CRC covers in
    // a way the reader notices. Located by walking the record framing rather than hard-coded: the
    // offset was, and a change to the demo's message bodies moved the chunk and left this test
    // patching a byte that no longer meant anything.
    //
    // Framing past the 8-byte magic is `opcode: u8, len: u64le, payload`. A Chunk's payload is
    // `start(8) end(8) uncompressed_size(8) uncompressed_crc(4) compression(4+n) records_len(8)`,
    // then the compressed records themselves.
    let compressed_byte = {
        let mut at = 8usize;
        let mut found = None;
        while at + 9 <= bytes.len() {
            let len = u64::from_le_bytes(bytes[at + 1..at + 9].try_into().unwrap()) as usize;
            if bytes[at] == 0x06 {
                let compression_len =
                    u32::from_le_bytes(bytes[at + 9 + 28..at + 9 + 32].try_into().unwrap())
                        as usize;
                let records_at = at + 9 + 28 + 4 + compression_len + 8;
                // Well inside the compressed stream, not at its first byte, so the damage is in the
                // middle of a frame rather than in its header.
                found = Some(records_at + 32);
                break;
            }
            at += 9 + len;
        }
        found.expect("the demo log is chunked; this test needs that")
    };
    let mut patched = bytes.clone();
    patched[compressed_byte] ^= 0x5A;
    let bad = dir.path().join("bad.mcap");
    std::fs::write(&bad, &patched).unwrap();

    let err = within(30, "the refusal", move || {
        default_registry()
            .ingest(&Source::Local(bad), &IngestOptions::default())
            .expect_err("a chunk whose stream outruns its own declaration must be refused")
    });
    match err {
        IngestError::Parse { message, .. } => assert!(
            message.contains("chunk") && (message.contains("corrupt") || message.contains("more")),
            "got {message}"
        ),
        other => panic!("expected a named parse error, got {other:?}"),
    }
}

/// The declared-bytes charge must reach chunks the *reader* never got to.
///
/// The charge was the sum `read_records` collected, and that reader's loop stops at the first
/// record it cannot parse. So a file with one malformed record early on charged the budget nothing
/// for everything behind it, while `validate_chunks` — which walks the record framing directly and
/// so does reach those chunks — went on to drain each up to its own self-declared size, unbilled.
/// Measured at 16 GB over two seconds from a single flipped byte; the expansion is linear in a
/// number the file chooses, so a 500 MB input buys roughly half an hour of CPU.
#[test]
fn the_ambiguous_tf_demo_rig_differs_from_the_healthy_one_by_exactly_the_ambiguity() {
    // The demo variant the quickstart documents, through the real adapter. `av-ambiguous-tf` is the
    // `av` rig with a second broadcaster claiming `lidar_top` from a `lidar_mount` that is itself on
    // `base_link` — so the frame graph stays one connected component and the LiDAR still reaches the
    // camera, and every check that reads the graph undirected still passes. The two rigs must differ
    // by `AUTONOMY.CALIBRATION_AMBIGUOUS` and by nothing else, or the demo is not showing what the
    // documentation says it shows.
    let dir = tempfile::tempdir().unwrap();
    let codes = |variant: &str| -> Vec<String> {
        let path = dir.path().join(format!("{variant}.mcap"));
        veridex_demo::mcap::write(&path, variant).expect("write the demo rig recording");
        let d = ingest_rig(&path);
        let engine = veridex_core::checks::default_engine().unwrap();
        let hash = veridex_core::content_hash(&d);
        let mut out: Vec<String> = engine
            .run(&d, hash, &veridex_core::RunConfig::default())
            .findings
            .iter()
            .map(|f| f.code.clone())
            .collect();
        out.sort();
        out
    };
    let healthy = codes("av");
    let ambiguous = codes("av-ambiguous-tf");
    assert!(
        !healthy.contains(&"AUTONOMY.CALIBRATION_AMBIGUOUS".to_string()),
        "the healthy rig must not raise it: {healthy:?}"
    );
    let only_in_ambiguous: Vec<&String> =
        ambiguous.iter().filter(|c| !healthy.contains(c)).collect();
    assert_eq!(
        only_in_ambiguous,
        vec![&"AUTONOMY.CALIBRATION_AMBIGUOUS".to_string()],
        "the second parent is the only difference: {ambiguous:?}"
    );
    assert!(
        !ambiguous
            .iter()
            .any(|c| c.starts_with("AUTONOMY.SENSOR_FRAME")),
        "and the per-sensor frame check still passes — undirected reachability is unchanged: \
         {ambiguous:?}"
    );
}

#[test]
fn a_chunk_behind_a_malformed_record_is_still_charged_to_the_budget() {
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("good.mcap");
    veridex_demo::mcap::write(&good, "av").expect("write the demo rig recording");

    // Overstate the first chunk's uncompressed size so it exceeds the budget's 64 MB floor, which
    // otherwise swallows anything a 7.7 KB demo log can declare. Record framing past the 8-byte
    // magic is `opcode: u8, len: u64le, payload`; a Chunk's payload holds its uncompressed size at
    // byte 16.
    let mut bytes = std::fs::read(&good).unwrap();
    let mut at = 8usize;
    let mut patched_chunk = false;
    while at + 9 <= bytes.len() {
        let len = u64::from_le_bytes(bytes[at + 1..at + 9].try_into().unwrap()) as usize;
        if bytes[at] == 0x06 {
            let size_at = at + 9 + 16;
            bytes[size_at..size_at + 8].copy_from_slice(&(1u64 << 40).to_le_bytes());
            patched_chunk = true;
            break;
        }
        at += 9 + len;
    }
    assert!(
        patched_chunk,
        "the demo log is chunked; this test needs that"
    );

    // With the framing intact the reader reaches the chunk, so this was always refused.
    let overstated = dir.path().join("overstated.mcap");
    std::fs::write(&overstated, &bytes).unwrap();
    let err = default_registry()
        .ingest(&Source::Local(overstated), &IngestOptions::default())
        .expect_err("a chunk declaring a terabyte is over the budget");
    assert!(
        matches!(err, IngestError::DecompressionBudgetExceeded { format_id, .. } if format_id == "mcap"),
        "got {err:?}"
    );

    // Now break the file magic. `LinearReader::new` refuses the file outright, so `read_records`
    // returns its default and the declared sum it collected is zero — while `validate_chunks`,
    // which starts at byte 8 and walks the framing itself, still reaches that chunk. (An unknown
    // *opcode* would not do: the MCAP spec says skip unknown records, and the reader does.)
    bytes[3] = 0xFE;
    let hidden = dir.path().join("hidden.mcap");
    std::fs::write(&hidden, &bytes).unwrap();

    let err = within(30, "the refusal", move || {
        default_registry()
            .ingest(&Source::Local(hidden), &IngestOptions::default())
            .expect_err("a malformed leading record must not buy the chunks behind it a free pass")
    });
    assert!(
        matches!(err, IngestError::DecompressionBudgetExceeded { .. }),
        "the chunk behind the malformed record must still be charged, got {err:?}"
    );
}

/// A record declaring `u64::MAX` bytes. `usize::try_from` succeeds on a 64-bit target, so the walk's
/// `at + 9 + len` overflowed and aborted the process in any debug or CI build. In release it wrapped
/// to a reversed range and was rejected exactly like a truncated record, so the fix changes only
/// which of those two a debug build does.
#[test]
fn a_record_declaring_an_absurd_length_does_not_abort_the_run() {
    let mut bytes = b"\x89MCAP0\r\n".to_vec();
    bytes.push(0x01); // some record opcode
    bytes.extend_from_slice(&u64::MAX.to_le_bytes());

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("absurd.mcap");
    std::fs::write(&path, &bytes).unwrap();

    // Returning at all is the point; naming the corruption is the improvement.
    let err = McapAdapter
        .ingest(
            &Source::Local(path),
            &veridex_core::adapter::IngestOptions::default(),
        )
        .expect_err("a record longer than the file is corrupt framing");
    assert!(
        err.to_string().contains("framing is corrupt"),
        "the refusal must say what is wrong: {err}"
    );
}

/// The same, one byte below the wrap, which already worked — kept so a later refactor cannot fix one
/// and lose the other.
#[test]
fn a_record_declaring_a_merely_huge_length_does_not_abort_the_run() {
    let mut bytes = b"\x89MCAP0\r\n".to_vec();
    bytes.push(0x01);
    bytes.extend_from_slice(&(u64::MAX - 20).to_le_bytes());

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("huge.mcap");
    std::fs::write(&path, &bytes).unwrap();
    assert!(McapAdapter
        .ingest(
            &Source::Local(path),
            &veridex_core::adapter::IngestOptions::default(),
        )
        .is_err());
}

/// A record length prefix hidden *inside* a compressed chunk aborted the whole process.
///
/// The outer framing walk refuses a record claiming more bytes than the file holds, because the
/// `mcap` reader sizes a buffer from that number before checking the bytes exist. The same number
/// inside a chunk was read from decompressed bytes and bounded by nothing: of the crate's reader
/// constructors, only `LinearReader`'s sets `with_record_length_limit`, and the chain Veridex reads
/// messages through — `MessageStream` → `RawMessageStream` → `ChunkFlattener` — is the one that
/// omits it. So the length reached `RwBuf::reserve_exact` unchecked and the allocator aborted.
///
/// This file is 182 bytes and its chunk header is *honest* — 76 declared uncompressed bytes, which
/// passes the decompression budget and the declared-size agreement check. Only the framing inside
/// is a lie. The abort happened with `--max-frames 1 --max-decompression-ratio 1` set, before any
/// budget was consulted: the process died with no finding, no exit code a CI gate could read, and
/// nothing said about the file that did it.
#[test]
fn a_record_length_inside_a_chunk_cannot_abort_the_run() {
    fn put_u64(v: &mut Vec<u8>, x: u64) {
        v.extend_from_slice(&x.to_le_bytes());
    }
    fn put_u32(v: &mut Vec<u8>, x: u32) {
        v.extend_from_slice(&x.to_le_bytes());
    }
    fn rec(out: &mut Vec<u8>, op: u8, data: &[u8]) {
        out.push(op);
        put_u64(out, data.len() as u64);
        out.extend_from_slice(data);
    }

    // The chunk's contents: a Schema and Channel that parse, then a Message whose length prefix
    // claims ~117 TB. The bytes that follow it are 16 bytes of nothing — the reader allocates from
    // the prefix long before it discovers that.
    let mut inner = Vec::new();
    {
        let mut d = Vec::new();
        d.extend_from_slice(&1u16.to_le_bytes());
        put_u32(&mut d, 1);
        d.push(b's');
        put_u32(&mut d, 0);
        put_u32(&mut d, 0);
        rec(&mut inner, 0x03, &d);
    }
    {
        let mut d = Vec::new();
        d.extend_from_slice(&1u16.to_le_bytes());
        d.extend_from_slice(&1u16.to_le_bytes());
        put_u32(&mut d, 2);
        d.extend_from_slice(b"/t");
        put_u32(&mut d, 0);
        put_u32(&mut d, 0);
        rec(&mut inner, 0x04, &d);
    }
    inner.push(0x05);
    put_u64(&mut inner, 117_647_744_172_064);
    inner.extend_from_slice(&[0u8; 16]);

    let uncompressed_size = inner.len() as u64;
    let compressed = zstd::stream::encode_all(&inner[..], 3).unwrap();

    let mut chunk = Vec::new();
    put_u64(&mut chunk, 0);
    put_u64(&mut chunk, 0);
    put_u64(&mut chunk, uncompressed_size); // honest, and small enough to pass every budget
    put_u32(&mut chunk, 0);
    put_u32(&mut chunk, 4);
    chunk.extend_from_slice(b"zstd");
    put_u64(&mut chunk, compressed.len() as u64);
    chunk.extend_from_slice(&compressed);

    let mut f = b"\x89MCAP0\r\n".to_vec();
    {
        let mut d = Vec::new();
        put_u32(&mut d, 0);
        put_u32(&mut d, 0);
        rec(&mut f, 0x01, &d);
    }
    rec(&mut f, 0x06, &chunk);
    {
        let mut d = Vec::new();
        put_u32(&mut d, 0);
        rec(&mut f, 0x0f, &d);
    }
    {
        let mut d = Vec::new();
        put_u64(&mut d, 0);
        put_u64(&mut d, 0);
        put_u32(&mut d, 0);
        rec(&mut f, 0x02, &d);
    }
    f.extend_from_slice(b"\x89MCAP0\r\n");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bomb.mcap");
    fs::write(&path, &f).unwrap();

    let err = McapAdapter
        .ingest(&Source::Local(path), &IngestOptions::default())
        .expect_err("a record longer than the chunk that holds it is corrupt framing");
    assert!(
        err.to_string().contains("framing is corrupt"),
        "the refusal must name the corrupt framing rather than abort: {err}"
    );
}

#[test]
fn an_mcap_channel_declaring_latched_qos_is_read_the_same_as_a_db3_one() {
    // rosbag2 writes bags through two storage plugins, and carries each publisher's QoS either way:
    // in a `.db3`'s `topics.offered_qos_profiles` column, and on an MCAP channel's metadata. Reading
    // it from one and not the other would make which plugin a team picked change the verdict — a
    // latched transform tree drawing `STRUCTURAL.SINGLE_FRAME_STREAM` and `TEMPORAL.END_OFFSET` in
    // MCAP and not in SQLite, for the same recording.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("qos.mcap");
    let mut out = Vec::new();
    {
        let mut w = mcap::Writer::new(std::io::Cursor::new(&mut out)).unwrap();
        let sid = w
            .add_schema("tf2_msgs/msg/TFMessage", "ros2msg", b"")
            .unwrap();
        let latched: std::collections::BTreeMap<String, String> = [(
            "offered_qos_profiles".to_string(),
            "- history: 3\n  depth: 1\n  reliability: 1\n  durability: 1\n".to_string(),
        )]
        .into_iter()
        .collect();
        let cid = w.add_channel(sid, "/tf_static", "cdr", &latched).unwrap();

        let sid2 = w.add_schema("sensor_msgs/msg/Imu", "ros2msg", b"").unwrap();
        let cid2 = w
            .add_channel(sid2, "/imu/data", "cdr", &std::collections::BTreeMap::new())
            .unwrap();
        w.write_to_known_channel(
            &mcap::records::MessageHeader {
                channel_id: cid,
                sequence: 0,
                log_time: 0,
                publish_time: 0,
            },
            b"x",
        )
        .unwrap();
        for (seq, t) in [0u64, 10_000_000, 20_000_000].iter().enumerate() {
            w.write_to_known_channel(
                &mcap::records::MessageHeader {
                    channel_id: cid2,
                    sequence: seq as u32,
                    log_time: *t,
                    publish_time: *t,
                },
                b"y",
            )
            .unwrap();
        }
        w.finish().unwrap();
    }
    std::fs::write(&path, &out).unwrap();

    let d = veridex_core::adapter::mcap::McapAdapter
        .ingest(
            &veridex_core::adapter::Source::Local(path),
            &veridex_core::adapter::IngestOptions::default(),
        )
        .expect("mcap ingest")
        .dataset;
    let by = |n: &str| {
        d.episodes[0]
            .streams
            .iter()
            .find(|s| s.name == n)
            .unwrap_or_else(|| panic!("stream {n}"))
    };
    assert_eq!(by("/tf_static").latched, Some(true));
    // A channel with no QoS metadata says nothing, and nothing is inferred for it.
    assert_eq!(by("/imu/data").latched, None);
}

// ---- Reading the summary section alone ----

fn metadata_only() -> IngestOptions {
    IngestOptions {
        metadata_only: true,
        ..IngestOptions::default()
    }
}

fn ingest_with(path: &std::path::Path, options: &IngestOptions) -> veridex_core::Ingested {
    default_registry()
        .ingest(&Source::Local(path.to_path_buf()), options)
        .unwrap_or_else(|e| panic!("ingests: {e}"))
}

fn rig() -> Vec<Chan> {
    vec![
        Chan {
            schema: "sensor_msgs/msg/Image",
            topic: "/camera/image",
            times: vec![0, 100_000_000, 200_000_000],
        },
        Chan {
            schema: "sensor_msgs/msg/PointCloud2",
            topic: "/lidar/points",
            times: vec![0, 100_000_000],
        },
    ]
}

#[test]
fn the_summary_alone_yields_the_topic_inventory_a_full_read_finds() {
    // An MCAP writes its own index at the end of the file. What it declares there — the channels,
    // their schemas, and the message totals — is what a full read finds, and reading it costs three
    // seeks rather than the whole recording.
    let path = write_temp_mcap(&build_mcap(&rig()));
    let summary = ingest_with(&path, &metadata_only());
    let full = ingest_with(&path, &IngestOptions::default());

    assert_eq!(
        summary.report.coverage,
        Coverage::MetadataOnly {
            episodes_declared: 1
        }
    );
    let names = |i: &veridex_core::Ingested| -> Vec<String> {
        i.dataset.episodes[0]
            .streams
            .iter()
            .map(|s| s.name.clone())
            .collect()
    };
    assert_eq!(names(&summary), names(&full));
    let modalities = |i: &veridex_core::Ingested| -> Vec<Modality> {
        i.dataset.episodes[0]
            .streams
            .iter()
            .map(|s| s.modality)
            .collect()
    };
    assert_eq!(modalities(&summary), modalities(&full));
    // Nothing that lives in a message survives, because no message was read.
    assert!(summary.dataset.episodes[0]
        .streams
        .iter()
        .all(|s| s.frames.is_empty()));
    assert_eq!(summary.dataset.episodes[0].start_ts, None);
    // The declared total is the file's own claim, recorded and disclosed rather than left implicit.
    assert!(
        summary
            .dataset
            .metadata
            .iter()
            .any(|(k, v)| k == "mcap_message_count" && v == "5"),
        "{:?}",
        summary.dataset.metadata
    );
    assert!(
        summary
            .report
            .unmapped_fields
            .iter()
            .any(|f| f.note.contains("were not read")),
        "{:?}",
        summary.report.unmapped_fields
    );
}

#[test]
fn a_summary_only_run_reads_none_of_the_recording() {
    // Proved rather than asserted: every byte between the header and the summary section is
    // overwritten. The summary-only run is unchanged — it never looks there — while a full read of
    // the same file no longer agrees with itself.
    // Written to one path, twice, because the dataset id comes from the file name: two temp files
    // would differ in the CDM for a reason that has nothing to do with what was read.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rig.mcap");
    let bytes = build_mcap(&rig());
    std::fs::write(&path, &bytes).unwrap();
    let expected =
        veridex_core::canonical::content_hash(&ingest_with(&path, &metadata_only()).dataset);

    let mut wrecked = bytes.clone();
    let summary_start = summary_start_of(&bytes) as usize;
    for byte in wrecked[64..summary_start].iter_mut() {
        *byte = 0x00;
    }
    std::fs::write(&path, &wrecked).unwrap();
    assert_eq!(
        veridex_core::canonical::content_hash(&ingest_with(&path, &metadata_only()).dataset),
        expected,
        "wrecking the records changed nothing, because none was read"
    );
    assert!(
        default_registry()
            .ingest(&Source::Local(path.clone()), &IngestOptions::default())
            .is_err(),
        "a full read of the same file must not be indifferent to those bytes"
    );
}

/// The `summary_start` offset out of a file's own footer.
fn summary_start_of(bytes: &[u8]) -> u64 {
    let footer_at = bytes.len() - 8 - 29;
    u64::from_le_bytes(bytes[footer_at + 9..footer_at + 17].try_into().unwrap())
}

#[test]
fn a_file_with_no_summary_section_is_refused_by_name() {
    // A streaming writer that never finalized writes `summary_start = 0`. Its topics exist only in
    // the records themselves, so there is nothing to read without reading the file — said plainly,
    // rather than reported as a recording with no topics.
    let mut bytes = build_mcap(&rig());
    let footer_at = bytes.len() - 8 - 29;
    bytes[footer_at + 9..footer_at + 17].copy_from_slice(&0u64.to_le_bytes());
    let path = write_temp_mcap(&bytes);

    match default_registry().ingest(&Source::Local(path.to_path_buf()), &metadata_only()) {
        Err(IngestError::NotImplemented { what, hint }) => {
            assert!(what.contains("no summary section"), "{what}");
            assert!(hint.contains("drop --metadata-only"), "{hint}");
        }
        other => panic!("expected a refusal, got ok={}", other.is_ok()),
    }
}

#[test]
fn a_footer_pointing_outside_the_file_is_refused_not_followed() {
    // The offset comes out of the file, so it is a stranger's number. One past the end must be a
    // refusal rather than a read.
    let mut bytes = build_mcap(&rig());
    let footer_at = bytes.len() - 8 - 29;
    bytes[footer_at + 9..footer_at + 17].copy_from_slice(&u64::MAX.to_le_bytes());
    let path = write_temp_mcap(&bytes);

    match default_registry().ingest(&Source::Local(path.to_path_buf()), &metadata_only()) {
        Err(IngestError::Parse { message, .. }) => {
            assert!(message.contains("outside the file"), "{message}")
        }
        other => panic!("expected a refusal, got ok={}", other.is_ok()),
    }
}

#[test]
fn a_summary_whose_counts_do_not_add_up_is_refused_not_reported() {
    // The inventory has to be whole, and the file's own total is what proves it. Presenting one
    // channel out of two as the recording's contents is invisible to the caller.
    let mut bytes = build_mcap(&rig());
    patch_message_count(&mut bytes, 9_999);
    let path = write_temp_mcap(&bytes);

    match default_registry().ingest(&Source::Local(path.to_path_buf()), &metadata_only()) {
        Err(IngestError::Parse { message, .. }) => {
            assert!(message.contains("9999"), "{message}");
            assert!(
                message.contains("did not read the whole inventory"),
                "{message}"
            );
        }
        other => panic!("expected a refusal, got ok={}", other.is_ok()),
    }
}

/// Rewrite the total in the summary's Statistics record, leaving everything else as written.
fn patch_message_count(bytes: &mut [u8], total: u64) {
    let summary_start = summary_start_of(bytes) as usize;
    let footer_at = bytes.len() - 8 - 29;
    let mut at = summary_start;
    while at + 9 <= footer_at {
        let opcode = bytes[at];
        let len = u64::from_le_bytes(bytes[at + 1..at + 9].try_into().unwrap()) as usize;
        if opcode == 0x0B {
            bytes[at + 9..at + 17].copy_from_slice(&total.to_le_bytes());
            return;
        }
        at += 9 + len;
    }
    panic!("the fixture has no Statistics record to patch");
}

#[test]
fn a_full_read_is_reconciled_against_the_total_the_file_declares() {
    // An MCAP closes with a count of what it holds. A file truncated after that record was written,
    // or one whose chunks this reader could not walk to the end of, yields fewer messages — and
    // reading it as a complete recording is the failure this tool exists to prevent.
    let sound = write_temp_mcap(&build_mcap(&rig()));
    let out = ingest_with(&sound, &IngestOptions::default());
    assert!(
        out.report.unread_sources.is_empty(),
        "a sound file must produce no shortfall: {:?}",
        out.report.unread_sources
    );

    let mut bytes = build_mcap(&rig());
    patch_message_count(&mut bytes, 500);
    let short = write_temp_mcap(&bytes);
    let out = ingest_with(&short, &IngestOptions::default());
    let note = out
        .report
        .unread_sources
        .iter()
        .find(|u| u.source_path.contains("message_count"))
        .unwrap_or_else(|| panic!("expected a shortfall: {:?}", out.report.unread_sources));
    assert!(note.note.contains("500"), "{}", note.note);
    assert!(note.note.contains("495 are missing"), "{}", note.note);
}

#[test]
fn a_summary_that_over_reads_is_a_wrong_total_not_a_coverage_hole() {
    // The other direction: every message present was read, and it is the summary that is wrong.
    // Said, but not as unread data — a coverage hole is about data nobody looked at.
    let mut bytes = build_mcap(&rig());
    patch_message_count(&mut bytes, 1);
    let path = write_temp_mcap(&bytes);
    let out = ingest_with(&path, &IngestOptions::default());
    assert!(out.report.unread_sources.is_empty());
    assert!(
        out.report
            .unmapped_fields
            .iter()
            .any(|u| u.note.contains("disagreeing")),
        "{:?}",
        out.report.unmapped_fields
    );
}

#[test]
fn a_file_with_no_summary_says_the_reconciliation_could_not_run() {
    // A streaming writer legitimately omits the summary. That disables the check rather than
    // failing the read — and the report says so, because a check that silently did not run reads
    // exactly like one that passed.
    let mut bytes = build_mcap(&rig());
    let footer_at = bytes.len() - 8 - 29;
    bytes[footer_at + 9..footer_at + 17].copy_from_slice(&0u64.to_le_bytes());
    let path = write_temp_mcap(&bytes);
    let out = ingest_with(&path, &IngestOptions::default());
    assert!(
        out.report
            .unmapped_fields
            .iter()
            .any(|u| u.note.contains("could not be reconciled")),
        "{:?}",
        out.report.unmapped_fields
    );
}

#[test]
fn a_summary_only_read_finds_the_provenance_a_full_read_finds() {
    // Provenance is 30% of the trust score, and a summary-only run that reported none of it would
    // be making a claim about the file rather than about the read. The summary indexes the Metadata
    // records and the attachments, so both are reachable without opening a chunk.
    let path = write_temp_mcap(&build_mcap_with_provenance());
    let summary = ingest_with(&path, &metadata_only());
    let full = ingest_with(&path, &IngestOptions::default());

    let elements = |i: &veridex_core::Ingested| -> Vec<String> {
        let mut out: Vec<String> = i
            .dataset
            .provenance
            .iter()
            .flat_map(|p| p.elements.iter())
            .map(|e| format!("{}={:?} {:?}", e.key, e.value, e.class))
            .collect();
        out.sort();
        out
    };
    assert_eq!(
        elements(&summary),
        elements(&full),
        "the summary indexes everything a full read maps provenance from"
    );
    // Including the attachment-name heuristic, which stays `Asserted` here as it is there.
    assert!(summary.dataset.provenance.iter().any(|p| p
        .elements
        .iter()
        .any(|e| e.key == "calibration" && e.class == ProvenanceClass::Asserted)));
    assert!(
        summary
            .report
            .mapped_fields
            .iter()
            .any(|f| f.contains("MetadataIndex")),
        "{:?}",
        summary.report.mapped_fields
    );
}

#[test]
fn a_metadata_index_pointing_outside_the_file_is_skipped_not_followed() {
    // Every offset in the index is the file's own number. One that points past the end is skipped —
    // the rest of the index is still usable, and the topic inventory is legible either way — but it
    // is never followed.
    let mut bytes = build_mcap_with_provenance();
    let summary_start = summary_start_of(&bytes) as usize;
    let footer_at = bytes.len() - 8 - 29;
    let mut at = summary_start;
    let mut patched = false;
    while at + 9 <= footer_at {
        let opcode = bytes[at];
        let len = u64::from_le_bytes(bytes[at + 1..at + 9].try_into().unwrap()) as usize;
        if opcode == 0x0D {
            bytes[at + 9..at + 17].copy_from_slice(&u64::MAX.to_le_bytes());
            patched = true;
            break;
        }
        at += 9 + len;
    }
    assert!(patched, "the fixture has a MetadataIndex record to patch");
    let path = write_temp_mcap(&bytes);

    let out = ingest_with(&path, &metadata_only());
    // The channels still read, and the provenance that came from the metadata record is simply
    // absent rather than invented.
    assert!(!out.dataset.episodes[0].streams.is_empty());
    assert!(!out
        .dataset
        .provenance
        .iter()
        .any(|p| p.elements.iter().any(|e| e.key == "license")));
}

// ---- JointState values ----

/// Build an MCAP where one channel carries a message per entry of `payloads`, one every 10 ms.
fn build_mcap_series(schema: &str, topic: &str, payloads: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut w = mcap::Writer::new(Cursor::new(&mut out)).expect("writer");
        let sid = w.add_schema(schema, "ros2msg", b"").unwrap();
        let cid = w.add_channel(sid, topic, "cdr", &BTreeMap::new()).unwrap();
        for (i, payload) in payloads.iter().enumerate() {
            let t = (i as u64) * 10_000_000;
            w.write_to_known_channel(
                &mcap::records::MessageHeader {
                    channel_id: cid,
                    sequence: i as u32,
                    log_time: t,
                    publish_time: t,
                },
                payload,
            )
            .unwrap();
        }
        w.finish().unwrap();
    }
    out
}

/// One `sensor_msgs/msg/JointState` body: named joints and their positions (velocity/effort empty).
fn joint_state_body(names: &[&str], positions: &[f64]) -> Vec<u8> {
    let mut c = Cdr::new();
    c.header("");
    c.u32(names.len() as u32);
    for n in names {
        c.string(n);
    }
    c.u32(positions.len() as u32);
    for &p in positions {
        c.f64(p);
    }
    c.u32(0); // velocity[]
    c.u32(0); // effort[]
    c.buf
}

#[test]
fn a_joint_pinned_at_its_limit_in_a_bag_is_caught_end_to_end() {
    // A 40-sample arm recording where the elbow sits hard against its stop for 30 of 40 samples —
    // a saturated actuator, the exact defect that trains a policy to command a limit it can never
    // leave. Before JointState positions were read, the MCAP payload was opaque: every statistical
    // check abstained and this recording scored a clean 100.
    let payloads: Vec<Vec<u8>> = (0..40)
        .map(|i: i32| {
            let shoulder = i as f64 * 0.01;
            let elbow = if i < 30 { 2.0 } else { 2.0 - (i as f64) * 0.01 };
            joint_state_body(&["shoulder", "elbow"], &[shoulder, elbow])
        })
        .collect();
    let bytes = build_mcap_series("sensor_msgs/msg/JointState", "/joint_states", &payloads);
    let path = write_temp_mcap(&bytes);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");

    let stream = &ingested.dataset.episodes[0].streams[0];
    let stats = stream
        .observed_stats
        .expect("joint positions were measured");
    assert_eq!(stats.min, 0.0, "shoulder starts at 0");
    let sat = stream.observed_saturation.expect("saturation was measured");
    assert_eq!(
        sat.dim, 1,
        "the elbow, not the shoulder, is the pinned axis"
    );
    assert_eq!(sat.at_max, 30);
    assert_eq!(stream.observed_non_finite, Some(0));

    let engine = veridex_core::checks::default_engine().unwrap();
    let hash = veridex_core::content_hash(&ingested.dataset);
    let verdict = engine.run(&ingested.dataset, hash, &veridex_core::RunConfig::default());
    assert!(
        verdict
            .findings
            .iter()
            .any(|f| f.code == "STATISTICAL.SATURATED"),
        "a pinned joint must be reported, not abstained on: {:?}",
        verdict.findings.iter().map(|f| &f.code).collect::<Vec<_>>()
    );
    // And the stream is no longer counted among the ones whose values went unread.
    assert!(
        !verdict
            .findings
            .iter()
            .any(|f| f.code == "STATISTICAL.UNMEASURED_VALUES"),
        "the only stream in this bag was measured"
    );
}

#[test]
fn a_topic_whose_payload_stays_opaque_is_still_reported_unmeasured() {
    // Reading JointState must not turn into a claim about every other topic. A bag carrying an
    // arm beside a camera measures the arm and says so about the camera.
    //
    // *Unmeasured*, not unmeasurable: a bag's camera topic is an encoded frame Veridex fingerprints
    // without decoding, but the same camera stored as a `uint8` array in an HDF5 or Zarr file is
    // read and summarized per dimension. Whether a picture's values are measurable is a property of
    // how the source stores them, so the remedy — read it from a source that stores the values
    // rather than an encoded payload — is real advice here.
    let arm: Vec<Vec<u8>> = (0..40)
        .map(|i: i32| joint_state_body(&["elbow"], &[i as f64 * 0.01]))
        .collect();
    let mut bytes = Vec::new();
    {
        let mut w = mcap::Writer::new(Cursor::new(&mut bytes)).expect("writer");
        let js = w
            .add_schema("sensor_msgs/msg/JointState", "ros2msg", b"")
            .unwrap();
        let jc = w
            .add_channel(js, "/joint_states", "cdr", &BTreeMap::new())
            .unwrap();
        let im = w
            .add_schema("sensor_msgs/msg/Image", "ros2msg", b"")
            .unwrap();
        let ic = w.add_channel(im, "/cam", "cdr", &BTreeMap::new()).unwrap();
        for (i, payload) in arm.iter().enumerate() {
            let t = (i as u64) * 10_000_000;
            for (cid, data) in [(jc, payload.as_slice()), (ic, b"opaque-image".as_slice())] {
                w.write_to_known_channel(
                    &mcap::records::MessageHeader {
                        channel_id: cid,
                        sequence: i as u32,
                        log_time: t,
                        publish_time: t,
                    },
                    data,
                )
                .unwrap();
            }
        }
        w.finish().unwrap();
    }
    let path = write_temp_mcap(&bytes);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");

    let engine = veridex_core::checks::default_engine().unwrap();
    let hash = veridex_core::content_hash(&ingested.dataset);
    let verdict = engine.run(&ingested.dataset, hash, &veridex_core::RunConfig::default());
    let reported = verdict
        .findings
        .iter()
        .find(|f| f.code == "STATISTICAL.UNMEASURED_VALUES")
        .expect("the camera's payload is still opaque");
    assert!(
        reported.message.contains("/cam") && !reported.message.contains("/joint_states"),
        "only the opaque topic should be named: {}",
        reported.message
    );
    // And nothing here is *unmeasurable*: a camera's pixels are numbers, just not ones this
    // container hands over.
    assert!(
        !verdict
            .findings
            .iter()
            .any(|f| f.code == "STATISTICAL.UNMEASURABLE_VALUES"),
        "a camera topic is unmeasured here, not unmeasurable everywhere"
    );
}

#[test]
fn a_joint_stalled_against_its_limit_is_caught_through_its_effort() {
    // `position`, `velocity` and `effort` are three quantities a `JointState` reports per joint, and
    // only the first was read. `effort` is the one that says an arm is pushing against something —
    // a gripper stalled on an object holds a *constant position* and a railed effort, so the
    // position beside it looks like a joint at rest. Graded now.
    let payloads: Vec<Vec<u8>> = (0..40)
        .map(|i: i32| {
            let mut c = Cdr::new();
            c.header("");
            c.u32(2);
            c.string("elbow");
            c.string("gripper");
            c.u32(2);
            for v in [0.1 + f64::from(i) * 0.01, 0.02] {
                c.f64(v); // the gripper barely moves: closed on the object
            }
            c.u32(2);
            for v in [0.01, 0.0] {
                c.f64(v);
            }
            c.u32(2);
            for v in [1.0, if i < 30 { 60.0 } else { 5.0 }] {
                c.f64(v); // the gripper's effort is pinned at its limit
            }
            c.buf
        })
        .collect();
    let stream = measured_stream("sensor_msgs/msg/JointState", "/joint_states", &payloads);
    let names = stream.dim_names.as_ref().expect("names");
    assert_eq!(
        names,
        &[
            "elbow",
            "gripper",
            "elbow.velocity",
            "gripper.velocity",
            "elbow.effort",
            "gripper.effort"
        ],
        "positions keep the joints' own names, so a position-only recording is unchanged"
    );
    let sat = stream
        .observed_saturation
        .expect("the efforts were measured");
    assert_eq!((sat.dim, sat.at_max), (5, 30), "`gripper.effort` is pinned");
}

#[test]
fn an_ego_speed_pinned_at_a_limiter_is_caught_end_to_end() {
    // An `Odometry`'s twist is the ego's own velocity — the vehicle's speed and yaw rate — and it
    // sits behind the pose's 36-element covariance, read past and dropped. So an ego stream carried
    // a trajectory and no values at all: a speed pinned at a limiter reported nothing, while the
    // same fault on the IMU beside it was caught.
    let payloads: Vec<Vec<u8>> = (0..40)
        .map(|i: i32| {
            let mut c = Cdr::new();
            c.header("odom");
            c.string("base_link");
            for v in [f64::from(i) * 0.2, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0] {
                c.f64(v);
            }
            for _ in 0..36 {
                c.f64(0.0);
            }
            let speed = if i < 30 {
                25.0
            } else {
                5.0 + f64::from(i) * 0.1
            };
            for v in [speed, 0.0, 0.0, 0.0, 0.0, 0.01] {
                c.f64(v);
            }
            c.buf
        })
        .collect();
    let stream = measured_stream("nav_msgs/msg/Odometry", "/odom", &payloads);
    assert_eq!(stream.modality, Modality::EgoPose);
    assert_eq!(stream.dim_names.as_ref().expect("names")[0], "linear.x");
    let sat = stream
        .observed_saturation
        .expect("the velocity was measured");
    assert_eq!((sat.dim, sat.at_max), (0, 30), "the speed is pinned");

    // And the trajectory is still read: the velocity is read *beside* the pose, not instead of it.
    let bytes = build_mcap_series("nav_msgs/msg/Odometry", "/odom", &payloads);
    let path = write_temp_mcap(&bytes);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");
    assert_eq!(
        ingested.dataset.episodes[0]
            .ego_poses
            .as_ref()
            .expect("ego trajectory")
            .len(),
        40
    );
    assert_eq!(
        ingested.dataset.episodes[0].ego_frame.as_deref(),
        Some("base_link")
    );
}

#[test]
fn a_position_only_joint_state_is_summarized_exactly_as_before() {
    // The common case: a driver that publishes no velocity and no effort. Reading the two arrays it
    // does not carry must not widen the cell or rename a dimension, or every existing manipulation
    // recording's summary — and its content hash — would move for a field nobody added.
    let payloads: Vec<Vec<u8>> = (0..20)
        .map(|i: i32| {
            let mut c = Cdr::new();
            c.header("");
            c.u32(1);
            c.string("elbow");
            c.u32(1);
            c.f64(f64::from(i) * 0.01);
            c.u32(0); // velocity[]
            c.u32(0); // effort[]
            c.buf
        })
        .collect();
    let stream = measured_stream("sensor_msgs/msg/JointState", "/joint_states", &payloads);
    assert_eq!(stream.dim_names.as_ref().expect("names"), &["elbow"]);
    let stats = stream.observed_stats.expect("the positions were measured");
    assert_eq!((stats.min, stats.max), (0.0, 0.19));
    // One dimension in, one dimension out: the two arrays the driver does not publish contribute
    // nothing rather than a column of zeros, which would read as a joint frozen at the origin.
    assert!(stream
        .observed_dim_stats
        .as_ref()
        .is_none_or(|d| d.len() == 1));
}

/// One `tf2_msgs/msg/TFMessage` body carrying a single `base_link -> sensor` edge at height `z`.
fn tf_body_at_height(z: f64) -> Vec<u8> {
    let mut c = Cdr::new();
    c.u32(1); // one TransformStamped
    c.u32(0); // stamp.sec
    c.u32(0); // stamp.nanosec
    c.string("base_link"); // header.frame_id = parent
    c.string("sensor"); // child_frame_id
    for v in [0.0, 0.0, z, 0.0, 0.0, 0.0, 1.0] {
        c.f64(v);
    }
    c.buf
}

#[test]
fn a_rig_whose_frames_moved_is_not_read_as_one_that_stood_still() {
    // `/tf` hands each edge over as an open-ended transform per message, with nothing to bound one
    // sample from the next, so the reader keeps the first pose of each edge and drops the rest.
    // That is right for the `/tf_static` an unmoving rig republishes unchanged and wrong for a
    // pan-tilt head, an articulated trailer or an arm — every result that *places* a sensor is then
    // judged against the geometry at the start of the log. Silently, until now.
    let moving: Vec<Vec<u8>> = (0..10)
        .map(|i| tf_body_at_height(1.0 + f64::from(i) * 0.05))
        .collect();
    let bytes = build_mcap_series("tf2_msgs/msg/TFMessage", "/tf", &moving);
    let path = write_temp_mcap(&bytes);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");
    let note = ingested
        .report
        .unread_sources
        .iter()
        .find(|u| u.note.contains("republished with a different pose"))
        .unwrap_or_else(|| panic!("{:?}", ingested.report.unread_sources))
        .note
        .clone();
    assert!(note.contains("base_link -> sensor"), "{note}");
    // The first pose is what reached the CDM, which is what the disclosure is about.
    let tf = &ingested
        .dataset
        .calibration
        .as_ref()
        .expect("calibration")
        .transforms;
    assert_eq!(tf.len(), 1);
    assert_eq!(tf[0].pose.translation[2], 1.0);

    // A rig that republishes the same pose every message — what `/tf_static` does — says nothing.
    let still: Vec<Vec<u8>> = (0..10).map(|_| tf_body_at_height(1.0)).collect();
    let bytes = build_mcap_series("tf2_msgs/msg/TFMessage", "/tf_static", &still);
    let path = write_temp_mcap(&bytes);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");
    assert!(
        !ingested
            .report
            .unread_sources
            .iter()
            .any(|u| u.note.contains("republished with a different pose")),
        "an unmoving rig is not a coverage hole: {:?}",
        ingested.report.unread_sources
    );
}

/// One `geometry_msgs/msg/Twist` or `Wrench` body: six doubles and nothing else.
fn six_double_body(values: [f64; 6]) -> Vec<u8> {
    let mut c = Cdr::new();
    for v in values {
        c.f64(v);
    }
    c.buf
}

/// The stream's recomputed statistics, ingested through the real MCAP reader.
fn measured_stream(schema: &str, topic: &str, payloads: &[Vec<u8>]) -> veridex_core::cdm::Stream {
    let bytes = build_mcap_series(schema, topic, payloads);
    let path = write_temp_mcap(&bytes);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");
    ingested.dataset.episodes[0].streams[0].clone()
}

/// The findings a dataset produces under the default catalog.
fn findings_for(dataset: &veridex_core::cdm::Dataset) -> Vec<veridex_core::check::Finding> {
    let hash = veridex_core::content_hash(dataset);
    let engine = veridex_core::checks::default_engine().unwrap();
    engine
        .run(dataset, hash, &veridex_core::RunConfig::default())
        .findings
}

#[test]
fn a_commanded_velocity_pinned_at_its_rail_is_caught_end_to_end() {
    // `/cmd_vel` is a mobile base's action channel, and it was fingerprinted rather than measured —
    // so a run commanded at its speed limit throughout, the exact fault `STATISTICAL.SATURATED`
    // exists for on an actuator, reported nothing at all. Proven through the real reader rather than
    // against the decoder, because the value has to reach the CDM to be graded.
    let payloads: Vec<Vec<u8>> = (0..40)
        .map(|i: i32| {
            let x = if i < 30 {
                1.5
            } else {
                0.2 + f64::from(i) * 0.01
            };
            six_double_body([x, 0.0, 0.0, 0.0, 0.0, 0.0])
        })
        .collect();
    let stream = measured_stream("geometry_msgs/msg/Twist", "/cmd_vel", &payloads);
    assert_eq!(stream.modality, Modality::Action);
    let sat = stream
        .observed_saturation
        .expect("the commanded velocity was measured");
    assert_eq!((sat.dim, sat.at_max), (0, 30), "linear.x is the pinned one");
    // And the dimension is named by what it is, so a finding says which component is pinned.
    let dims = stream
        .observed_dim_stats
        .as_ref()
        .expect("per-dimension statistics");
    assert_eq!(dims.len(), 6);
    assert_eq!(stream.dim_names.as_ref().expect("names")[0], "linear.x");
}

#[test]
fn a_force_torque_sensor_clipped_through_contact_is_caught_end_to_end() {
    // The contact channel of a manipulation recording. Same shape as a `Twist`, same fault, and it
    // was unread for the same reason.
    let payloads: Vec<Vec<u8>> = (0..40)
        .map(|i: i32| {
            let z = if i < 30 {
                -50.0
            } else {
                -1.0 - f64::from(i) * 0.1
            };
            // Stamped, so the header-carrying branch is exercised end to end too.
            let mut c = Cdr::new();
            c.header("ft_link");
            for v in [0.0, 0.0, z, 0.0, 0.0, 0.0] {
                c.f64(v);
            }
            c.buf
        })
        .collect();
    let stream = measured_stream("geometry_msgs/msg/WrenchStamped", "/ft_sensor", &payloads);
    assert_eq!(stream.modality, Modality::TactileForceTorque);
    let sat = stream.observed_saturation.expect("the force was measured");
    assert_eq!((sat.dim, sat.at_min), (2, 30), "force.z is the pinned one");
    assert_eq!(stream.dim_names.as_ref().expect("names")[2], "force.z");
}

#[test]
fn a_one_scalar_reading_is_named_by_what_it_measures_end_to_end() {
    // Four schemas share this layout, and calling the dimension `value` would leave a finding that
    // cannot say what is wrong. A probe frozen at a constant is the fault here.
    let payloads: Vec<Vec<u8>> = (0..40)
        .map(|_| {
            let mut c = Cdr::new();
            c.header("probe");
            c.f64(21.5);
            c.f64(0.01);
            c.buf
        })
        .collect();
    let stream = measured_stream("sensor_msgs/msg/Temperature", "/temperature", &payloads);
    assert_eq!(stream.dim_names.as_ref().expect("names"), &["temperature"]);
    let stats = stream.observed_stats.expect("the reading was measured");
    assert_eq!((stats.min, stats.max), (21.5, 21.5));
}

/// One `sensor_msgs/msg/Range` body over the sensor's own `[min_range, max_range]` window.
fn range_body(range: f32) -> Vec<u8> {
    let mut c = Cdr::new();
    c.header("sonar");
    c.u8(0); // radiation_type
    c.f32(0.5); // field_of_view
    c.f32(0.2); // min_range
    c.f32(4.0); // max_range
    c.f32(range);
    c.buf
}

#[test]
fn a_rangefinder_that_saw_nothing_is_not_reported_as_a_steady_probe() {
    // A sonar reports "nothing there" by publishing outside its own window. Summarizing those as
    // distances would make a probe that saw nothing all run look like a perfectly steady one — which
    // is a defect it does not have, hiding the ones it might.
    let blind: Vec<Vec<u8>> = (0..40).map(|_| range_body(f32::INFINITY)).collect();
    let stream = measured_stream("sensor_msgs/msg/Range", "/sonar", &blind);
    assert_eq!(
        stream.observed_stats, None,
        "no reading measured anything, so there is nothing to summarize"
    );
    // A working one is measured, which is what makes the silence above a statement rather than a
    // limitation of the reader.
    let working: Vec<Vec<u8>> = (0..40)
        .map(|i: i32| range_body(0.5 + i as f32 * 0.05))
        .collect();
    let stream = measured_stream("sensor_msgs/msg/Range", "/sonar", &working);
    let stats = stream.observed_stats.expect("the readings were measured");
    assert!(stats.min >= 0.2 && stats.max <= 4.0, "{stats:?}");
}

#[test]
fn a_planar_scanner_that_recorded_nothing_is_reported_end_to_end() {
    // A `LaserScan` is what most mobile robots publish, and a scanner whose driver lost its sensor
    // publishes a full, well-formed, correctly-timed sweep of infinities. Its returns feed the same
    // density summary a `PointCloud2`'s points do, so the fault already had a name.
    let sweep = |measured: bool| {
        let mut c = Cdr::new();
        c.header("laser");
        for v in [-1.57f32, 1.57, 0.01, 0.0, 0.1, 0.1, 10.0] {
            c.f32(v);
        }
        c.u32(16);
        for _ in 0..16 {
            c.f32(if measured { 2.5 } else { f32::INFINITY });
        }
        c.u32(0); // no intensities
        c.buf
    };
    let dead: Vec<Vec<u8>> = (0..20).map(|_| sweep(false)).collect();
    let stream = measured_stream("sensor_msgs/msg/LaserScan", "/scan", &dead);
    assert_eq!(stream.modality, Modality::PointCloud);
    let counts = stream
        .observed_point_counts
        .expect("the returns were counted");
    assert_eq!((counts.message_count, counts.empty), (20, 20));

    let healthy: Vec<Vec<u8>> = (0..20).map(|_| sweep(true)).collect();
    let counts = measured_stream("sensor_msgs/msg/LaserScan", "/scan", &healthy)
        .observed_point_counts
        .expect("counted");
    assert_eq!((counts.min, counts.max, counts.empty), (16, 16, 0));
}

#[test]
fn a_compressed_camera_is_graded_like_a_raw_one_end_to_end() {
    // Most real bags record their cameras compressed, so the dead camera has to be caught on both
    // spellings of the topic. A payload of zero bytes needs no codec to recognize.
    let empty = |_: i32| {
        let mut c = Cdr::new();
        c.header("camera_front");
        c.string("jpeg");
        c.u32(0);
        c.buf
    };
    let payloads: Vec<Vec<u8>> = (0..20).map(empty).collect();
    let bytes = build_mcap_series(
        "sensor_msgs/msg/CompressedImage",
        "/camera/image_raw/compressed",
        &payloads,
    );
    let path = write_temp_mcap(&bytes);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");
    let stream = &ingested.dataset.episodes[0].streams[0];
    assert_eq!(stream.modality, Modality::Video);
    let dims = stream
        .observed_image_dims
        .expect("the frames were measured");
    assert_eq!((dims.message_count, dims.empty), (20, 20));

    let codes: Vec<String> = findings_for(&ingested.dataset)
        .iter()
        .map(|f| f.code.clone())
        .filter(|c| c.starts_with("AUTONOMY.IMAGE"))
        .collect();
    assert!(
        codes.iter().any(|c| c == "AUTONOMY.IMAGE_EMPTY"),
        "{codes:?}"
    );
    assert!(
        !codes.iter().any(|c| c == "AUTONOMY.IMAGE_UNMEASURED"),
        "the frames were measured, so nothing abstains: {codes:?}"
    );
}

/// One `sensor_msgs/msg/Imu` body: orientation is declared absent (`covariance[0] = -1`), as a bare
/// gyro/accelerometer publishes it; angular velocity and linear acceleration are provided.
fn imu_body(angular: [f64; 3], linear: [f64; 3]) -> Vec<u8> {
    let mut c = Cdr::new();
    c.header("imu_link");
    for _ in 0..4 {
        c.f64(0.0); // orientation, zero-filled
    }
    c.f64(-1.0); // orientation_covariance[0]: not provided
    for _ in 0..8 {
        c.f64(0.0);
    }
    for v in angular {
        c.f64(v);
    }
    for _ in 0..9 {
        c.f64(0.0);
    }
    for v in linear {
        c.f64(v);
    }
    for _ in 0..9 {
        c.f64(0.0);
    }
    c.buf
}

#[test]
fn an_accelerometer_clipping_at_its_rail_is_caught_end_to_end() {
    // A ±16 g accelerometer railed at 156.9 m/s² for 30 of 40 samples: the sensor is reporting its
    // own limit, not the world, and every measurement above it is lost. Nothing about the
    // recording's structure or timing says so — only the values.
    let payloads: Vec<Vec<u8>> = (0..40)
        .map(|i: i32| {
            let z = if i < 30 { 156.9 } else { 9.81 + i as f64 * 0.1 };
            imu_body([0.01 * i as f64, 0.0, 0.0], [0.0, 0.0, z])
        })
        .collect();
    let bytes = build_mcap_series("sensor_msgs/msg/Imu", "/imu/data", &payloads);
    let path = write_temp_mcap(&bytes);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");

    let stream = &ingested.dataset.episodes[0].streams[0];
    let sat = stream
        .observed_saturation
        .expect("imu values were measured");
    assert_eq!(sat.dim, 9, "the z accelerometer axis is dimension 9");
    assert_eq!(sat.at_max, 30);

    // The orientation the driver declared absent was held out, so it contributes no dimension —
    // ten slots, of which only the six provided ones carry statistics.
    let dims = stream
        .observed_dim_stats
        .as_ref()
        .expect("per-dimension statistics");
    assert!(
        dims.iter().all(|d| d.dim >= 4),
        "a quaternion the IMU never published must not be summarized: {dims:?}"
    );

    let engine = veridex_core::checks::default_engine().unwrap();
    let hash = veridex_core::content_hash(&ingested.dataset);
    let verdict = engine.run(&ingested.dataset, hash, &veridex_core::RunConfig::default());
    assert!(
        verdict
            .findings
            .iter()
            .any(|f| f.code == "STATISTICAL.SATURATED"),
        "a railed accelerometer must reach the verdict: {:?}",
        verdict.findings.iter().map(|f| &f.code).collect::<Vec<_>>()
    );
}

#[test]
fn a_topic_that_reorders_its_joints_is_refused_rather_than_mismeasured() {
    // `JointState` guarantees only that `position[i]` belongs to `name[i]` *in that message*.
    // Nothing says two messages order their joints alike, and a publisher aggregating several
    // sources is exactly where they might not. Accumulating positionally across a reordering folds
    // two joints into one dimension — a statistic for a joint that does not exist, named after
    // whichever came first. Veridex declines the stream and says so instead.
    let payloads: Vec<Vec<u8>> = (0..40)
        .map(|i: i32| {
            let (a, b) = (i as f64 * 0.01, 2.0);
            // Halfway through, the publisher swaps the two joints round.
            if i < 20 {
                joint_state_body(&["shoulder", "elbow"], &[a, b])
            } else {
                joint_state_body(&["elbow", "shoulder"], &[b, a])
            }
        })
        .collect();
    let bytes = build_mcap_series("sensor_msgs/msg/JointState", "/joint_states", &payloads);
    let path = write_temp_mcap(&bytes);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");

    let stream = &ingested.dataset.episodes[0].streams[0];
    assert_eq!(stream.observed_stats, None, "nothing was summarized");
    assert_eq!(stream.observed_saturation, None);
    assert_eq!(stream.dim_names, None);
    assert!(
        ingested
            .report
            .unread_sources
            .iter()
            .any(|u| u.source_path == "/joint_states" && u.note.contains("joint set")),
        "the refusal must be disclosed: {:?}",
        ingested.report.unread_sources
    );

    // And it reaches the verdict, where a reader will actually meet it.
    let engine = veridex_core::checks::default_engine().unwrap();
    let hash = veridex_core::content_hash(&ingested.dataset);
    let verdict = engine.run_over_with_unread(
        &ingested.dataset,
        hash,
        &veridex_core::RunConfig::default(),
        veridex_core::CoverageNote::Full,
        &ingested.report.unread_sources,
    );
    assert!(
        verdict
            .findings
            .iter()
            .any(|f| f.code == "COVERAGE.SOURCE_UNREAD"),
        "{:?}",
        verdict.findings.iter().map(|f| &f.code).collect::<Vec<_>>()
    );
}

#[test]
fn a_gnss_stream_is_measured_rather_than_only_fingerprinted() {
    // `NavSatFix` was the one AV message body the CDR decoder did not read, so a rig's GNSS stream
    // was fingerprinted and every statistical check abstained on it: a receiver frozen at one fix,
    // publishing NaNs, or railed at a coordinate limit reported nothing at all, while the same
    // faults on the IMU beside it were caught.
    let dir = tempfile::tempdir().unwrap();
    let rig = dir.path().join("av.mcap");
    veridex_demo::mcap::write(&rig, "av").expect("write the demo rig");
    let ingested = default_registry()
        .ingest(&Source::Local(rig), &IngestOptions::default())
        .expect("the rig ingests");

    let gnss = ingested.dataset.episodes[0]
        .streams
        .iter()
        .find(|s| s.name == "/gps/fix")
        .expect("the GNSS stream");
    let stats = gnss
        .observed_stats
        .expect("latitude/longitude/altitude are decoded and summarized");
    // The demo drives north from ~37.4°N, so latitude is the moving one and the summary spans it.
    assert!(
        stats.min >= -180.0 && stats.max <= 180.0,
        "coordinates are in range: {stats:?}"
    );
    assert!(
        stats.max > stats.min,
        "the fix moves, so a frozen receiver would look different: {stats:?}"
    );
    // Per dimension, so a fault in longitude alone is visible rather than averaged away.
    let dims = gnss
        .observed_dim_stats
        .as_ref()
        .expect("per-dimension statistics");
    assert_eq!(dims.len(), 3, "latitude, longitude, altitude");

    // And the check family no longer abstains on it.
    let hash = veridex_core::content_hash(&ingested.dataset);
    let engine = veridex_core::checks::default_engine().unwrap();
    let verdict = engine.run(&ingested.dataset, hash, &veridex_core::RunConfig::default());
    let unmeasured = verdict
        .findings
        .iter()
        .find(|f| f.code == "STATISTICAL.UNMEASURED_VALUES")
        .map(|f| f.message.clone())
        .unwrap_or_default();
    assert!(
        !unmeasured.contains("/gps/fix"),
        "the GNSS stream is measured now: {unmeasured}"
    );
    assert!(
        !unmeasured.contains("/imu/data"),
        "and so is the IMU the demo exists to show drifting: {unmeasured}"
    );
}

#[test]
fn the_demo_rig_hashes_the_same_on_every_machine() {
    // The content hash is what a certificate binds to, and `verify` reports a mismatch as tampering.
    // So a hash that depends on *where* it was computed is not a cosmetic problem: it means a
    // certificate issued on one machine fails against byte-identical data on another, and fails by
    // accusing the data.
    //
    // The demo rig did exactly that, and nothing caught it. `canonical_golden` pins the *encoding*
    // over a fixed JSON fixture, so it cannot see a difference that enters through the data; every
    // other hash test in the suite is relative — two datasets hash alike, or differently — and holds
    // under any per-machine offset. This is the missing third kind: one real dataset, generated and
    // read end to end, against a value written down.
    //
    // The bug it was written for: the demo's IMU body carried `phase.sin()` and `phase.cos()` as raw
    // `f64` bytes, and Rust does not promise those are bit-identical across platforms. One unit in
    // the last place changed a message's bytes, so its fingerprint, so the whole recording's hash —
    // macOS and Linux disagreed about a dataset neither had modified.
    //
    // If this value ever needs changing, that is fine and expected — a new CDM field, a new demo
    // sensor. What is *not* fine is it differing between two machines on one commit, which is what
    // this pins.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("av.mcap");
    veridex_demo::mcap::write(&path, "av").expect("write the demo rig");
    let d = McapAdapter
        .ingest(&Source::Local(path.clone()), &IngestOptions::default())
        .expect("ingest")
        .dataset;
    assert_eq!(
        veridex_core::content_hash(&d).to_hex(),
        "774d9b27b4a1e99b3f327b14781a605d7d5457db22ee65f34425c55c4e355b16",
        "the demo rig's content hash must not depend on the machine that computed it"
    );

    // And the file itself is *not* byte-reproducible — the MCAP writer emits its summary section in
    // hash-map order — which is the point worth stating: the CDM hash describes the recording, not
    // the container's incidental layout. Two byte-different files of one recording hash alike.
    // Same file *name*, different directory: the dataset's name is its file stem and is hashed, so
    // writing the second copy as `again.mcap` would compare two differently-named datasets and prove
    // nothing.
    let other = tempfile::tempdir().expect("tempdir");
    let second = other.path().join("av.mcap");
    veridex_demo::mcap::write(&second, "av").expect("write it again");
    let again = McapAdapter
        .ingest(&Source::Local(second.clone()), &IngestOptions::default())
        .expect("ingest")
        .dataset;
    assert_eq!(
        veridex_core::content_hash(&d).to_hex(),
        veridex_core::content_hash(&again).to_hex(),
        "two writes of one recording must hash alike"
    );
    assert_ne!(
        std::fs::read(&path).expect("read"),
        std::fs::read(&second).expect("read"),
        "…and this is only meaningful while the two files genuinely differ byte for byte"
    );
}

#[test]
fn a_receiver_that_lost_the_sky_moves_nothing_but_its_own_status() {
    // The demo rig twice: as recorded, and with a satellite receiver that lost its fix a fifth of
    // the way in and said so, while its driver kept publishing the last position it had.
    //
    // The assertion is the whole claim. The two reports differ by exactly one finding, because the
    // outage leaves no trace anywhere else: a no-fix message still arrives on time, so rate, gap,
    // jitter, rig sync and the start/end offsets all see a healthy stream, and the coordinates that
    // did land are ordinary ones that `autonomy.gnss-plausibility` passes. Before this check, a
    // recording whose receiver had no fix for four fifths of a drive was, in a report, identical to
    // one that never lost it — and certified `world-model-ready` on GNSS.
    let dir = tempfile::tempdir().expect("tempdir");
    let codes = |variant: &str| -> Vec<String> {
        let path = dir.path().join(format!("{variant}.mcap"));
        veridex_demo::mcap::write(&path, variant).expect("write the demo rig");
        let d = McapAdapter
            .ingest(&Source::Local(path), &IngestOptions::default())
            .expect("ingest")
            .dataset;
        let engine = veridex_core::checks::default_engine().expect("the standard catalog");
        let hash = veridex_core::content_hash(&d);
        let mut codes: Vec<String> = engine
            .run(&d, hash, &veridex_core::RunConfig::default())
            .findings
            .into_iter()
            .map(|f| f.code)
            .collect();
        codes.sort();
        codes
    };

    let healthy = codes("av");
    let lost = codes("av-no-fix");
    let added: Vec<&String> = lost.iter().filter(|c| !healthy.contains(c)).collect();
    let removed: Vec<&String> = healthy.iter().filter(|c| !lost.contains(c)).collect();
    // Plus the one abstention losing the fix forces: the fixes before the outage span a fifth of a
    // second, too short to measure motion over, so the receiver could not be compared with the
    // odometry — and a comparison that never ran must not read as agreement.
    assert_eq!(
        added,
        ["AUTONOMY.GNSS_NO_FIX", "AUTONOMY.GNSS_ODOMETRY_UNCOMPARED"]
            .iter()
            .collect::<Vec<_>>(),
        "losing the fix must add exactly the finding that counts it"
    );
    assert!(
        removed.is_empty(),
        "and must not silence anything else: {removed:?}"
    );
    assert!(
        !healthy.contains(&"AUTONOMY.GNSS_NO_FIX".to_string()),
        "the healthy rig must not be flagged"
    );
}

#[test]
fn a_cloud_that_names_its_coordinates_wrong_moves_nothing_but_the_layout() {
    // The demo rig twice: as recorded, and with a LiDAR publisher that spelled the coordinate
    // fields `X`, `Y`, `Z`.
    //
    // The assertion is the whole claim. The two reports differ by exactly one finding, because the
    // mislabelled record leaves no trace anywhere else: every sweep is well-formed and full of its
    // thousand points, so the density rules count a healthy sensor, every body decodes, the stride
    // and the payload are a healthy sweep's, the messages arrive on the sensor's cadence so rate,
    // gap, jitter, rig sync and the start/end offsets all pass, and the transform tree places the
    // LiDAR exactly where it was. Before this check, a rig whose point clouds no loader can read as
    // geometry was, in a report, identical to one whose clouds it can — and certified
    // `world-model-ready` on them.
    let dir = tempfile::tempdir().expect("tempdir");
    let codes = |variant: &str| -> Vec<String> {
        let path = dir.path().join(format!("{variant}.mcap"));
        veridex_demo::mcap::write(&path, variant).expect("write the demo rig");
        let d = McapAdapter
            .ingest(&Source::Local(path), &IngestOptions::default())
            .expect("ingest")
            .dataset;
        let engine = veridex_core::checks::default_engine().expect("the standard catalog");
        let hash = veridex_core::content_hash(&d);
        let mut codes: Vec<String> = engine
            .run(&d, hash, &veridex_core::RunConfig::default())
            .findings
            .into_iter()
            .map(|f| f.code)
            .collect();
        codes.sort();
        codes
    };

    let healthy = codes("av");
    let mislabelled = codes("av-mislabelled-cloud");
    let added: Vec<&String> = mislabelled
        .iter()
        .filter(|c| !healthy.contains(c))
        .collect();
    let removed: Vec<&String> = healthy
        .iter()
        .filter(|c| !mislabelled.contains(c))
        .collect();
    assert_eq!(
        added,
        ["AUTONOMY.POINT_CLOUD_NO_GEOMETRY"]
            .iter()
            .collect::<Vec<_>>(),
        "a record that does not name the coordinates must add exactly the finding that says so"
    );
    assert!(
        removed.is_empty(),
        "and must not silence anything else: {removed:?}"
    );
    assert!(
        !healthy.contains(&"AUTONOMY.POINT_CLOUD_NO_GEOMETRY".to_string()),
        "the healthy rig must not be flagged"
    );
}

#[test]
fn a_rig_whose_driver_reported_itself_broken_is_caught_end_to_end() {
    // The demo rig with the `/diagnostics` topic a ROS rig publishes by default, on which the
    // LiDAR's own driver reports `ERROR: laser returns stopped` for most of the drive.
    //
    // The whole claim is that nothing else sees it. The sweeps keep coming — full of points, on
    // cadence, in the right coordinate frame, with every body decoding — so the structural family
    // sees frames, the temporal family sees a clean 10 Hz, the density and layout rules pass, the
    // transform tree places the sensor, and the only record that the hardware had failed is the
    // rig's own account of itself, beside the data, which nothing read.
    let dir = tempfile::tempdir().expect("tempdir");
    let read = |variant: &str| -> veridex_core::cdm::Dataset {
        let path = dir.path().join(format!("{variant}.mcap"));
        veridex_demo::mcap::write(&path, variant).expect("write the demo rig");
        McapAdapter
            .ingest(&Source::Local(path), &IngestOptions::default())
            .expect("ingest")
            .dataset
    };
    let codes = |d: &veridex_core::cdm::Dataset| -> Vec<String> {
        let engine = veridex_core::checks::default_engine().expect("the standard catalog");
        let hash = veridex_core::content_hash(d);
        let mut codes: Vec<String> = engine
            .run(d, hash, &veridex_core::RunConfig::default())
            .findings
            .into_iter()
            .map(|f| f.code)
            .collect();
        codes.sort();
        codes.dedup();
        codes
    };

    let sick = read("av-sick-lidar");
    // The CDM carries what the components said, keyed by component rather than by topic.
    let diagnostics = sick.episodes[0]
        .streams
        .iter()
        .find(|s| s.name == "/diagnostics")
        .expect("the diagnostics stream");
    assert_eq!(
        diagnostics.modality,
        veridex_core::cdm::Modality::Diagnostics,
        "a health topic reports on the rig rather than measuring the world"
    );
    let components = diagnostics
        .observed_diagnostics
        .as_ref()
        .expect("the statuses decoded");
    assert_eq!(components.len(), 2, "{components:?}");
    let lidar = components
        .iter()
        .find(|c| c.name == "velodyne: Hardware")
        .expect("the LiDAR reported on itself");
    assert_eq!(lidar.messages, 11);
    assert_eq!(lidar.error, 10);
    assert_eq!(lidar.detail.as_deref(), Some("laser returns stopped"));

    // And the sweeps it was reporting on are healthy by every other measure, which is the point.
    let cloud = sick.episodes[0]
        .streams
        .iter()
        .find(|s| s.name == "/lidar/points")
        .expect("the LiDAR stream");
    let counts = cloud.observed_point_counts.expect("point counts decoded");
    assert_eq!(counts.empty, 0, "the clouds are full");

    let healthy = codes(&read("av"));
    let added: Vec<String> = codes(&sick)
        .into_iter()
        .filter(|c| !healthy.contains(c))
        .collect();
    assert_eq!(
        added,
        ["AUTONOMY.HARDWARE_ERROR"],
        "adding the rig's own account of itself must add exactly the finding that reads it"
    );
}

#[test]
fn a_recording_made_on_simulated_time_says_so_end_to_end() {
    // The same five-sensor rig, recorded in a simulator: the only difference is the
    // `rosgraph_msgs/msg/Clock` topic every node in a graph running with `use_sim_time` takes its
    // time from. Nothing else about such a recording reads as synthetic — the topics are a rig's
    // topics, the cadences a rig's cadences, the transform tree a rig's tree — so a simulated drive
    // and a real one graded identically, and a corpus pooling both could not tell them apart.
    let dir = tempfile::tempdir().expect("tempdir");
    let read = |variant: &str| -> veridex_core::cdm::Dataset {
        let path = dir.path().join(format!("{variant}.mcap"));
        veridex_demo::mcap::write(&path, variant).expect("write the demo rig");
        McapAdapter
            .ingest(&Source::Local(path), &IngestOptions::default())
            .expect("ingest")
            .dataset
    };
    let codes = |d: &veridex_core::cdm::Dataset| -> Vec<String> {
        let engine = veridex_core::checks::default_engine().expect("the standard catalog");
        let hash = veridex_core::content_hash(d);
        let mut codes: Vec<String> = engine
            .run(d, hash, &veridex_core::RunConfig::default())
            .findings
            .into_iter()
            .map(|f| f.code)
            .collect();
        codes.sort();
        codes.dedup();
        codes
    };

    let sim = read("av-simulated");
    // The recording's own inventory is where this comes from, not an inference from the data.
    assert!(
        sim.metadata
            .iter()
            .any(|(k, v)| k == veridex_core::cdm::META_ROS_TIME_SOURCE
                && v == veridex_core::cdm::ROS_TIME_SOURCE_SIMULATED),
        "{:?}",
        sim.metadata
    );
    // And it answers the `clock` provenance question, which every other bag leaves unanswered.
    let clock = sim
        .provenance
        .iter()
        .flat_map(|p| p.elements.iter())
        .find(|e| e.key == "clock")
        .expect("a simulated recording states its clock");
    assert_eq!(clock.class, veridex_core::cdm::ProvenanceClass::Known);

    let real = codes(&read("av"));
    let simulated = codes(&sim);
    let added: Vec<String> = simulated
        .iter()
        .filter(|c| !real.contains(c))
        .cloned()
        .collect();
    let gone: Vec<String> = real
        .iter()
        .filter(|c| !simulated.contains(c))
        .cloned()
        .collect();
    assert_eq!(
        added,
        ["PROVENANCE.SIMULATED_CLOCK"],
        "a simulated recording must add exactly the finding that says so"
    );
    assert_eq!(
        gone,
        ["PROVENANCE.MISSING_CLOCK"],
        "…and stop reporting the clock as unknown, because the recording does say"
    );
}

#[test]
fn a_recorder_path_and_unconsented_imagery_are_reported_end_to_end() {
    // The provenance a recorder writes about itself, read through a real file rather than a
    // hand-built CDM. Two facts about this bag that nothing in the report named before: its lineage
    // string carries the home directory of the person who recorded it, and it carries camera
    // imagery with no record of the permission it was taken under.
    let camera_bag = |lineage: Option<&str>, consent: Option<&str>| -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut w = mcap::Writer::new(Cursor::new(&mut out)).expect("writer");
            let schema = w
                .add_schema("sensor_msgs/msg/Image", "ros2msg", b"")
                .unwrap();
            let chan = w
                .add_channel(schema, "/camera/image_raw", "cdr", &BTreeMap::new())
                .unwrap();
            for (seq, t) in (0..6u64).map(|i| (i, i * 33_333_333)) {
                w.write_to_known_channel(
                    &mcap::records::MessageHeader {
                        channel_id: chan,
                        sequence: seq as u32,
                        log_time: t,
                        publish_time: t,
                    },
                    b"payload",
                )
                .unwrap();
            }
            let mut meta = BTreeMap::new();
            meta.insert("license".to_string(), "CC-BY-4.0".to_string());
            if let Some(l) = lineage {
                meta.insert("source_dataset".to_string(), l.to_string());
            }
            if let Some(c) = consent {
                meta.insert("consent_status".to_string(), c.to_string());
            }
            w.write_metadata(&mcap::records::Metadata {
                name: "recording_info".to_string(),
                metadata: meta,
            })
            .expect("write metadata");
            w.finish().expect("finish");
        }
        out
    };
    let codes = |bytes: &[u8]| -> Vec<String> {
        let path = write_temp_mcap(bytes);
        let mut d = McapAdapter
            .ingest(
                &Source::Local(path.to_path_buf()),
                &IngestOptions::default(),
            )
            .expect("ingest")
            .dataset;
        d.canonicalize_order();
        let engine = veridex_core::checks::default_engine().expect("the standard catalog");
        let hash = veridex_core::content_hash(&d);
        let mut codes: Vec<String> = engine
            .run(&d, hash, &veridex_core::RunConfig::default())
            .findings
            .into_iter()
            .map(|f| f.code)
            .collect();
        codes.sort();
        codes.dedup();
        codes
    };

    let leaky = codes(&camera_bag(
        Some("/home/aileen/ros2_ws/bags/warehouse_2026_01_04"),
        None,
    ));
    assert!(
        leaky.contains(&"PROVENANCE.PERSONAL_DATA".to_string()),
        "the lineage names the person who recorded it: {leaky:?}"
    );
    assert!(
        leaky.contains(&"PROVENANCE.IMAGERY_WITHOUT_CONSENT".to_string()),
        "imagery and no consent record: {leaky:?}"
    );

    // The same bag with a path that names nobody and a recorded consent status: both findings are
    // gone, and nothing else about the bag changed.
    let clean = codes(&camera_bag(
        Some("/srv/datasets/warehouse_2026_01_04"),
        Some("written consent on file, operators only"),
    ));
    for code in [
        "PROVENANCE.PERSONAL_DATA",
        "PROVENANCE.IMAGERY_WITHOUT_CONSENT",
    ] {
        assert!(
            !clean.contains(&code.to_string()),
            "{code} must not fire on a bag that answers both questions: {clean:?}"
        );
    }
}

#[test]
fn the_receiver_and_the_odometry_are_compared_end_to_end_and_a_jump_parts_them() {
    // Through the real adapter: the demo rig's `NavSatFix` and `Odometry` bodies are decoded, the
    // receiver's travel is summarized without its coordinates, and the two accounts are compared.
    let dir = tempfile::tempdir().expect("tempdir");
    let run = |variant: &str| {
        let path = dir.path().join(format!("{variant}.mcap"));
        veridex_demo::mcap::write(&path, variant).expect("write the demo rig");
        let d = McapAdapter
            .ingest(&Source::Local(path), &IngestOptions::default())
            .expect("ingest")
            .dataset;
        let travel = d.episodes[0]
            .streams
            .iter()
            .find_map(|s| s.observed_gnss_travel.clone());
        let findings = veridex_core::checks::autonomy::GnssOdometryAgreement.run(&d);
        (travel, findings)
    };

    // The healthy rig drives 10 m/s for a second on both sources: compared, and agreeing.
    let (travel, findings) = run("av");
    let travel = travel.expect("the receiver's travel was summarized");
    assert_eq!(travel.len(), 1);
    assert_eq!(travel[0].fixes, 11);
    assert!((travel[0].displacement_m - 10.0).abs() < 0.1, "{travel:?}");
    assert!(findings.is_empty(), "{findings:#?}");
    // Distances and timestamps only: nothing that locates the drive reaches the serialized CDM.
    let json = serde_json::to_string(&travel).unwrap();
    assert!(!json.contains("37.") && !json.contains("122."), "{json}");

    // One odometry message lands 50 m further on: the odometry now says 60 m, the receiver 10.
    let (_, findings) = run("av-ego-jump");
    assert_eq!(findings.len(), 1, "{findings:#?}");
    assert_eq!(findings[0].code, "AUTONOMY.GNSS_ODOMETRY_DISAGREE");
    assert!(
        findings[0].message.contains("GNSS 10.0 m")
            && findings[0].message.contains("odometry 60.0 m"),
        "{}",
        findings[0].message
    );
}

#[test]
fn the_imu_and_the_odometry_are_compared_end_to_end_and_a_railed_gyro_parts_them() {
    let dir = tempfile::tempdir().expect("tempdir");
    let run = |variant: &str| {
        let path = dir.path().join(format!("{variant}.mcap"));
        veridex_demo::mcap::write(&path, variant).expect("write the demo rig");
        let d = McapAdapter
            .ingest(&Source::Local(path), &IngestOptions::default())
            .expect("ingest")
            .dataset;
        let rotation = d.episodes[0]
            .streams
            .iter()
            .find_map(|s| s.observed_imu_rotation.clone());
        let findings = veridex_core::checks::autonomy::ImuOdometryAgreement.run(&d);
        (rotation, findings)
    };

    // The healthy rig sways a little and drives straight: compared, and agreeing.
    let (rotation, findings) = run("av");
    let rotation = rotation.expect("the IMU's rotation was summarized");
    assert_eq!(rotation.len(), 1);
    assert_eq!(rotation[0].samples, 101);
    assert!(rotation[0].rotation_rad < 0.05, "{rotation:?}");
    assert!(findings.is_empty(), "{findings:#?}");

    // A gyro pinned at 250 °/s for 0.7 s reports a 175° turn the odometry never made.
    let (_, findings) = run("av-railed-gyro");
    assert_eq!(findings.len(), 1, "{findings:#?}");
    assert_eq!(findings[0].code, "AUTONOMY.IMU_ODOMETRY_DISAGREE");
    assert!(
        findings[0].message.contains("IMU 175.0°, odometry 0.0°"),
        "{}",
        findings[0].message
    );
}

/// A chunk that declares more uncompressed bytes than its stream holds is refused by name, and
/// promptly. The `mcap` crate's zstd reader waits for the declared size and spins forever on a
/// stream that ends short of it: one flipped bit in `uncompressed_size` hung `veridex check` on a
/// 1.8 KB file. Run on a thread with a deadline, so a regression fails here instead of hanging the
/// suite.
#[test]
fn a_chunk_that_unpacks_short_of_its_declared_size_is_refused_rather_than_hanging_the_reader() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("short.mcap");
    veridex_demo::mcap::write(&path, "stuck").unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    // The first Chunk record (opcode 0x06) after the magic: its body opens with start(8), end(8),
    // then uncompressed_size(8). Declare far more than the zstd stream unpacks to.
    let mut at = 8usize;
    let chunk = loop {
        let len = u64::from_le_bytes(bytes[at + 1..at + 9].try_into().unwrap()) as usize;
        if bytes[at] == 0x06 {
            break at;
        }
        at += 9 + len;
    };
    let size_at = chunk + 9 + 16;
    let declared = u64::from_le_bytes(bytes[size_at..size_at + 8].try_into().unwrap());
    bytes[size_at..size_at + 8].copy_from_slice(&(declared + 50_000).to_le_bytes());
    std::fs::write(&path, &bytes).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let source = veridex_core::adapter::Source::Local(path.clone());
    std::thread::spawn(move || {
        let out = veridex_core::adapter::mcap::McapAdapter
            .ingest(&source, &veridex_core::adapter::IngestOptions::default());
        let _ = tx.send(out.map(|_| ()).map_err(|e| e.to_string()));
    });
    let out = rx
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the ingest finished rather than spinning on the short chunk");
    let err = out.expect_err("a short chunk is refused");
    assert!(
        err.contains("produces only"),
        "refused by name, as unpacking short of its declaration: {err}"
    );
}

/// A real `can_msgs/msg/Frame` CDR body, as a SocketCAN bridge publishes it.
fn can_frame_body(id: u32, is_error: bool) -> Vec<u8> {
    let mut b = vec![0x00, 0x01, 0x00, 0x00]; // CDR_LE encapsulation
    b.extend_from_slice(&1_700_000_000i32.to_le_bytes()); // stamp.sec
    b.extend_from_slice(&0u32.to_le_bytes()); // stamp.nanosec
    b.extend_from_slice(&5u32.to_le_bytes()); // frame_id length, NUL included
    b.extend_from_slice(b"can0\0");
    while (b.len() - 4) % 4 != 0 {
        b.push(0);
    }
    b.extend_from_slice(&id.to_le_bytes());
    b.extend_from_slice(&[0, 0, u8::from(is_error), 8]); // rtr, extended, error, dlc
    b.extend_from_slice(&[0x5a; 8]);
    b
}

/// An MCAP holding one CAN topic, whose frames at the given indices are error frames.
fn can_topic_mcap(frames: usize, error_at: impl Fn(usize) -> bool) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut writer = mcap::Writer::new(Cursor::new(&mut out)).expect("writer");
        let schema = writer
            .add_schema("can_msgs/msg/Frame", "ros2msg", b"")
            .expect("schema");
        let channel = writer
            .add_channel(schema, "/can/rx", "cdr", &BTreeMap::new())
            .expect("channel");
        for i in 0..frames {
            let t = i as u64 * 1_000_000;
            let body = match error_at(i) {
                // No ACK, then bus-off: a node stopped acknowledging and the controller gave up.
                true => can_frame_body(0x020 | 0x040, true),
                false => can_frame_body(0x0c4, false),
            };
            writer
                .write_to_known_channel(
                    &mcap::records::MessageHeader {
                        channel_id: channel,
                        sequence: i as u32,
                        log_time: t,
                        publish_time: t,
                    },
                    &body,
                )
                .expect("message");
        }
        writer.finish().expect("finish");
    }
    out
}

#[test]
fn a_can_bus_reporting_error_frames_is_a_hardware_error() {
    // A CAN topic keeps its rate while the bus fails: the bridge publishes the controller's error
    // frames on the same topic, so every timing check sees a healthy stream. One frame in four here
    // is the controller reporting no ACK and bus-off.
    let path = write_temp_mcap(&can_topic_mcap(400, |i| i % 4 == 0));
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");
    let findings = veridex_core::checks::autonomy::ReportedHealth {
        max_error_fraction: 0.1,
    }
    .run(&ingested.dataset);
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0].code, "AUTONOMY.HARDWARE_ERROR");
    assert!(
        findings[0]
            .message
            .contains("`CAN bus` reported `ERROR` on 100 of its 400 status(es)"),
        "{}",
        findings[0].message
    );
    assert!(
        findings[0]
            .message
            .contains("error frame: no ACK on transmission, bus off"),
        "quotes the controller's own error class: {}",
        findings[0].message
    );
}

#[test]
fn a_healthy_can_bus_is_read_and_reports_nothing() {
    let path = write_temp_mcap(&can_topic_mcap(400, |_| false));
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");
    let stream = &ingested.dataset.episodes[0].streams[0];
    let bus = stream
        .observed_diagnostics
        .as_ref()
        .expect("the frames were read, so the bus has a report");
    assert_eq!((bus[0].messages, bus[0].error), (400, 0));
    let decodes = stream.observed_body_decodes.expect("bodies were tried");
    assert_eq!((decodes.attempted, decodes.failed), (400, 0));
    assert!(veridex_core::checks::autonomy::ReportedHealth {
        max_error_fraction: 0.1,
    }
    .run(&ingested.dataset)
    .is_empty());
}

/// A real `sensor_msgs/msg/BatteryState` CDR body with the given health code.
fn battery_body(health: u8) -> Vec<u8> {
    let mut b = vec![0x00, 0x01, 0x00, 0x00];
    let pad = |b: &mut Vec<u8>, n: usize| {
        while (b.len() - 4) % n != 0 {
            b.push(0);
        }
    };
    let string = |b: &mut Vec<u8>, s: &str| {
        while (b.len() - 4) % 4 != 0 {
            b.push(0);
        }
        b.extend_from_slice(&(s.len() as u32 + 1).to_le_bytes());
        b.extend_from_slice(s.as_bytes());
        b.push(0);
    };
    b.extend_from_slice(&1_700_000_000i32.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    string(&mut b, "base_link");
    pad(&mut b, 4);
    for v in [24.1f32, 31.0, -2.5, 8.0, 10.0, 10.0, 0.8] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.extend_from_slice(&[2, health, 2, 1]); // status, health, technology, present
    b.extend_from_slice(&0u32.to_le_bytes()); // cell_voltage
    b.extend_from_slice(&0u32.to_le_bytes()); // cell_temperature
    string(&mut b, "rear bay");
    string(&mut b, "SN-42");
    b
}

#[test]
fn a_battery_reporting_itself_dead_is_a_hardware_error() {
    // The pack states its own health in its data message. A robot recorded while its battery said
    // `DEAD` keeps publishing on cadence, so nothing else in the catalog can see it.
    let mut out = Vec::new();
    {
        let mut writer = mcap::Writer::new(Cursor::new(&mut out)).expect("writer");
        let schema = writer
            .add_schema("sensor_msgs/msg/BatteryState", "ros2msg", b"")
            .expect("schema");
        let channel = writer
            .add_channel(schema, "/battery", "cdr", &BTreeMap::new())
            .expect("channel");
        for i in 0..50u64 {
            // Healthy for the first ten messages, then the pack reports itself dead.
            let body = battery_body(if i < 10 { 1 } else { 3 });
            writer
                .write_to_known_channel(
                    &mcap::records::MessageHeader {
                        channel_id: channel,
                        sequence: i as u32,
                        log_time: i * 100_000_000,
                        publish_time: i * 100_000_000,
                    },
                    &body,
                )
                .expect("message");
        }
        writer.finish().expect("finish");
    }
    let path = write_temp_mcap(&out);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");
    let findings = veridex_core::checks::autonomy::ReportedHealth {
        max_error_fraction: 0.1,
    }
    .run(&ingested.dataset);
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0].code, "AUTONOMY.HARDWARE_ERROR");
    let m = &findings[0].message;
    assert!(
        m.contains("`battery (rear bay)` (hardware `SN-42`) reported `ERROR` on 40 of its 50"),
        "{m}"
    );
    assert!(m.contains("power_supply_health DEAD"), "{m}");
    // The readings reached the statistical family too.
    let stream = &ingested.dataset.episodes[0].streams[0];
    assert!(
        stream.observed_stats.is_some(),
        "battery readings are measured, not fingerprinted"
    );
}

/// A real `geometry_msgs/msg/PoseWithCovarianceStamped` CDR body at `(x, y)`, heading unchanged.
fn localizer_pose_body(x: f64, y: f64) -> Vec<u8> {
    let mut b = vec![0x00, 0x01, 0x00, 0x00];
    b.extend_from_slice(&1_700_000_000i32.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&4u32.to_le_bytes());
    b.extend_from_slice(b"map\0");
    while (b.len() - 4) % 8 != 0 {
        b.push(0);
    }
    for v in [x, y, 0.0, 0.0, 0.0, 0.0, 1.0] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    for _ in 0..36 {
        b.extend_from_slice(&0.0f64.to_le_bytes());
    }
    b
}

#[test]
fn a_localizer_that_diverged_to_nan_is_reported() {
    // `/amcl_pose` was fingerprinted, so a localizer that lost track and published NaN for the rest
    // of the run kept its cadence and passed every check.
    let mut out = Vec::new();
    {
        let mut writer = mcap::Writer::new(Cursor::new(&mut out)).expect("writer");
        let schema = writer
            .add_schema(
                "geometry_msgs/msg/PoseWithCovarianceStamped",
                "ros2msg",
                b"",
            )
            .expect("schema");
        let channel = writer
            .add_channel(schema, "/amcl_pose", "cdr", &BTreeMap::new())
            .expect("channel");
        for i in 0..40u64 {
            let body = match i < 30 {
                true => localizer_pose_body(i as f64 * 0.5, 1.0),
                false => localizer_pose_body(f64::NAN, f64::NAN),
            };
            writer
                .write_to_known_channel(
                    &mcap::records::MessageHeader {
                        channel_id: channel,
                        sequence: i as u32,
                        log_time: i * 100_000_000,
                        publish_time: i * 100_000_000,
                    },
                    &body,
                )
                .expect("message");
        }
        writer.finish().expect("finish");
    }
    let path = write_temp_mcap(&out);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");
    let findings = veridex_core::checks::statistical::NonFiniteObserved.run(&ingested.dataset);
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0].code, "STATISTICAL.NON_FINITE_OBSERVED");
    assert!(
        findings[0].message.contains("20 non-finite value(s)"),
        "ten diverged poses, two NaN coordinates each: {}",
        findings[0].message
    );
}

/// A real one-point `trajectory_msgs/msg/JointTrajectory` CDR body commanding `positions`.
fn trajectory_body(positions: [f64; 2]) -> Vec<u8> {
    let mut b = vec![0x00, 0x01, 0x00, 0x00];
    let align = |b: &mut Vec<u8>, n: usize| {
        while (b.len() - 4) % n != 0 {
            b.push(0);
        }
    };
    let string = |b: &mut Vec<u8>, s: &str| {
        while (b.len() - 4) % 4 != 0 {
            b.push(0);
        }
        b.extend_from_slice(&(s.len() as u32 + 1).to_le_bytes());
        b.extend_from_slice(s.as_bytes());
        b.push(0);
    };
    let u32 = |b: &mut Vec<u8>, v: u32| {
        while (b.len() - 4) % 4 != 0 {
            b.push(0);
        }
        b.extend_from_slice(&v.to_le_bytes());
    };
    b.extend_from_slice(&1_700_000_000i32.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    string(&mut b, "base_link");
    u32(&mut b, 2);
    string(&mut b, "shoulder");
    string(&mut b, "elbow");
    u32(&mut b, 1); // one point
    u32(&mut b, 2);
    align(&mut b, 8);
    for p in positions {
        b.extend_from_slice(&p.to_le_bytes());
    }
    for _ in 0..3 {
        u32(&mut b, 0); // velocities, accelerations, effort
    }
    u32(&mut b, 0); // time_from_start.sec
    u32(&mut b, 0); // time_from_start.nanosec
    b
}

#[test]
fn a_nan_setpoint_sent_to_an_arm_controller_is_reported() {
    // An arm commanded through a trajectory topic: the command channel was fingerprinted, so a
    // planner that started sending NaN to the elbow's controller passed every check.
    let mut out = Vec::new();
    {
        let mut writer = mcap::Writer::new(Cursor::new(&mut out)).expect("writer");
        let schema = writer
            .add_schema("trajectory_msgs/msg/JointTrajectory", "ros2msg", b"")
            .expect("schema");
        let channel = writer
            .add_channel(schema, "/arm_controller/command", "cdr", &BTreeMap::new())
            .expect("channel");
        for i in 0..40u64 {
            let elbow = if i < 30 { i as f64 * 0.01 } else { f64::NAN };
            writer
                .write_to_known_channel(
                    &mcap::records::MessageHeader {
                        channel_id: channel,
                        sequence: i as u32,
                        log_time: i * 50_000_000,
                        publish_time: i * 50_000_000,
                    },
                    &trajectory_body([0.3, elbow]),
                )
                .expect("message");
        }
        writer.finish().expect("finish");
    }
    let path = write_temp_mcap(&out);
    let ingested = McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest");
    let findings = veridex_core::checks::statistical::NonFiniteObserved.run(&ingested.dataset);
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert!(
        findings[0].message.contains("10 non-finite value(s)"),
        "{}",
        findings[0].message
    );
}

/// Build an MCAP from `(schema, topic, sequence, log_time, body)` messages, written in the order
/// given, one channel per topic.
fn build_mcap_records(msgs: &[(&str, &str, u32, u64, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut w = mcap::Writer::new(Cursor::new(&mut out)).expect("writer");
        let mut channels: BTreeMap<String, u16> = BTreeMap::new();
        for (schema, topic, sequence, log_time, body) in msgs {
            let channel_id = match channels.get(*topic) {
                Some(id) => *id,
                None => {
                    let sid = w.add_schema(schema, "ros2msg", b"").expect("schema");
                    let cid = w
                        .add_channel(sid, topic, "cdr", &BTreeMap::new())
                        .expect("channel");
                    channels.insert(topic.to_string(), cid);
                    cid
                }
            };
            w.write_to_known_channel(
                &mcap::records::MessageHeader {
                    channel_id,
                    sequence: *sequence,
                    log_time: *log_time,
                    publish_time: *log_time,
                },
                body,
            )
            .expect("write");
        }
        w.finish().expect("finish");
    }
    out
}

fn ingest_bytes(bytes: &[u8]) -> veridex_core::adapter::Ingested {
    let path = write_temp_mcap(bytes);
    McapAdapter
        .ingest(
            &Source::Local(path.to_path_buf()),
            &IngestOptions::default(),
        )
        .expect("ingest")
}

/// A header-first body stamped at `stamp_ns`.
fn stamped_body(frame: &str, stamp_ns: u64) -> Vec<u8> {
    let mut b = Cdr::new();
    b.u32((stamp_ns / 1_000_000_000) as u32);
    b.u32((stamp_ns % 1_000_000_000) as u32);
    b.string(frame);
    b.buf
}

#[test]
fn a_counter_shared_by_every_channel_is_not_read_as_each_channel_losing_the_others() {
    // Two sensors at 10 Hz, interleaved, numbered by one counter for the whole file — what the
    // nuScenes-to-MCAP converter writes. Each channel holds every other number, and grading them
    // per channel reported each sensor as having lost half of what it sent.
    let mut msgs = Vec::new();
    for k in 0..20u64 {
        let t = k * 100_000_000;
        msgs.push((
            "sensor_msgs/msg/PointCloud2",
            "/lidar",
            (2 * k + 1) as u32,
            t,
            b"p".to_vec(),
        ));
        msgs.push((
            "sensor_msgs/msg/Imu",
            "/imu",
            (2 * k + 2) as u32,
            t,
            b"p".to_vec(),
        ));
    }
    let ingested = ingest_bytes(&build_mcap_records(&msgs));
    for s in &ingested.dataset.episodes[0].streams {
        assert!(
            s.observed_sequence.is_none(),
            "`{}` graded per channel",
            s.name
        );
    }
    assert!(
        ingested
            .report
            .unmapped_fields
            .iter()
            .any(|u| u.source_path == "message.sequence"
                && u.note.contains("one counter shared by all channels")),
        "{:#?}",
        ingested.report.unmapped_fields
    );

    // Two publishers numbering their own channels reuse the same numbers, so they are graded per
    // channel — and a real hole in one is still the loss it was.
    let mut msgs = Vec::new();
    for k in 1..=20u32 {
        let t = k as u64 * 100_000_000;
        msgs.push(("sensor_msgs/msg/PointCloud2", "/lidar", k, t, b"p".to_vec()));
        if k % 5 != 0 {
            msgs.push(("sensor_msgs/msg/Imu", "/imu", k, t, b"p".to_vec()));
        }
    }
    let d = ingest_bytes(&build_mcap_records(&msgs)).dataset;
    let seq = |name: &str| {
        d.episodes[0]
            .streams
            .iter()
            .find(|s| s.name == name)
            .and_then(|s| s.observed_sequence)
            .expect("graded per channel")
    };
    assert_eq!(seq("/lidar").missing, 0);
    assert_eq!(
        seq("/imu").missing,
        3,
        "the three holes before 5, 10 and 15"
    );
}

#[test]
fn stamps_logged_at_one_instant_are_not_a_sensor_clock_stepping_back() {
    // An IMU at 100 Hz logged as a converter batches it: ten readings at a time, all at the log
    // time of the batch's end, inside the batch in no particular order. The sensor's clock never
    // stepped back, and reading neighbours inside a batch said it did on most messages.
    let order = [3u64, 0, 7, 1, 9, 4, 2, 8, 5, 6];
    let mut msgs = Vec::new();
    for batch in 0..5u64 {
        let logged = (batch + 1) * 100_000_000;
        for i in order {
            let stamp = 1_000_000_000 + batch * 100_000_000 + i * 10_000_000;
            msgs.push((
                "sensor_msgs/msg/Imu",
                "/imu",
                0,
                logged,
                stamped_body("imu", stamp),
            ));
        }
    }
    // A stamp in the third batch earlier than one the second batch already held: a real step back,
    // still caught.
    let mut stepped = msgs.clone();
    stepped[25].4 = stamped_body("imu", 1_000_000_000 + 50_000_000);
    let regressions = |msgs: &[(&str, &str, u32, u64, Vec<u8>)]| {
        ingest_bytes(&build_mcap_records(msgs)).dataset.episodes[0].streams[0]
            .observed_header_stamps
            .expect("stamps read")
            .regressions
    };
    assert_eq!(regressions(&msgs), 0);
    assert_eq!(regressions(&stepped), 1);
}

#[test]
fn an_overlay_drawn_on_a_camera_is_not_a_camera() {
    // The nuScenes-to-MCAP converter files each camera's overlays under the camera's own topic.
    // Typed by the word "image" they were twelve cameras with no frame, no capture time and no
    // pixels; typed by schema they are drawings for a viewer.
    let bytes = build_mcap_one_shot(&[
        (
            "sensor_msgs/msg/CompressedImage",
            "/CAM_FRONT/image_rect_compressed",
            b"p".to_vec(),
        ),
        (
            "visualization_msgs/msg/ImageMarker",
            "/CAM_FRONT/image_markers_lidar",
            b"p".to_vec(),
        ),
        (
            "foxglove_msgs/msg/ImageMarkerArray",
            "/CAM_FRONT/image_markers_annotations",
            b"p".to_vec(),
        ),
        (
            "foxglove.ImageAnnotations",
            "/camera/annotations",
            b"p".to_vec(),
        ),
    ]);
    let d = ingest_bytes(&bytes).dataset;
    let modality = |name: &str| {
        d.episodes[0]
            .streams
            .iter()
            .find(|s| s.name == name)
            .expect("stream")
            .modality
    };
    assert_eq!(
        modality("/CAM_FRONT/image_rect_compressed"),
        Modality::Video
    );
    assert_eq!(
        modality("/CAM_FRONT/image_markers_lidar"),
        Modality::Visualization
    );
    assert_eq!(
        modality("/CAM_FRONT/image_markers_annotations"),
        Modality::Visualization
    );
    assert_eq!(modality("/camera/annotations"), Modality::Visualization);
    assert!(!Modality::Visualization.is_sensor());
}

#[test]
fn a_vehicle_driving_through_the_map_frame_is_not_a_rig_whose_sensors_moved() {
    // `map -> base_link` republished as the vehicle drives, beside a static `base_link -> lidar`.
    let tf = |parent: &str, child: &str, x: f64| {
        let mut b = Cdr::new();
        b.u32(1);
        b.header(parent);
        b.string(child);
        for v in [x, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0] {
            b.f64(v);
        }
        b.buf
    };
    let odom = |x: f64| {
        let mut b = Cdr::new();
        b.header("map");
        b.string("base_link");
        for v in [x, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0] {
            b.f64(v);
        }
        b.buf
    };
    let drive = |moving: (&'static str, &'static str), with_odometry: bool| {
        let mut msgs = vec![(
            "tf2_msgs/msg/TFMessage",
            "/tf_static",
            0,
            0,
            tf("base_link", "lidar", 0.5),
        )];
        for k in 0..5u64 {
            let x = k as f64;
            msgs.push((
                "tf2_msgs/msg/TFMessage",
                "/tf",
                0,
                k * 100_000_000,
                tf(moving.0, moving.1, x),
            ));
            if with_odometry {
                msgs.push((
                    "nav_msgs/msg/Odometry",
                    "/odom",
                    0,
                    k * 100_000_000,
                    odom(x),
                ));
            }
        }
        ingest_bytes(&build_mcap_records(&msgs)).report
    };

    // The localization moving is the vehicle driving: no sensor is misplaced, and the motion is
    // read once already, from the odometry.
    let report = drive(("map", "base_link"), true);
    assert!(
        !report.unread_sources.iter().any(|u| u.source_path == "tf"),
        "{:#?}",
        report.unread_sources
    );
    assert!(
        report
            .unmapped_fields
            .iter()
            .any(|u| u.source_path == "tf" && u.note.contains("map -> base_link")),
        "{:#?}",
        report.unmapped_fields
    );

    // A sensor's own mount moving is still geometry this read did not keep.
    let report = drive(("base_link", "lidar_mount"), true);
    assert!(report.unread_sources.iter().any(|u| u.source_path == "tf"));

    // And with no trajectory read elsewhere, the moving localization is the only account of the
    // drive — unread, and said so.
    let report = drive(("map", "base_link"), false);
    assert!(report.unread_sources.iter().any(|u| u.source_path == "tf"));
}

#[test]
fn a_shared_counter_needs_interleaving_channels_and_ignores_unnumbered_ones() {
    let shared = |msgs: &[(&str, &str, u32, u64, Vec<u8>)]| {
        ingest_bytes(&build_mcap_records(msgs))
            .report
            .unmapped_fields
            .iter()
            .any(|u| u.source_path == "message.sequence")
    };
    // Two publishers whose own counters happen never to meet — one numbers from 1, the other from
    // 1000 — collide with nothing, and are still two per-channel counters, not one shared.
    let mut msgs = Vec::new();
    for k in 0..20u32 {
        let t = k as u64 * 100_000_000;
        msgs.push((
            "sensor_msgs/msg/PointCloud2",
            "/lidar",
            1 + k,
            t,
            b"p".to_vec(),
        ));
        msgs.push(("sensor_msgs/msg/Imu", "/imu", 1000 + k, t, b"p".to_vec()));
    }
    assert!(
        !shared(&msgs),
        "disjoint ranges are not evidence of sharing"
    );

    // A file-wide counter beside a channel that leaves `sequence` at 0 is still a file-wide
    // counter: an unused field repeating 0 is not two publishers reusing a number.
    let mut msgs = Vec::new();
    for k in 0..20u64 {
        let t = k * 100_000_000;
        msgs.push((
            "sensor_msgs/msg/PointCloud2",
            "/lidar",
            (2 * k + 1) as u32,
            t,
            b"p".to_vec(),
        ));
        msgs.push((
            "sensor_msgs/msg/Imu",
            "/imu",
            (2 * k + 2) as u32,
            t,
            b"p".to_vec(),
        ));
        msgs.push(("sensor_msgs/msg/NavSatFix", "/gps", 0, t, b"p".to_vec()));
    }
    assert!(
        shared(&msgs),
        "the unnumbered channel must not hide the shared counter"
    );
}

#[test]
fn a_rig_with_several_odometry_topics_keeps_one_trajectory_rather_than_interleaving_them() {
    // A shuttle bus recorded four `Odometry` topics: the INS's own, a localizer's fused estimate in
    // `map`, a GNSS position recast as odometry, and a wheel odometry stuck at the origin. Pooled and
    // sorted by time, the trajectory jumped between them on every other pose and "moved" at
    // 64,000 km/s. Two accounts of one drive, 300 m apart in origin, reproduce it.
    let odom = |frame: &str, child: &str, x: f64| {
        let mut b = Cdr::new();
        b.header(frame);
        b.string(child);
        for v in [x, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0] {
            b.f64(v);
        }
        b.buf
    };
    let tf = {
        let mut b = Cdr::new();
        b.u32(1);
        b.header("base_link");
        b.string("lidar");
        for v in [0.5, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0] {
            b.f64(v);
        }
        b.buf
    };
    // `/odometry/global` (20 poses, of `base_link`) beside `/odom` (`wheels`, `n_odom` poses).
    let record = |n_odom: u64, with_tf: bool| {
        let mut msgs = Vec::new();
        if with_tf {
            msgs.push(("tf2_msgs/msg/TFMessage", "/tf_static", 0, 0, tf.clone()));
        }
        for k in 0..30u64 {
            let x = k as f64 * 0.4; // 4 m/s at 10 Hz
            if k < 20 {
                msgs.push((
                    "nav_msgs/msg/Odometry",
                    "/odometry/global",
                    0,
                    k * 100_000_000,
                    odom("map", "base_link", 300.0 + x),
                ));
            }
            if k < n_odom {
                msgs.push((
                    "nav_msgs/msg/Odometry",
                    "/odom",
                    0,
                    k * 100_000_000 + 50_000_000,
                    odom("odom", "wheels", x),
                ));
            }
        }
        ingest_bytes(&build_mcap_records(&msgs))
    };

    let ingested = record(12, false);
    let ep = &ingested.dataset.episodes[0];
    let poses = ep.ego_poses.as_ref().expect("a trajectory");
    assert_eq!(poses.len(), 20, "one topic's poses, not both topics'");
    assert!(
        poses.iter().all(|p| p.pose.translation[0] >= 300.0),
        "every pose is the kept topic's: {poses:?}"
    );
    assert_eq!(ep.ego_frame.as_deref(), Some("base_link"));
    let findings =
        veridex_core::checks::autonomy::EgoPoseContinuity::default().run(&ingested.dataset);
    assert!(
        !findings
            .iter()
            .any(|f| f.code == "AUTONOMY.EGO_POSE_CONTINUITY"),
        "{findings:#?}"
    );
    // The account set aside is named, with why, rather than dropped without a word.
    let note = |i: &veridex_core::adapter::Ingested| {
        i.report
            .unmapped_fields
            .iter()
            .find(|u| u.source_path == "Odometry")
            .expect("the other odometry topic is disclosed")
            .note
            .clone()
    };
    let n = note(&ingested);
    assert!(n.contains("`/odom` (12 poses)"), "{n}");
    assert!(n.contains("`/odometry/global` was kept (20 poses)"), "{n}");

    // With nothing to place either body, the denser account is kept.
    let ingested = record(30, false);
    assert_eq!(
        ingested.dataset.episodes[0].ego_frame.as_deref(),
        Some("wheels")
    );
    // With a transform tree that names `base_link`, the account of that body is kept even though
    // the other is denser: it is the one the sensors can be related to.
    let ingested = record(30, true);
    assert_eq!(
        ingested.dataset.episodes[0].ego_frame.as_deref(),
        Some("base_link")
    );
    let n = note(&ingested);
    assert!(
        n.contains("of `base_link`, which the transform tree places"),
        "{n}"
    );
}

#[test]
fn a_topics_namespace_names_its_device_not_its_data() {
    // A shuttle bag's channels, as its drivers named them. A standard message type settles what a
    // topic carries; otherwise the topic's last segment does, and its namespace never: it says which
    // device, and a LiDAR driver's status messages are not point clouds.
    let channels: &[(&str, &str, Modality)] = &[
        (
            "sensor_msgs/msg/NavSatFix",
            "/imu/nav_sat_fix",
            Modality::Gnss,
        ),
        (
            "sensor_msgs/msg/Imu",
            "/lidar_safety/sick_lms_1xx/imu",
            Modality::Imu,
        ),
        ("nav_msgs/msg/Odometry", "/odometry/gps", Modality::EgoPose),
        ("nav_msgs/msg/Odometry", "/imu/odometry", Modality::EgoPose),
        ("can_msgs/msg/Frame", "/candata", Modality::CanSignal),
        (
            "sick_scan/msg/LFErecMsg",
            "/lidar_safety/sick_lms_1xx/lferec",
            Modality::ScalarState,
        ),
        (
            "sick_scan/msg/Encoder",
            "/lidar_safety/sick_lms_1xx/encoder",
            Modality::ScalarState,
        ),
        (
            "sensor_msgs/msg/Temperature",
            "/imu/temp",
            Modality::ScalarState,
        ),
        // Unknown types still typed by what their own name, or the topic's last segment, says.
        ("sbg_driver/msg/SbgImuData", "/sbg/imu_data", Modality::Imu),
        ("sbg_driver/msg/SbgGpsPos", "/sbg/gps_pos", Modality::Gnss),
        (
            "velodyne_msgs/msg/VelodyneScan",
            "/lidar/velodyne/front/raw",
            Modality::PointCloud,
        ),
        (
            "livox_ros_driver2/msg/CustomMsg",
            "/livox/lidar",
            Modality::PointCloud,
        ),
        ("geometry_msgs/msg/Twist", "/joy/cmd_vel", Modality::Action),
    ];
    let msgs: Vec<(&str, &str, Vec<u8>)> = channels
        .iter()
        .map(|(schema, topic, _)| (*schema, *topic, b"p".to_vec()))
        .collect();
    let d = ingest_bytes(&build_mcap_one_shot(&msgs)).dataset;
    for (_, topic, want) in channels {
        let got = d.episodes[0]
            .streams
            .iter()
            .find(|s| s.name == *topic)
            .unwrap_or_else(|| panic!("{topic} is a stream"))
            .modality;
        assert_eq!(got, *want, "{topic}");
    }
}

#[test]
fn the_vehicles_localization_is_not_counted_as_the_rigs_calibration() {
    // A shuttle bag's only transform was `map -> base_link`, republished as it drove. Its first pose,
    // where the vehicle happened to be when recording began, was kept as rig geometry, and a bag
    // with no sensor extrinsics at all scored in-band calibration provenance from it.
    let tf = |parent: &str, child: &str, x: f64| {
        let mut b = Cdr::new();
        b.u32(1);
        b.header(parent);
        b.string(child);
        for v in [x, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0] {
            b.f64(v);
        }
        b.buf
    };
    let odom = |x: f64| {
        let mut b = Cdr::new();
        b.header("map");
        b.string("base_link");
        for v in [x, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0] {
            b.f64(v);
        }
        b.buf
    };
    let record = |with_rig_edge: bool| {
        let mut msgs = Vec::new();
        if with_rig_edge {
            msgs.push((
                "tf2_msgs/msg/TFMessage",
                "/tf_static",
                0,
                0,
                tf("base_link", "lidar", 0.5),
            ));
        }
        for k in 0..5u64 {
            let x = k as f64;
            msgs.push((
                "tf2_msgs/msg/TFMessage",
                "/tf",
                0,
                k * 100_000_000,
                tf("map", "base_link", x),
            ));
            msgs.push((
                "nav_msgs/msg/Odometry",
                "/odom",
                0,
                k * 100_000_000,
                odom(x),
            ));
        }
        ingest_bytes(&build_mcap_records(&msgs))
    };
    let edges = |i: &veridex_core::adapter::Ingested| -> Vec<(String, String)> {
        i.dataset
            .calibration
            .iter()
            .flat_map(|c| &c.transforms)
            .map(|t| (t.parent_frame.clone(), t.child_frame.clone()))
            .collect()
    };

    let rig = record(true);
    assert_eq!(
        edges(&rig),
        vec![("base_link".to_string(), "lidar".to_string())]
    );

    let bare = record(false);
    assert!(edges(&bare).is_empty(), "{:?}", edges(&bare));
    let known: Vec<_> = bare
        .dataset
        .provenance
        .iter()
        .flat_map(|p| &p.elements)
        .filter(|e| e.key == "calibration")
        .collect();
    assert!(
        known.is_empty(),
        "no calibration provenance from a localization: {known:?}"
    );
}

#[test]
fn a_bare_std_msgs_number_is_measured_and_a_mode_flag_is_not_called_clamped() {
    // A shuttle bus publishes its speed, steering and battery as `std_msgs/Float32`. Fingerprinted,
    // a steering sensor that read 0 for the whole drive, and one 65.5 spike among readings under
    // 1.5, passed every check.
    let f32_body = |x: f32| {
        let mut b = vec![0x00, 0x01, 0x00, 0x00];
        b.extend_from_slice(&x.to_le_bytes());
        b
    };
    let f64_body = |x: f64| {
        let mut b = vec![0x00, 0x01, 0x00, 0x00];
        b.extend_from_slice(&x.to_le_bytes());
        b
    };
    let read = |schema: &str, payloads: &[Vec<u8>]| {
        ingest_bytes(&build_mcap_series(schema, "/x", payloads)).dataset
    };
    let saturated = |d: &veridex_core::cdm::Dataset| {
        veridex_core::checks::statistical::Saturation::default()
            .run(d)
            .iter()
            .any(|f| f.code == "STATISTICAL.SATURATED")
    };

    // A dead steering sensor: 0 throughout, with a rare -0.018.
    let steering: Vec<Vec<u8>> = (0..100)
        .map(|i| f32_body(if i % 50 == 7 { -0.018 } else { 0.0 }))
        .collect();
    let d = read("std_msgs/msg/Float32", &steering);
    let stream = &d.episodes[0].streams[0];
    assert_eq!(stream.dim_names.as_deref(), Some(&["data".to_string()][..]));
    let decodes = stream.observed_body_decodes.expect("bodies were tried");
    assert_eq!((decodes.attempted, decodes.failed), (100, 0));
    assert!(saturated(&d), "a dead analog channel is still reported");

    // A mode flag published as a number: 0 or 1, mostly 0. Every value is on a whole-number rail.
    let mode: Vec<Vec<u8>> = (0..100)
        .map(|i| f64_body(if i % 5 == 0 { 1.0 } else { 0.0 }))
        .collect();
    let d = read("std_msgs/msg/Float64", &mode);
    assert!(
        d.episodes[0].streams[0].observed_saturation.is_some(),
        "the flag was measured"
    );
    assert!(
        !saturated(&d),
        "a two-state flag sits at a rail by construction"
    );

    // A body that is not exactly the one value is counted as a failed decode, and a `Float32` from
    // another package is not read at all.
    let mut long = f32_body(1.0);
    long.extend_from_slice(&[0; 4]);
    let d = read("std_msgs/msg/Float32", &[long.clone(), long]);
    let decodes = d.episodes[0].streams[0]
        .observed_body_decodes
        .expect("bodies were tried");
    assert_eq!((decodes.attempted, decodes.failed), (2, 2));
    let d = read("my_pkg/msg/Float32", &[f32_body(1.0), f32_body(2.0)]);
    assert!(
        d.episodes[0].streams[0].observed_body_decodes.is_none(),
        "{:?}",
        d.episodes[0].streams[0].observed_body_decodes
    );

    // Two rails are a flag only when both are whole numbers: a channel sitting at 0 or 0.5 and
    // nowhere between is clamped at both ends, and reported.
    let half: Vec<Vec<u8>> = (0..100)
        .map(|i| f64_body(if i % 5 == 0 { 0.5 } else { 0.0 }))
        .collect();
    assert!(saturated(&read("std_msgs/msg/Float64", &half)));
    // `Float64` is read from `std_msgs` only, like `Float32`.
    let d = read("my_pkg/msg/Float64", &[f64_body(1.0), f64_body(2.0)]);
    assert!(d.episodes[0].streams[0].observed_body_decodes.is_none());

    // The exemption is for a channel that is one value. A flag inside a vector is a dimension of
    // that vector, graded as every dimension is: here `data[1]` is a 0/1 flag beside a noisy
    // `data[0]`, and it is reported.
    let pair: Vec<Vec<u8>> = (0..100)
        .map(|i| {
            let mut b = vec![0x00, 0x01, 0x00, 0x00];
            for v in [0u32, 0, 2] {
                b.extend_from_slice(&v.to_le_bytes());
            }
            b.extend_from_slice(&(0.1 * (i % 13) as f32).to_le_bytes());
            b.extend_from_slice(&(if i % 5 == 0 { 1.0f32 } else { 0.0 }).to_le_bytes());
            b
        })
        .collect();
    let d = read("std_msgs/msg/Float32MultiArray", &pair);
    assert_eq!(
        d.episodes[0].streams[0].observed_saturation.map(|s| s.dim),
        Some(1)
    );
    assert!(
        saturated(&d),
        "a flag inside a vector is graded as a dimension"
    );
}

/// A `std_msgs/msg/Float32MultiArray` CDR body with no layout dimensions.
fn float32_array_body(values: &[f32]) -> Vec<u8> {
    let mut b = vec![0x00, 0x01, 0x00, 0x00];
    b.extend_from_slice(&0u32.to_le_bytes()); // dim[]
    b.extend_from_slice(&0u32.to_le_bytes()); // data_offset
    b.extend_from_slice(&(values.len() as u32).to_le_bytes());
    for v in values {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b
}

#[test]
fn a_drive_command_published_as_a_bare_array_is_graded_per_element() {
    // A shuttle's `/drive_cmds` is `[speed, steering]` in a `std_msgs/Float32MultiArray`, and was
    // only fingerprinted: a speed command held at its limit for the whole drive reported nothing.
    let payloads: Vec<Vec<u8>> = (0..40)
        .map(|i| {
            let speed = if i < 30 { 5.5 } else { 1.0 + i as f32 * 0.05 };
            float32_array_body(&[speed, 0.01 * (i % 7) as f32])
        })
        .collect();
    let d = ingest_bytes(&build_mcap_series(
        "std_msgs/msg/Float32MultiArray",
        "/drive_cmds",
        &payloads,
    ))
    .dataset;
    let stream = &d.episodes[0].streams[0];
    assert_eq!(
        stream.dim_names.as_deref(),
        Some(&["data[0]".to_string(), "data[1]".to_string()][..])
    );
    let sat = stream
        .observed_saturation
        .expect("the command was measured");
    assert_eq!(
        (sat.dim, sat.at_max),
        (0, 30),
        "the speed is the pinned one"
    );
    let decodes = stream.observed_body_decodes.expect("bodies were tried");
    assert_eq!((decodes.attempted, decodes.failed), (40, 0));
    assert!(veridex_core::checks::statistical::Saturation::default()
        .run(&d)
        .iter()
        .any(|f| f.code == "STATISTICAL.SATURATED" && f.message.contains("data[0]")));

    // Element `i` of a 2-wide array and of a 3-wide one need not be the same quantity, so a topic
    // that changes width is not summarized, and the run says so.
    let mut mixed = payloads.clone();
    mixed.push(float32_array_body(&[1.0, 2.0, 3.0]));
    let ingested = ingest_bytes(&build_mcap_series(
        "std_msgs/msg/Float32MultiArray",
        "/drive_cmds",
        &mixed,
    ));
    assert!(ingested.dataset.episodes[0].streams[0]
        .observed_saturation
        .is_none());
    assert!(
        ingested
            .report
            .unread_sources
            .iter()
            .any(|u| u.source_path == "/drive_cmds" && u.note.contains("more than one width")),
        "{:?}",
        ingested.report.unread_sources
    );

    // A body whose declared count runs past its end, or that leaves bytes over, is not this message.
    let mut short = float32_array_body(&[1.0, 2.0]);
    short.truncate(short.len() - 2);
    let mut long = float32_array_body(&[1.0, 2.0]);
    long.extend_from_slice(&[0; 4]);
    let d = ingest_bytes(&build_mcap_series(
        "std_msgs/msg/Float32MultiArray",
        "/bad",
        &[short, long],
    ))
    .dataset;
    let decodes = d.episodes[0].streams[0]
        .observed_body_decodes
        .expect("bodies were tried");
    assert_eq!((decodes.attempted, decodes.failed), (2, 2));

    // `data_offset` is padding the layout says to skip: the elements start after it.
    let with_offset = |head: f32, x: f32| {
        let mut b = float32_array_body(&[head, x, 0.5]);
        b[8..12].copy_from_slice(&1u32.to_le_bytes());
        b
    };
    let offset: Vec<Vec<u8>> = (0..30).map(|i| with_offset(9.0e6, i as f32)).collect();
    let d = ingest_bytes(&build_mcap_series(
        "std_msgs/msg/Float32MultiArray",
        "/offset",
        &offset,
    ))
    .dataset;
    let stream = &d.episodes[0].streams[0];
    assert_eq!(
        stream.dim_names.as_ref().map(Vec::len),
        Some(2),
        "the padding is not an element"
    );
    let first = &stream.observed_dim_stats.as_ref().expect("measured")[0];
    assert_eq!((first.stats.min, first.stats.max), (0.0, 29.0), "{first:?}");
    // An offset past the end of the data is not this message.
    let mut past = float32_array_body(&[1.0]);
    past[8..12].copy_from_slice(&2u32.to_le_bytes());
    let d = ingest_bytes(&build_mcap_series(
        "std_msgs/msg/Float32MultiArray",
        "/past",
        &[past],
    ))
    .dataset;
    let decodes = d.episodes[0].streams[0]
        .observed_body_decodes
        .expect("tried");
    assert_eq!((decodes.attempted, decodes.failed), (1, 1));

    // An array wider than a vector is bulk data: decoded, and not graded element by element. At the
    // limit it is still graded.
    for (width, graded) in [(64, true), (65, false)] {
        let wide: Vec<Vec<u8>> = (0..30)
            .map(|i| float32_array_body(&vec![i as f32; width]))
            .collect();
        let d = ingest_bytes(&build_mcap_series(
            "std_msgs/msg/Float32MultiArray",
            "/wide",
            &wide,
        ))
        .dataset;
        let stream = &d.episodes[0].streams[0];
        let decodes = stream.observed_body_decodes.expect("tried");
        assert_eq!(
            (decodes.attempted, decodes.failed),
            (30, 0),
            "width {width}"
        );
        assert_eq!(stream.observed_dim_stats.is_some(), graded, "width {width}");
    }
}
