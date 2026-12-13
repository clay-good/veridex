//! Tests for the `world-model-ready` policy profile and its per-criterion readiness report (A4).

use std::collections::BTreeSet;
use std::path::PathBuf;

use veridex_core::cdm::{
    Calibration, ClockKind, Dataset, Episode, Frame, Modality, Pose, Stream, Transform, ValueRef,
};
use veridex_core::certificate::ReadinessReport;
use veridex_core::{content_hash, profile, RunConfig};

fn frames(ts: &[i64]) -> Vec<Frame> {
    ts.iter()
        .map(|&t| Frame {
            ts: t,
            value_ref: ValueRef {
                uri: "s".into(),
                byte_offset: None,
                byte_len: None,
                content_hash: None,
            },
        })
        .collect()
}

/// A rig sensor that declares which coordinate frame it is in — as a real one must, or its
/// calibration is unverifiable and `autonomy.sensor-frame-resolution` says so.
fn sensor(name: &str, modality: Modality, ts: &[i64]) -> Stream {
    sensor_in_frame(name, modality, ts, Some(format!("{name}_frame")))
}

/// One decoded GNSS coordinate dimension, spanning `[lo, hi]`.
fn gnss_dim(dim: u64, lo: f64, hi: f64) -> veridex_core::cdm::DimStats {
    veridex_core::cdm::DimStats {
        dim,
        stats: veridex_core::cdm::StreamStats {
            min: lo,
            max: hi,
            mean: (lo + hi) / 2.0,
            std: (hi - lo) / 4.0,
        },
    }
}

fn sensor_in_frame(name: &str, modality: Modality, ts: &[i64], frame_id: Option<String>) -> Stream {
    Stream {
        name: name.into(),
        modality,
        declared_rate_hz: None,
        clock_id: "rig".into(),
        clock_kind: ClockKind::Measured,
        dtype: None,
        shape: None,
        // A receiver read in full carries its decoded coordinates and its own fix status, and a
        // healthy one's coordinates are a possible place with every message fixed. Left absent, the
        // two `autonomy.gnss-*` checks abstain out loud and rightly refuse their `world-model-ready`
        // criteria — "every satellite fix is a possible place, and the receiver actually had one"
        // cannot be attested over a receiver nobody decoded. Same reasoning as the point counts
        // below: a fixture standing in for a healthy rig has to carry what a healthy rig carries.
        dim_names: (modality == Modality::Gnss).then(|| {
            vec![
                "latitude".to_string(),
                "longitude".to_string(),
                "altitude".to_string(),
            ]
        }),
        frames: frames(ts),
        stats: None,
        dim_stats: None,
        observed_stats: None,
        observed_saturation: None,
        observed_non_finite: None,
        observed_dim_stats: (modality == Modality::Gnss).then(|| {
            // A short stretch of road near Palo Alto: a real place, and moving.
            vec![
                gnss_dim(0, 37.4419, 37.4425),
                gnss_dim(1, -122.1430, -122.1425),
                gnss_dim(2, 9.5, 11.0),
            ]
        }),
        observed_fix_availability: (modality == Modality::Gnss).then_some(
            veridex_core::cdm::FixAvailability {
                message_count: ts.len() as u64,
                unfixed: 0,
            },
        ),
        // One window covering the stream, at the 1 m/s crawl `healthy_rig`'s ego trajectory drives
        // (0.1 m per 100 ms tick), so the receiver and the odometry tell the same story.
        observed_gnss_travel: (modality == Modality::Gnss && ts.len() > 1).then(|| {
            vec![veridex_core::cdm::TravelWindow {
                start_ts: ts[0],
                end_ts: ts[ts.len() - 1],
                displacement_m: (ts.len() - 1) as f64 * 0.1,
                fixes: ts.len() as u64,
            }]
        }),
        // The crawl drives straight, so the IMU turns as little as the odometry does.
        observed_imu_rotation: (modality == Modality::Imu && ts.len() > 1).then(|| {
            vec![veridex_core::cdm::RotationWindow {
                start_ts: ts[0],
                end_ts: ts[ts.len() - 1],
                rotation_rad: 0.0,
                samples: ts.len() as u64,
            }]
        }),
        latched: None,
        declared_range: None,
        point_fields: None,
        observed_diagnostics: None,
        // A point-cloud sensor read in full carries a per-message point count, and a healthy one's
        // counts are non-zero. Left absent, `autonomy.point-cloud-density` abstains out loud — and
        // rightly refuses the `world-model-ready` criterion, because "every point-cloud sensor
        // actually recorded points" cannot be attested over counts nobody read. A fixture standing
        // in for a healthy rig has to carry what a healthy rig carries.
        observed_point_counts: (modality == Modality::PointCloud).then_some(
            veridex_core::cdm::PointCounts {
                message_count: ts.len() as u64,
                min: 19_800,
                max: 24_000,
                empty: 0,
            },
        ),
        // Likewise for a camera: a stream read in full carries the size its frames declared, and a
        // healthy one's frames are not empty. Left absent, `autonomy.image-integrity` abstains out
        // loud and refuses its `world-model-ready` criterion — "every camera actually recorded
        // pixels" cannot be attested over dimensions nobody read.
        observed_image_dims: (modality == Modality::Video).then_some(
            veridex_core::cdm::ImageDims {
                message_count: ts.len() as u64,
                empty: 0,
                min_width: 1920,
                max_width: 1920,
                min_height: 1080,
                max_height: 1080,
            },
        ),
        // Likewise: a rig read in full decoded the bodies it read, and `autonomy.message-decode`
        // rightly refuses the `world-model-ready` criterion over a stream whose bodies nobody
        // counted. A fixture standing in for a healthy rig has to carry what a healthy rig carries.
        observed_body_decodes: Some(veridex_core::cdm::BodyDecodes {
            attempted: ts.len() as u64,
            failed: 0,
        }),
        // Likewise: a sensor read in full says when it sampled, and a healthy one's stamps sit a
        // constant pipeline latency behind the recorder's clock. Left absent,
        // `autonomy.sensor-clock` abstains out loud and refuses its readiness criterion.
        observed_header_stamps: modality
            .is_sensor()
            .then_some(veridex_core::cdm::HeaderStamps {
                message_count: ts.len() as u64,
                unset: 0,
                min_offset_ns: 5_000_000,
                max_offset_ns: 6_000_000,
                regressions: 0,
            }),
        // A publisher that numbered every message it sent, with no holes: the sensor lost nothing,
        // which is what a fixture standing in for a healthy rig has to say.
        observed_sequence: modality
            .is_sensor()
            .then_some(veridex_core::cdm::SequenceNumbers {
                message_count: ts.len() as u64,
                missing: 0,
                non_increasing: 0,
            }),
        observed_byte_order: None,
        media: None,
        frame_id,
    }
}

fn xf(parent: &str, child: &str) -> Transform {
    Transform {
        parent_frame: parent.into(),
        child_frame: child.into(),
        pose: Pose {
            translation: [0.0, 0.0, 0.0],
            rotation: [0.0, 0.0, 0.0, 1.0],
        },
        valid_from: None,
        valid_to: None,
    }
}

/// A well-formed rig: three AV-native sensors + a camera, all spanning the same 20 steady 100 ms
/// ticks, with a connected TF tree and camera intrinsics.
fn healthy_rig() -> Dataset {
    let ticks: Vec<i64> = (0..20).map(|i| i * 100_000_000).collect();
    let cam = veridex_core::cdm::CameraIntrinsics {
        stream: "cam".into(),
        fx: 600.0,
        fy: 600.0,
        cx: 320.0,
        cy: 240.0,
        distortion: vec![],
        distortion_model: None,
        width: None,
        height: None,
        valid_from: None,
        valid_to: None,
    };
    Dataset {
        id: "rig".into(),
        metadata: vec![],
        provenance: vec![],
        episodes: vec![Episode {
            index: 0,
            start_ts: Some(0),
            end_ts: Some(1_900_000_000),
            streams: vec![
                sensor("lidar", Modality::PointCloud, &ticks),
                sensor("gnss", Modality::Gnss, &ticks),
                sensor("imu", Modality::Imu, &ticks),
                sensor("cam", Modality::Video, &ticks),
            ],
            task: None,
            labels: vec![],
            // A world-model candidate carries an ego trajectory; a steady 1 m/s crawl is continuous.
            ego_poses: Some(
                ticks
                    .iter()
                    .enumerate()
                    .map(|(i, &t)| veridex_core::cdm::EgoPose {
                        ts: t,
                        pose: Pose {
                            translation: [i as f64 * 0.1, 0.0, 0.0],
                            rotation: [0.0, 0.0, 0.0, 1.0],
                        },
                    })
                    .collect(),
            ),
            // The body the trajectory is of, and a frame the tree below actually contains — the
            // static link between the trajectory and every sensor's extrinsics.
            ego_frame: Some("base_link".into()),
            declared_frame_count: None,
        }],
        calibration: Some(Calibration {
            // Every sensor's declared frame is in the tree and reaches the camera's — which is what
            // `autonomy.sensor-frame-resolution` attests, and what a rig has to actually satisfy
            // rather than satisfy by declaring nothing.
            transforms: vec![
                xf("base_link", "lidar_frame"),
                xf("base_link", "cam_frame"),
                xf("base_link", "gnss_frame"),
                xf("base_link", "imu_frame"),
            ],
            intrinsics: vec![cam],
        }),
    }
}

fn verdict_for(d: &Dataset, p: &profile::Profile) -> veridex_core::Verdict {
    let mut d = d.clone();
    d.canonicalize_order();
    let hash = content_hash(&d);
    let rc = RunConfig {
        tolerances: p.tolerances,
        ..RunConfig::default()
    };
    let engine =
        veridex_core::checks::default_engine_with(&p.tolerances).expect("unique check ids");
    engine.run(&d, hash, &rc)
}

#[test]
fn a_healthy_rig_is_world_model_ready() {
    let p = profile::world_model_ready();
    let d = healthy_rig();
    let v = verdict_for(&d, &p);
    let r = ReadinessReport::evaluate(&p, &v, &d);
    assert!(r.applicable, "a rig is applicable");
    assert!(r.ready, "a healthy rig should be ready: {:?}", r.criteria);
    assert_eq!(r.criteria.len(), 16);
    assert!(r.criteria.iter().all(|c| c.passed));
}

#[test]
fn a_desynced_rig_is_not_ready() {
    let p = profile::world_model_ready();
    let mut d = healthy_rig();
    // Cut the IMU span in half so the rig-wide sync spread blows past the 20 ms profile tolerance.
    let short: Vec<i64> = (0..10).map(|i| i * 100_000_000).collect();
    d.episodes[0].streams[2] = sensor("imu", Modality::Imu, &short);
    let v = verdict_for(&d, &p);
    let r = ReadinessReport::evaluate(&p, &v, &d);
    assert!(r.applicable);
    assert!(!r.ready, "a desynced rig is not ready");
    let sync = r
        .criteria
        .iter()
        .find(|c| c.check_id == "autonomy.rig-sync")
        .unwrap();
    assert!(!sync.passed);
    assert!(sync.findings >= 1);
}

#[test]
fn a_manipulation_dataset_is_not_applicable() {
    let p = profile::world_model_ready();
    // No AV-native rig sensors → not a rig.
    let ticks: Vec<i64> = (0..20).map(|i| i * 100_000_000).collect();
    let d = Dataset {
        id: "manip".into(),
        metadata: vec![],
        provenance: vec![],
        episodes: vec![Episode {
            index: 0,
            start_ts: Some(0),
            end_ts: Some(1_900_000_000),
            streams: vec![
                sensor("cam", Modality::Video, &ticks),
                sensor("state", Modality::ScalarState, &ticks),
            ],
            task: None,
            labels: vec![],
            ego_poses: None,
            ego_frame: None,
            declared_frame_count: None,
        }],
        calibration: None,
    };
    let v = verdict_for(&d, &p);
    let r = ReadinessReport::evaluate(&p, &v, &d);
    assert!(!r.applicable, "a manipulation dataset is not a rig");
    assert!(!r.ready, "not applicable is never ready (no vacuous pass)");
}

/// Certify a dataset against a profile, exactly as the CLI and Python bindings do.
fn certify_with(d: &Dataset, p: &profile::Profile) -> veridex_core::SignedCertificate {
    let mut d = d.clone();
    d.canonicalize_order();
    let v = verdict_for(&d, p);
    let trust = veridex_core::score(&v, &veridex_core::ProvenanceCoverage::of(&d));
    let keypair = veridex_core::SigningKeypair::from_secret_hex(&"01".repeat(32)).expect("key");
    let mut cert = veridex_core::Certificate::build(
        d.id.clone(),
        &v,
        trust,
        veridex_core::ProvenanceCoverage::of(&d),
        veridex_core::Issuance {
            key_id: keypair.public_hex(),
            timestamp: "1700000000".into(),
        },
    );
    cert.readiness = Some(ReadinessReport::evaluate(p, &v, &d));
    veridex_core::sign(cert, &keypair)
}

#[test]
fn a_readiness_certificate_verifies_offline_and_reports_every_criterion() {
    let p = profile::world_model_ready();
    let d = healthy_rig();
    let signed = certify_with(&d, &p);

    // Offline verification: no network, no original dataset needed for the signature itself.
    let v = veridex_core::verify(&signed, None, Some(&signed.public_key)).expect("verifies");

    let text = veridex_core::render_verified(&signed, &v, true, true);
    assert!(text.contains("certificate verified"), "{text}");
    assert!(text.contains("world-model-ready profile: READY"), "{text}");
    for (id, threshold) in p.criteria {
        assert!(text.contains(id), "criterion {id} must be reported: {text}");
        assert!(text.contains(threshold), "{text}");
    }

    // The machine-readable form carries the same signed readiness block.
    let doc: serde_json::Value =
        serde_json::from_str(&veridex_core::verified_json(&signed, &v, true, true)).expect("json");
    assert_eq!(doc["verified"], true);
    assert_eq!(doc["readiness"]["ready"], true);
    assert_eq!(doc["readiness"]["profile"], "world-model-ready");
    assert_eq!(doc["readiness"]["criteria"].as_array().unwrap().len(), 16);
    assert_eq!(doc["cdm_content_hash"], signed.certificate.cdm_content_hash);
}

#[test]
fn a_not_ready_certificate_says_so_and_cannot_be_upgraded_by_editing_it() {
    let p = profile::world_model_ready();
    let mut d = healthy_rig();
    let short: Vec<i64> = (0..10).map(|i| i * 100_000_000).collect();
    d.episodes[0].streams[2] = sensor("imu", Modality::Imu, &short);
    let signed = certify_with(&d, &p);

    let v = veridex_core::verify(&signed, None, None).expect("verifies");
    let text = veridex_core::render_verified(&signed, &v, true, true);
    assert!(
        text.contains("world-model-ready profile: NOT READY"),
        "{text}"
    );

    // Flipping the readiness verdict is exactly the attack the signature must stop: the readiness
    // block is signed like every other field, so a forged "READY" no longer verifies at all.
    let mut forged = signed.clone();
    let r = forged.certificate.readiness.as_mut().expect("readiness");
    r.ready = true;
    for c in &mut r.criteria {
        c.passed = true;
        c.findings = 0;
    }
    assert!(
        veridex_core::verify(&forged, None, None).is_err(),
        "an edited readiness block must fail verification"
    );
}

#[test]
fn a_non_rig_readiness_certificate_verifies_and_reports_n_a_not_a_pass() {
    let p = profile::world_model_ready();
    let ticks: Vec<i64> = (0..20).map(|i| i * 100_000_000).collect();
    let d = Dataset {
        id: "manip".into(),
        metadata: vec![],
        provenance: vec![],
        episodes: vec![Episode {
            index: 0,
            start_ts: Some(0),
            end_ts: Some(1_900_000_000),
            streams: vec![
                sensor("cam", Modality::Video, &ticks),
                sensor("state", Modality::ScalarState, &ticks),
            ],
            task: None,
            labels: vec![],
            ego_poses: None,
            ego_frame: None,
            declared_frame_count: None,
        }],
        calibration: None,
    };
    let signed = certify_with(&d, &p);
    let v = veridex_core::verify(&signed, None, None).expect("verifies");
    let text = veridex_core::render_verified(&signed, &v, true, true);
    assert!(text.contains("N/A (profile does not apply)"), "{text}");
    assert!(
        !text.contains("READY"),
        "N/A must never read as ready: {text}"
    );
}

#[test]
fn a_criterion_whose_check_was_disabled_never_counts_as_passed() {
    // The attack this closes: a dataset that genuinely fails a criterion can otherwise be certified
    // ready by switching that check off, because a disabled check produces no findings.
    let p = profile::world_model_ready();
    let mut d = healthy_rig();
    let short: Vec<i64> = (0..10).map(|i| i * 100_000_000).collect();
    d.episodes[0].streams[2] = sensor("imu", Modality::Imu, &short);
    d.canonicalize_order();
    let hash = content_hash(&d);

    let rc = RunConfig {
        tolerances: p.tolerances,
        disabled_checks: ["autonomy.rig-sync".to_string()].into_iter().collect(),
        ..RunConfig::default()
    };
    let engine =
        veridex_core::checks::default_engine_with(&p.tolerances).expect("unique check ids");
    let verdict = engine.run(&d, hash, &rc);
    assert!(
        !verdict
            .findings
            .iter()
            .any(|f| f.check_id == "autonomy.rig-sync"),
        "the disabled check must produce no findings"
    );

    let r = ReadinessReport::evaluate(&p, &verdict, &d);
    let sync = r
        .criteria
        .iter()
        .find(|c| c.check_id == "autonomy.rig-sync")
        .expect("criterion present");
    assert!(!sync.ran, "a disabled check did not run");
    assert!(
        !sync.passed,
        "silence from a check that never ran is not a pass"
    );
    assert!(
        !r.ready,
        "a dataset cannot become ready by disabling the check"
    );
}

#[test]
fn a_bus_only_measurement_is_not_a_world_model_candidate() {
    // A CAN or MF4 log is a "rig" by sensor count alone, but two of the four criteria abstain
    // without a perception sensor or an ego trajectory — so they would pass with nothing examined.
    let p = profile::world_model_ready();
    let ticks: Vec<i64> = (0..20).map(|i| i * 100_000_000).collect();
    let d = Dataset {
        id: "bus".into(),
        metadata: vec![],
        provenance: vec![],
        episodes: vec![Episode {
            index: 0,
            start_ts: Some(0),
            end_ts: Some(1_900_000_000),
            streams: vec![
                sensor("speed", Modality::CanSignal, &ticks),
                sensor("rpm", Modality::CanSignal, &ticks),
                sensor("gear", Modality::CanSignal, &ticks),
                sensor("brake", Modality::CanSignal, &ticks),
            ],
            task: None,
            labels: vec![],
            ego_poses: None,
            ego_frame: None,
            declared_frame_count: None,
        }],
        calibration: None,
    };
    let v = verdict_for(&d, &p);
    let r = ReadinessReport::evaluate(&p, &v, &d);
    assert!(
        !r.applicable,
        "a bus-only measurement carries none of what the criteria are about"
    );
    assert!(!r.ready, "not applicable is never ready");
}

#[test]
fn a_rig_without_a_decoded_ego_trajectory_is_not_a_readiness_candidate() {
    // The profile applies to a rig that carries what a world model is built from: a perception sensor
    // *and* an ego trajectory. This is the drift that silently turned the flagship demo's readiness
    // report into N/A when its Odometry payload stopped decoding — so it is worth pinning in both
    // directions.
    let mut d = healthy_rig();
    let profile = veridex_core::profile::world_model_ready();
    assert!(
        (profile.applies_to)(&d),
        "a rig with a perception sensor and an ego trajectory is a candidate"
    );
    d.episodes[0].ego_poses = None;
    assert!(
        !(profile.applies_to)(&d),
        "without a decoded ego trajectory the profile must abstain, not vacuously pass"
    );
}

#[test]
fn a_rig_whose_sensors_cannot_reach_the_camera_is_not_ready() {
    // Regression guard. `autonomy.calibration-completeness` defers its disconnected-tree report to
    // `autonomy.sensor-frame-resolution` whenever the sensors name their frames. If the profile does
    // not also watch that check, the defect moves out of every criterion the profile judges and a
    // rig that cannot be spatially fused certifies as ready — while the same verdict says FAIL.
    let p = profile::world_model_ready();

    // The LiDAR is in the tree, under a mount frame nothing joins to the camera's subtree.
    let mut d = healthy_rig();
    d.calibration = Some(Calibration {
        transforms: vec![
            xf("lidar_mount", "lidar_top"),
            xf("base_link", "camera_front"),
        ],
        intrinsics: d.calibration.as_ref().unwrap().intrinsics.clone(),
    });
    for s in &mut d.episodes[0].streams {
        s.frame_id = match s.name.as_str() {
            "lidar" => Some("lidar_top".into()),
            "cam" => Some("camera_front".into()),
            _ => None,
        };
    }

    let v = verdict_for(&d, &p);
    assert_eq!(
        v.status,
        veridex_core::Status::Fail,
        "the stranded LiDAR is an error finding"
    );
    let r = ReadinessReport::evaluate(&p, &v, &d);
    assert!(r.applicable);
    assert!(
        !r.ready,
        "a rig whose LiDAR cannot be projected into the camera is not world-model ready: {:?}",
        r.criteria
    );
    let frame = r
        .criteria
        .iter()
        .find(|c| c.check_id == "autonomy.sensor-frame-resolution")
        .expect("the profile must judge sensor-frame resolution");
    assert!(!frame.passed);
}

#[test]
fn a_sensor_naming_a_frame_the_tree_does_not_know_is_not_ready() {
    // The other half: a fully connected tree, recorded for a frame name the LiDAR does not publish.
    // Nothing about the tree's shape is wrong, so only the per-sensor check can see it.
    let p = profile::world_model_ready();
    let mut d = healthy_rig();
    d.calibration = Some(Calibration {
        transforms: vec![
            xf("base_link", "lidar_top"),
            xf("base_link", "camera_front"),
        ],
        intrinsics: d.calibration.as_ref().unwrap().intrinsics.clone(),
    });
    for s in &mut d.episodes[0].streams {
        s.frame_id = match s.name.as_str() {
            "lidar" => Some("lidar_top_v2".into()), // the driver publishes a different name
            "cam" => Some("camera_front".into()),
            _ => None,
        };
    }

    let v = verdict_for(&d, &p);
    let r = ReadinessReport::evaluate(&p, &v, &d);
    assert!(!r.ready, "criteria: {:?}", r.criteria);
}

#[test]
fn a_certificate_never_says_ready_over_a_failing_verdict() {
    // The invariant behind both cases above, stated directly: `ready` is the field a consumer gates
    // on, and a signed document asserting `ready: true` beside `status: fail` is self-contradictory.
    let p = profile::world_model_ready();
    let mut d = healthy_rig();
    d.calibration = Some(Calibration {
        transforms: vec![
            xf("lidar_mount", "lidar_top"),
            xf("base_link", "camera_front"),
        ],
        intrinsics: d.calibration.as_ref().unwrap().intrinsics.clone(),
    });
    for s in &mut d.episodes[0].streams {
        s.frame_id = match s.name.as_str() {
            "lidar" => Some("lidar_top".into()),
            "cam" => Some("camera_front".into()),
            _ => None,
        };
    }
    let v = verdict_for(&d, &p);
    let r = ReadinessReport::evaluate(&p, &v, &d);
    assert!(
        !(v.status == veridex_core::Status::Fail && r.ready),
        "a failing verdict must never carry ready=true"
    );
}

#[test]
fn a_rig_where_no_sensor_declares_a_frame_is_not_ready() {
    // The unconfigured-driver case: a well-formed, fully connected transform tree beside sensors
    // that never say which frame they are in — what a ROS driver publishing an empty
    // `header.frame_id` produces. `autonomy.sensor-frame-resolution` used to skip those streams
    // silently, so it found nothing, so the criterion it backs read as satisfied — and a signed
    // certificate went out attesting "every sensor's own frame resolves through the tree to a
    // camera" over a rig where not one sensor said where it was. Not one transform in the tree
    // could be applied to any data.
    let p = profile::world_model_ready();
    let mut d = healthy_rig();
    for s in &mut d.episodes[0].streams {
        s.frame_id = None;
    }

    let v = verdict_for(&d, &p);
    let r = ReadinessReport::evaluate(&p, &v, &d);
    assert!(!r.ready, "criteria: {:?}", r.criteria);
    let frame = r
        .criteria
        .iter()
        .find(|c| c.check_id == "autonomy.sensor-frame-resolution")
        .expect("the profile must judge sensor-frame resolution");
    assert!(
        !frame.passed && frame.findings > 0,
        "the criterion must fail on evidence, not pass on silence: {frame:?}"
    );
}

#[test]
fn a_failing_verdict_is_never_ready_even_when_every_criterion_passes() {
    // The criteria name a subset of the catalog, so a rig can satisfy every autonomy criterion and
    // still fail the run on something the profile does not name. `ready: true` printed beside
    // `status: fail` is a certificate contradicting itself on the same page; whichever half a
    // reader believes, one of them misled them.
    let p = profile::world_model_ready();
    let mut d = healthy_rig();
    // An inverted stored range — a statistical error, judged by no autonomy criterion.
    d.episodes[0].streams[0].stats = Some(veridex_core::cdm::StreamStats {
        min: 10.0,
        max: -10.0,
        mean: 0.0,
        std: 1.0,
    });

    let v = verdict_for(&d, &p);
    assert_eq!(
        v.status,
        veridex_core::Status::Fail,
        "findings: {:?}",
        v.findings
    );
    let r = ReadinessReport::evaluate(&p, &v, &d);
    assert!(
        r.criteria.iter().all(|c| c.passed),
        "every autonomy criterion still passes: {:?}",
        r.criteria
    );
    assert!(
        !r.ready,
        "a failing verdict must never be reported as world-model-ready"
    );
}

/// A profile is built as `Tolerances { clock_skew_ns: 20ms, ..default() }`, so every field it does
/// not name holds a default rather than an absence of opinion. Assigning the whole struct therefore
/// reverted thresholds the operator had deliberately tightened, making `--profile` *loosen* the run.
#[test]
fn a_profile_does_not_revert_thresholds_it_never_names() {
    let p = veridex_core::profile::world_model_ready();
    let configured = veridex_core::Tolerances {
        ego_max_speed_mps: 1.0,
        outlier_z: 2.0,
        gap_factor: 1.5,
        // Something the profile *does* name, set looser than the profile demands.
        clock_skew_ns: 900_000_000,
        ..Default::default()
    };

    let applied = p.apply_tolerances(configured);

    // The threshold the profile names wins: readiness is only meaningful at 20 ms.
    assert_eq!(applied.clock_skew_ns, 20_000_000);
    // The ones it does not name are none of its business, and must survive.
    assert_eq!(applied.ego_max_speed_mps, 1.0);
    assert_eq!(applied.outlier_z, 2.0);
    assert_eq!(applied.gap_factor, 1.5);
}

/// The other direction, which the test above never covered: a threshold the operator set *tighter*
/// than the profile's.
///
/// `docs/profiles.md` sells `world-model-ready` as tightening cross-sensor sync — "stricter than the
/// 50 ms default" — but keeping the profile's value unconditionally moved thresholds both ways, so
/// an operator asking for 5 ms had it loosened to the profile's 20 ms. A 10 ms drift that failed
/// their run passed once they added the flag that advertises strictness. A profile may only tighten.
#[test]
fn a_profile_never_loosens_a_threshold_the_operator_set_tighter() {
    let p = veridex_core::profile::world_model_ready();
    let configured = veridex_core::Tolerances {
        // Ten times stricter than the 20 ms the profile requires.
        clock_skew_ns: 5_000_000,
        ..Default::default()
    };

    let applied = p.apply_tolerances(configured);

    assert_eq!(
        applied.clock_skew_ns, 5_000_000,
        "the operator's stricter threshold must stand — the profile's guarantee still holds at it"
    );
}

/// With no config of its own, a profile still applies its thresholds over the defaults.
#[test]
fn a_profile_still_tightens_over_the_defaults() {
    let p = veridex_core::profile::world_model_ready();
    let applied = p.apply_tolerances(veridex_core::Tolerances::default());
    assert_eq!(applied.clock_skew_ns, 20_000_000);
    assert_eq!(
        applied.ego_max_speed_mps,
        veridex_core::Tolerances::default().ego_max_speed_mps
    );
}

/// Loosening a threshold the profile does not name must not buy a READY verdict.
///
/// `world-model-ready` names exactly one tolerance, `clock_skew_ns`. Every other threshold its
/// criteria depend on passes through from `veridex.toml` however loose, and each criterion's
/// `threshold` is static prose unrelated to the tolerance actually used. So one config line took a
/// rig that drops a seventh of its LiDAR frames from `ready: false` to a signed `ready: true` whose
/// criterion still read "no rig sensor dropping more than 5% of its frames" — a signature over a
/// sentence that was false about the run it described.
///
/// The guard is `scope_narrowed`, which is meaningful precisely because it is directional: it means
/// a threshold was *loosened*, a check deselected, or a severity overridden — never that the profile
/// tightened something. So it blocks this without blocking the profile runs readiness exists for,
/// which `a_healthy_rig_is_world_model_ready` holds down.
#[test]
fn a_loosened_threshold_cannot_buy_a_ready_verdict() {
    let p = profile::world_model_ready();
    let mut d = healthy_rig();

    // Drop ~14% of the LiDAR's frames: enough to fail `autonomy.sequence-complete` at its default.
    for ep in &mut d.episodes {
        for s in &mut ep.streams {
            if s.modality == Modality::PointCloud {
                let keep = s.frames.len() * 6 / 7;
                s.frames.truncate(keep.max(1));
            }
        }
    }
    d.canonicalize_order();
    let hash = content_hash(&d);

    // The honest run: the criterion fires, so the rig is not ready.
    let strict = RunConfig {
        tolerances: p.apply_tolerances(veridex_core::Tolerances::default()),
        ..RunConfig::default()
    };
    let engine_strict = veridex_core::checks::default_engine_with(&strict.tolerances).unwrap();
    let v_strict = engine_strict.run(&d, hash, &strict);
    assert!(
        !ReadinessReport::evaluate(&p, &v_strict, &d).ready,
        "a rig dropping a seventh of its LiDAR frames is not world-model ready"
    );

    // Now the attack: loosen the threshold the profile never names, and apply the profile on top.
    let loose_base = veridex_core::Tolerances {
        sequence_drop_fraction: 0.9,
        ..veridex_core::Tolerances::default()
    };
    let loose = RunConfig {
        tolerances: p.apply_tolerances(loose_base),
        ..RunConfig::default()
    };
    let engine_loose = veridex_core::checks::default_engine_with(&loose.tolerances).unwrap();
    let v_loose = engine_loose.run(&d, hash, &loose);

    let report = ReadinessReport::evaluate(&p, &v_loose, &d);
    assert!(
        !report.ready,
        "a run that loosened its way past the criterion is not ready: {:?}",
        report.criteria
    );
    assert!(
        !report.applicable,
        "readiness cannot be judged at all over a narrowed run: {report:?}"
    );
}

#[test]
fn a_lidar_whose_density_was_never_measured_is_not_a_lidar_known_to_have_recorded() {
    // The criterion reads "every point-cloud sensor actually recorded points". Over counts nobody
    // read, that is not a claim anyone can make — and the shape this guards against is the one that
    // certifies anyway: the check finds no counts, produces nothing, the criterion counts zero
    // findings and reports green, and a rig whose LiDAR was never measured is signed as ready to
    // build a world model from. `AUTONOMY.POINT_CLOUD_UNMEASURED` is what stops that, so it has to
    // reach the criterion, not merely the report.
    let p = profile::world_model_ready();
    let mut d = healthy_rig();
    for ep in &mut d.episodes {
        for s in &mut ep.streams {
            if s.modality == Modality::PointCloud {
                s.observed_point_counts = None;
            }
        }
    }
    let v = verdict_for(&d, &p);
    let r = ReadinessReport::evaluate(&p, &v, &d);
    let density = r
        .criteria
        .iter()
        .find(|c| c.check_id == "autonomy.point-cloud-density")
        .expect("the density criterion");
    assert!(
        !density.passed,
        "a criterion cannot be satisfied by a measurement that was never taken: {density:?}"
    );
    assert!(!r.ready, "and the rig is therefore not ready");

    // Every other criterion is untouched, so this is the density question failing and not a rig
    // that fell over for some unrelated reason.
    assert!(
        r.criteria
            .iter()
            .filter(|c| c.check_id != "autonomy.point-cloud-density")
            .all(|c| c.passed),
        "{:?}",
        r.criteria
    );
}

/// Every autonomy check in the catalog must be a criterion of `world-model-ready`.
///
/// The profile's own doc says so: "Every autonomy check that can fail a rig belongs here. A check
/// missing from this list is a check the profile does not judge, so a defect that moves from a
/// listed check to an unlisted one becomes invisible to `ready` while still failing the verdict."
///
/// The existing tests assert `criteria.len() == 7`, which catches *removing* a criterion and not
/// adding a seventh autonomy check without one — the count still reads 6 and the profile silently
/// stops judging the new check. Asserting against the live catalog closes that direction.
#[test]
fn every_autonomy_check_is_a_world_model_ready_criterion() {
    let p = profile::world_model_ready();
    let engine = veridex_core::checks::default_engine().expect("unique check ids");

    let judged: std::collections::BTreeSet<&str> = p.criteria.iter().map(|(id, _)| *id).collect();
    let autonomy: Vec<&str> = engine
        .catalog()
        .iter()
        .filter(|c| c.category == veridex_core::Category::Autonomy)
        .map(|c| c.id)
        .collect();

    assert!(!autonomy.is_empty(), "the catalog has autonomy checks");
    for id in &autonomy {
        assert!(
            judged.contains(id),
            "`{id}` can fail a rig but is not a `world-model-ready` criterion, so a rig failing it \
             would still certify as ready"
        );
    }
    // ...and the reverse, so a criterion cannot name a check that no longer exists.
    let catalog: std::collections::BTreeSet<&str> = engine.catalog().iter().map(|c| c.id).collect();
    for (id, _) in p.criteria {
        assert!(
            catalog.contains(id),
            "the profile judges `{id}`, which is not in the catalog — it can never run, and a \
             criterion that never runs blocks `ready` forever"
        );
    }
}

// ---------------------------------------------------------------------------
// The named threshold profiles: `standard` and `strict`, and the one refused.
// ---------------------------------------------------------------------------

#[test]
fn strict_only_tightens_and_claims_nothing_about_readiness() {
    let strict = veridex_core::profile::by_name("strict").expect("strict exists");
    assert!(
        !strict.judges_readiness(),
        "a threshold profile has no criteria, so it must not produce a readiness verdict"
    );
    assert!(strict.criteria.is_empty());

    // Every threshold it names is tighter than the default — which is what keeps it out of
    // `SCOPE.NARROWED` and usable with `--min-score`.
    let d = veridex_core::Tolerances::default();
    let applied = strict.apply_tolerances(d);
    assert!(applied.clock_skew_ns < d.clock_skew_ns);
    assert!(applied.rate_deviation < d.rate_deviation);
    assert!(applied.gap_factor < d.gap_factor);
    assert!(applied.jitter_cv < d.jitter_cv);
    assert!(applied.outlier_z < d.outlier_z);
    assert!(applied.sequence_drop_fraction < d.sequence_drop_fraction);

    // And it cannot relax a threshold an operator set tighter still.
    let tighter = veridex_core::Tolerances {
        clock_skew_ns: 1_000_000,
        outlier_z: 3.0,
        ..d
    };
    let applied = strict.apply_tolerances(tighter);
    assert_eq!(applied.clock_skew_ns, 1_000_000);
    assert_eq!(applied.outlier_z, 3.0);
}

#[test]
fn standard_is_the_defaults_under_a_name() {
    let standard = veridex_core::profile::by_name("standard").expect("standard exists");
    assert!(!standard.judges_readiness());
    let d = veridex_core::Tolerances::default();
    assert_eq!(standard.apply_tolerances(d), d);
    // Naming the default must not change a configured value either.
    let configured = veridex_core::Tolerances {
        gap_factor: 1.5,
        ..d
    };
    assert_eq!(standard.apply_tolerances(configured), configured);
}

#[test]
fn a_loosening_profile_is_refused_with_its_reason() {
    // `lenient` is the name people reach for, and "unknown profile" would read as an oversight
    // rather than a refusal. A profile that loosens is a narrowing, and Veridex discloses a
    // narrowing per threshold rather than letting a reassuring name carry it.
    for name in ["lenient", "relaxed", "permissive"] {
        assert!(veridex_core::profile::by_name(name).is_none());
        let reason = veridex_core::profile::refusal_reason(name)
            .unwrap_or_else(|| panic!("`{name}` must be refused with a reason"));
        assert!(reason.contains("SCOPE.NARROWED"), "{reason}");
        assert!(reason.contains("veridex.toml"), "{reason}");
    }
    // An actual typo still gets the plain unknown-name treatment.
    assert!(veridex_core::profile::refusal_reason("wrold-model-ready").is_none());

    // Every name the catalog advertises resolves.
    for name in veridex_core::profile::KNOWN_PROFILES {
        assert!(
            veridex_core::profile::by_name(name).is_some(),
            "`{name}` is advertised but does not resolve"
        );
    }
}

/// `docs/profiles.md` states the `world-model-ready` criteria twice — once as a table, once inside a
/// sample `verify` transcript — and nothing checked either against the code.
///
/// Both went stale by hand this week: adding a criterion meant remembering two edits in a file the
/// compiler never reads, in a document whose entire value is that a reader can trust it names what
/// the tool actually attests. A certificate that claims eight criteria beside a page that lists
/// seven is worse than a page with no list.
///
/// The table is checked by *identity* — the set of check ids must match exactly, in both directions,
/// so neither an added criterion nor a removed one can slip past. The transcript is checked by
/// *identity and text*: its lines quote each criterion's threshold verbatim, so a reworded threshold
/// has to be reworded here too.
#[test]
fn the_profiles_page_lists_exactly_the_criteria_the_profile_attests() {
    let page = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/profiles.md"),
    )
    .expect("docs/profiles.md is part of the repo");
    let criteria = veridex_core::profile::world_model_ready().criteria;

    // The table: every row naming a check id, as `| … | `autonomy.x` | … |`.
    let tabled: std::collections::BTreeSet<&str> = page
        .lines()
        .filter(|l| l.starts_with('|'))
        .filter_map(|l| l.split('`').nth(1))
        .filter(|id| id.starts_with("autonomy."))
        .collect();
    let expected: std::collections::BTreeSet<&str> = criteria.iter().map(|(id, _)| *id).collect();
    assert_eq!(
        tabled, expected,
        "docs/profiles.md's criteria table must list exactly the profile's criteria"
    );

    // The sample `verify` transcript: `✓ autonomy.x — <threshold>`, quoting the threshold verbatim.
    let transcript: std::collections::BTreeMap<&str, &str> = page
        .lines()
        .map(str::trim)
        .filter_map(|l| l.strip_prefix('✓').or_else(|| l.strip_prefix('✗')))
        .filter_map(|l| l.trim().split_once(" — "))
        .collect();
    let from_code: std::collections::BTreeMap<&str, &str> = criteria.iter().copied().collect();
    assert_eq!(
        transcript, from_code,
        "docs/profiles.md's sample verify output must quote every criterion and its threshold"
    );
}

#[test]
fn a_rig_with_no_satellite_receiver_is_not_a_world_model_candidate() {
    // Two of the nine criteria are about the satellite receiver, and the profile's own rationale
    // says why: "a drive whose fix is impossible or never acquired cannot be aligned to a map or to
    // another drive, which is what a world model built from more than one of them requires."
    //
    // A rig with no receiver at all cannot be aligned either — and both checks produce no findings
    // over a stream that does not exist, so the report signed "✓ every satellite fix is a possible
    // place, and the receiver actually had one" and "✓ no satellite receiver reporting no fix for
    // more than 5% of its messages" for a drive that never had one. Two vacuously true sentences in
    // the document's strongest claim.
    //
    // Same shape, and same answer, as the rig with no ego trajectory: the profile abstains rather
    // than passing on nothing. `N/A` is not a judgement that the rig is bad — it says this profile
    // has nothing to say about it.
    let p = profile::world_model_ready();

    // LiDAR + IMU + CAN + camera, with an ego trajectory and no receiver — an indoor or
    // closed-course rig, which is an ordinary thing to record rather than a contrived one. Three rig
    // sensors of two modalities, so it is a rig; a camera, so it perceives; an ego trajectory, so it
    // would otherwise be a world-model candidate.
    let ticks: Vec<i64> = (0..20).map(|i| i * 100_000_000).collect();
    let mut d = healthy_rig();
    assert!(
        (p.applies_to)(&d),
        "the rig with a receiver is a candidate, so the fixture isolates the receiver"
    );
    d.episodes[0].streams.retain(|s| s.name != "gnss");
    d.episodes[0]
        .streams
        .push(sensor("can", Modality::CanSignal, &ticks));
    let xfs = &mut d.calibration.as_mut().unwrap().transforms;
    xfs.retain(|t| t.child_frame != "gnss_frame");
    xfs.push(xf("base_link", "can_frame"));

    assert!(
        veridex_core::checks::autonomy::is_rig_episode(&d.episodes[0]),
        "it is still a rig — this is about the receiver, not about rig detection"
    );
    assert!(
        !(p.applies_to)(&d),
        "without a receiver the profile must abstain, not vacuously pass its two GNSS criteria"
    );

    let verdict = verdict_for(&d, &p);
    let r = ReadinessReport::evaluate(&p, &verdict, &d);
    assert!(!r.applicable, "reported N/A");
    assert!(!r.ready, "and never ready");
}

#[test]
fn the_documented_verify_output_prints_the_lines_the_renderer_prints() {
    // `docs/profiles.md` shows a real `verify` over a readiness certificate. A sample that has
    // drifted is worse than none: it reads as a transcript. This one had already gone stale once —
    // the `findings:` line was added to the renderer and the page kept showing the output from
    // before it existed, which is exactly the failure `docs: the headline report was a sketch the
    // tool has never printed` was about.
    //
    // Held on the *labels*, not the values: the hash, timestamp and key are properties of one run,
    // while the set of lines is a property of the renderer. A line added to `render_verified` or
    // removed from it fails this until the page is updated.
    let page = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("docs/profiles.md"),
    )
    .expect("docs/profiles.md is readable");
    let sample = page
        .split("✓ certificate verified")
        .nth(1)
        .expect("the page shows a verify transcript")
        .split("```")
        .next()
        .expect("the transcript is fenced");

    let documented: BTreeSet<String> = labels_in(sample);

    // The same shape of certificate the sample is of: a rig, judged against the profile.
    let p = profile::world_model_ready();
    let d = healthy_rig();
    let signed = certify_with(&d, &p);
    let verified = veridex_core::certificate::verify(&signed, None, None).expect("verifies");
    let rendered = veridex_core::certificate::render_verified(&signed, &verified, true, false);
    let actual: BTreeSet<String> = labels_in(&rendered);

    assert!(
        !actual.is_empty() && actual.contains("findings"),
        "the fixture must exercise the renderer's lines: {actual:?}"
    );
    assert_eq!(
        documented, actual,
        "docs/profiles.md shows a different set of `verify` lines than the renderer prints — \
         update the transcript on the page"
    );
}

/// The `  label:` prefixes of an indented transcript, which are the renderer's lines rather than one
/// run's values. Criterion rows (`✓ …`, `✗ …`) and warning lines (`⚠ …`) carry no label and are skipped.
fn labels_in(text: &str) -> BTreeSet<String> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            let (label, _) = line.split_once(':')?;
            let label = label.trim();
            (!label.is_empty()
                && label
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == ' ' || c == '_'))
            .then(|| label.to_string())
        })
        .collect()
}

#[test]
fn a_receiver_whose_positions_were_never_decoded_does_not_pass_its_criteria() {
    // `autonomy.point-cloud-density` already gets this right: a LiDAR whose per-message point counts
    // were never read makes it abstain out loud (`AUTONOMY.POINT_CLOUD_UNMEASURED`), which refuses
    // the criterion — "every point-cloud sensor actually recorded points" cannot be attested over
    // counts nobody read. The fixture below carries point counts for exactly that reason.
    //
    // The receiver is the same situation one sensor over, and gets the opposite treatment.
    // `autonomy.gnss-plausibility` reads decoded lat/lon/alt dimension statistics and
    // `autonomy.gnss-fix-availability` reads the receiver's own status; a `Gnss` stream carrying
    // neither — an adapter that never decoded `NavSatFix`, which is any format that does not model
    // it — makes both `continue` and report nothing, so both criteria come back met over a receiver
    // whose data was never read.
    let p = profile::world_model_ready();
    let mut d = healthy_rig();
    let gnss = d.episodes[0]
        .streams
        .iter_mut()
        .find(|s| s.modality == Modality::Gnss)
        .expect("the rig has a receiver");
    assert!(
        gnss.observed_dim_stats.is_some() && gnss.observed_fix_availability.is_some(),
        "the healthy rig's receiver is decoded, so this test isolates the decode"
    );
    // The receiver is still there, still stamping frames on time — an adapter simply never read
    // `NavSatFix` bodies, which is every format that does not model them.
    gnss.dim_names = None;
    gnss.observed_dim_stats = None;
    gnss.observed_fix_availability = None;
    gnss.observed_gnss_travel = None;

    let verdict = verdict_for(&d, &p);
    let r = ReadinessReport::evaluate(&p, &verdict, &d);
    for c in r
        .criteria
        .iter()
        .filter(|c| c.check_id.starts_with("autonomy.gnss"))
    {
        assert!(
            !c.passed,
            "`{}` must not be met over a receiver nothing decoded: {c:?}",
            c.check_id
        );
    }
}

#[test]
fn a_rig_with_no_transform_tree_does_not_report_its_sensors_resolved() {
    // `autonomy.sensor-frame-resolution` returns early when the dataset carries no calibration at
    // all, deferring to `autonomy.calibration-completeness`: "No tree at all is one defect, reported
    // once." That is right about the *report* — one defect, named once — and wrong about the
    // criteria, which are per check. The certificate then carries
    //
    //     ✗ autonomy.calibration-completeness — a connected, unambiguous transform (TF) tree …
    //     ✓ autonomy.sensor-frame-resolution — every sensor's own frame resolves through the tree to a camera
    //
    // and the second sentence is false: no sensor's frame resolves through a tree that does not
    // exist. `ready` is already false from the first, so nothing is certified that should not be —
    // but a reader deciding what to fix is told the spatial wiring is sound, and a signed document
    // should not contain a sentence that is untrue about the run it describes.
    let p = profile::world_model_ready();
    let mut d = healthy_rig();
    d.calibration = None;
    assert!((p.applies_to)(&d), "still a world-model candidate");

    let verdict = verdict_for(&d, &p);
    let r = ReadinessReport::evaluate(&p, &verdict, &d);
    let by = |id: &str| {
        r.criteria
            .iter()
            .find(|c| c.check_id == id)
            .unwrap_or_else(|| panic!("{id} is a criterion"))
            .passed
    };
    assert!(
        !by("autonomy.calibration-completeness"),
        "the missing tree is a defect and is reported"
    );
    assert!(
        !by("autonomy.sensor-frame-resolution"),
        "and no sensor resolves through a tree that does not exist"
    );
}
