//! Behavior tests for the MVP checks catalog.

use veridex_core::cdm::{
    ClockKind, Dataset, Episode, Frame, Label, Modality, Provenance, ProvenanceClass,
    ProvenanceElement, ProvenanceScope, Stream, ValueRef,
};
use veridex_core::check::{Check, Severity};
use veridex_core::checks::{autonomy, provenance, semantic, statistical, structural, temporal};

fn vref() -> ValueRef {
    ValueRef {
        uri: "x".into(),
        byte_offset: None,
        byte_len: None,
        content_hash: None,
    }
}

fn frames_at(ts: &[i64]) -> Vec<Frame> {
    ts.iter()
        .map(|t| Frame {
            ts: *t,
            value_ref: vref(),
        })
        .collect()
}

fn stream(name: &str, clock: &str, rate: Option<f64>, ts: &[i64]) -> Stream {
    Stream {
        name: name.into(),
        modality: Modality::ScalarState,
        declared_rate_hz: rate,
        clock_id: clock.into(),
        clock_kind: ClockKind::Measured,
        dtype: None,
        shape: None,
        dim_names: None,
        stats: None,
        dim_stats: None,
        observed_stats: None,
        observed_saturation: None,
        observed_non_finite: None,
        observed_dim_stats: None,
        latched: None,
        declared_range: None,
        point_fields: None,
        observed_diagnostics: None,
        observed_point_counts: None,
        observed_image_dims: None,
        observed_body_decodes: None,
        observed_byte_order: None,
        observed_header_stamps: None,
        observed_sequence: None,
        observed_fix_availability: None,
        observed_gnss_travel: None,
        observed_imu_rotation: None,
        media: None,
        frame_id: None,
        frames: frames_at(ts),
    }
}

fn episode(index: u64, streams: Vec<Stream>) -> Episode {
    Episode {
        index,
        start_ts: None,
        end_ts: None,
        streams,
        task: None,
        labels: vec![],
        ego_poses: None,
        ego_frame: None,
        declared_frame_count: None,
    }
}

fn dataset(episodes: Vec<Episode>) -> Dataset {
    Dataset {
        id: "t".into(),
        calibration: None,
        metadata: vec![],
        provenance: vec![],
        episodes,
    }
}

// ---- structural ----

#[test]
fn duplicate_episode_index_is_a_boundary_error() {
    let d = dataset(vec![
        episode(0, vec![stream("s", "c", None, &[0, 1])]),
        episode(0, vec![stream("s", "c", None, &[0, 1])]),
    ]);
    let f = structural::EpisodeBoundary.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STRUCTURAL.EPISODE_BOUNDARY");
    assert_eq!(f[0].severity, Severity::Error);
    assert!(!f[0].risk.is_empty(), "check must document a risk");
    assert!(!f[0].remedy.is_empty(), "check must document a remedy");
}

#[test]
fn an_episode_that_starts_and_ends_at_once_is_short_not_inverted() {
    // The rule reports an *inverted* boundary — `start > end` — and a single-frame episode has
    // `start == end`, which is short, not backwards. Unpinned: a mutation sweep flipping `>` to
    // `>=` left the suite green, and the rule would then have called every one-frame episode a
    // corrupt boundary. Reachable on any real dataset with a one-frame episode.
    let mut ep = episode(0, vec![stream("s", "c", None, &[5])]);
    ep.start_ts = Some(5);
    ep.end_ts = Some(5);
    assert!(structural::EpisodeBoundary
        .run(&dataset(vec![ep]))
        .is_empty());

    // One nanosecond the wrong way round is inverted.
    let mut bad = episode(0, vec![stream("s", "c", None, &[5])]);
    bad.start_ts = Some(6);
    bad.end_ts = Some(5);
    assert_eq!(
        structural::EpisodeBoundary.run(&dataset(vec![bad])).len(),
        1
    );
}

#[test]
fn inverted_episode_bounds_are_flagged() {
    let mut ep = episode(0, vec![stream("s", "c", None, &[0, 1])]);
    ep.start_ts = Some(100);
    ep.end_ts = Some(50);
    let f = structural::EpisodeBoundary.run(&dataset(vec![ep]));
    assert_eq!(f.len(), 1);
    assert!(f[0].message.contains("inverted"));
}

#[test]
fn declared_episode_length_mismatch_is_a_boundary_error() {
    // The lerobot#4143 class: the manifest declares 7 frames for the episode but 10 were ingested.
    let mut ep = episode(
        1,
        vec![stream("s", "c", None, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9])],
    );
    ep.declared_frame_count = Some(7);
    let f = structural::EpisodeBoundary.run(&dataset(vec![ep]));
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STRUCTURAL.EPISODE_BOUNDARY");
    assert_eq!(f[0].severity, Severity::Error);
    assert!(f[0].message.contains("declares 7 frames but 10"));
    assert!(!f[0].risk.is_empty(), "check must document a risk");
    assert!(!f[0].remedy.is_empty(), "check must document a remedy");
}

#[test]
fn declared_episode_length_matching_or_absent_is_clean() {
    // Declared length equals the frames ingested → no boundary finding.
    let mut ep = episode(0, vec![stream("s", "c", None, &[0, 1, 2])]);
    ep.declared_frame_count = Some(3);
    assert!(structural::EpisodeBoundary
        .run(&dataset(vec![ep]))
        .is_empty());
    // No declared length at all → the comparison is skipped.
    let plain = episode(0, vec![stream("s", "c", None, &[0, 1, 2])]);
    assert!(structural::EpisodeBoundary
        .run(&dataset(vec![plain]))
        .is_empty());
}

#[test]
fn clean_episodes_produce_no_structural_findings() {
    let d = dataset(vec![
        episode(0, vec![stream("s", "c", None, &[0, 1, 2])]),
        episode(1, vec![stream("s", "c", None, &[0, 1, 2])]),
    ]);
    assert!(structural::EpisodeBoundary.run(&d).is_empty());
    assert!(structural::DegenerateEpisode.run(&d).is_empty());
}

#[test]
fn empty_and_single_frame_streams_are_degenerate() {
    let d = dataset(vec![episode(
        0,
        vec![
            stream("empty", "c", None, &[]),
            stream("single", "c", None, &[5]),
        ],
    )]);
    let f = structural::DegenerateEpisode.run(&d);
    let codes: Vec<&str> = f.iter().map(|x| x.code.as_str()).collect();
    assert!(codes.contains(&"STRUCTURAL.EMPTY_STREAM"));
    assert!(codes.contains(&"STRUCTURAL.SINGLE_FRAME_STREAM"));
    let empty = f
        .iter()
        .find(|x| x.code == "STRUCTURAL.EMPTY_STREAM")
        .unwrap();
    assert_eq!(empty.severity, Severity::Error);
    let single = f
        .iter()
        .find(|x| x.code == "STRUCTURAL.SINGLE_FRAME_STREAM")
        .unwrap();
    assert_eq!(single.severity, Severity::Warning);
}

#[test]
fn episode_with_no_streams_is_empty() {
    let f = structural::DegenerateEpisode.run(&dataset(vec![episode(0, vec![])]));
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STRUCTURAL.EMPTY_EPISODE");
}

#[test]
fn dataset_with_no_episodes_is_flagged() {
    let f = structural::DegenerateEpisode.run(&dataset(vec![]));
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STRUCTURAL.EMPTY_DATASET");
    assert_eq!(f[0].severity, Severity::Error);
}

#[test]
fn declared_episode_count_mismatch_is_flagged() {
    // Manifest says 3 episodes; only 2 were ingested → truncated export.
    let mut d = dataset(vec![
        episode(0, vec![stream("s", "c", None, &[0, 1])]),
        episode(1, vec![stream("s", "c", None, &[0, 1])]),
    ]);
    d.metadata
        .push((veridex_core::cdm::META_DECLARED_EPISODES.into(), "3".into()));
    let f = structural::DeclaredEpisodeCount.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STRUCTURAL.EPISODE_COUNT_MISMATCH");
    assert_eq!(f[0].severity, Severity::Error);
}

#[test]
fn declared_episode_count_matching_or_absent_is_clean() {
    let base = vec![
        episode(0, vec![stream("s", "c", None, &[0, 1])]),
        episode(1, vec![stream("s", "c", None, &[0, 1])]),
    ];
    // Matching declared count → no finding.
    let mut matches = dataset(base.clone());
    matches
        .metadata
        .push((veridex_core::cdm::META_DECLARED_EPISODES.into(), "2".into()));
    assert!(structural::DeclaredEpisodeCount.run(&matches).is_empty());
    // No declared count at all → check is skipped.
    assert!(structural::DeclaredEpisodeCount
        .run(&dataset(base))
        .is_empty());
}

#[test]
fn declared_frame_count_mismatch_is_flagged() {
    // Manifest says 5 frames; episodes hold 2 + 2 = 4 → truncated (episodes present but short).
    let mut d = dataset(vec![
        episode(0, vec![stream("s", "c", None, &[0, 1])]),
        episode(1, vec![stream("s", "c", None, &[0, 1])]),
    ]);
    d.metadata
        .push((veridex_core::cdm::META_DECLARED_FRAMES.into(), "5".into()));
    let f = structural::DeclaredFrameCount.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STRUCTURAL.FRAME_COUNT_MISMATCH");
    assert_eq!(f[0].severity, Severity::Error);
}

#[test]
fn declared_frame_count_matching_or_absent_is_clean() {
    // 2 + 2 = 4 actual frames; the longest stream per episode defines its length.
    let mut d = dataset(vec![
        episode(
            0,
            vec![
                stream("a", "c", None, &[0, 1]),
                stream("b", "c", None, &[0, 1]),
            ],
        ),
        episode(1, vec![stream("a", "c", None, &[0, 1])]),
    ]);
    d.metadata
        .push((veridex_core::cdm::META_DECLARED_FRAMES.into(), "4".into()));
    assert!(structural::DeclaredFrameCount.run(&d).is_empty());
    // No declared frame count → the comparison is skipped, and says so. Skipping it is right; doing
    // so silently was not, because a dataset with nothing to compare then produced byte-for-byte
    // what a dataset whose declared count matched produces.
    let plain = dataset(vec![episode(0, vec![stream("s", "c", None, &[0, 1])])]);
    let f = structural::DeclaredFrameCount.run(&plain);
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "STRUCTURAL.FRAME_COUNT_UNDECLARED");
    assert_eq!(f[0].severity, Severity::Info);
    assert!(
        f.iter()
            .all(|x| x.code != "STRUCTURAL.FRAME_COUNT_MISMATCH"),
        "an absent declaration is not a mismatch: {f:?}"
    );
}

#[test]
fn missing_episode_index_is_a_continuity_gap() {
    // Episodes 0, 1, 3 → episode 2 was dropped.
    let d = dataset(vec![
        episode(0, vec![stream("s", "c", None, &[0, 1])]),
        episode(1, vec![stream("s", "c", None, &[0, 1])]),
        episode(3, vec![stream("s", "c", None, &[0, 1])]),
    ]);
    let f = structural::EpisodeContinuity.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STRUCTURAL.EPISODE_INDEX_GAP");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(f[0].message.contains('2'));
}

#[test]
fn contiguous_episode_indices_have_no_gap() {
    let d = dataset(vec![
        episode(0, vec![stream("s", "c", None, &[0, 1])]),
        episode(1, vec![stream("s", "c", None, &[0, 1])]),
        episode(2, vec![stream("s", "c", None, &[0, 1])]),
    ]);
    assert!(structural::EpisodeContinuity.run(&d).is_empty());
    // A single episode (or none) can't have a gap.
    let one = dataset(vec![episode(7, vec![stream("s", "c", None, &[0, 1])])]);
    assert!(structural::EpisodeContinuity.run(&one).is_empty());
}

/// A stream whose frames carry content hashes: frame `i` gets `content_hash = [contents[i]; 32]`, so
/// two streams with equal `contents` have provably-identical content and differing `contents` do not.
/// A duplicate claim is only sound when frame content is known, so the duplicate tests use this.
fn stream_hashed(name: &str, clock: &str, ts: &[i64], contents: &[u8]) -> Stream {
    assert_eq!(ts.len(), contents.len());
    let frames = ts
        .iter()
        .zip(contents)
        .map(|(t, c)| Frame {
            ts: *t,
            value_ref: ValueRef {
                uri: "x".into(),
                byte_offset: None,
                byte_len: None,
                content_hash: Some([*c; 32]),
            },
        })
        .collect();
    Stream {
        name: name.into(),
        modality: Modality::ScalarState,
        declared_rate_hz: Some(10.0),
        clock_id: clock.into(),
        clock_kind: ClockKind::Measured,
        dtype: None,
        shape: None,
        dim_names: None,
        stats: None,
        dim_stats: None,
        observed_stats: None,
        observed_saturation: None,
        observed_non_finite: None,
        observed_dim_stats: None,
        latched: None,
        declared_range: None,
        point_fields: None,
        observed_diagnostics: None,
        observed_point_counts: None,
        observed_image_dims: None,
        observed_body_decodes: None,
        observed_byte_order: None,
        observed_header_stamps: None,
        observed_sequence: None,
        observed_fix_availability: None,
        observed_gnss_travel: None,
        observed_imu_rotation: None,
        media: None,
        frame_id: None,
        frames,
    }
}

#[test]
fn exact_duplicate_episodes_are_grouped() {
    // Episodes 0, 1, 2 where 0 and 2 have identical frame content (a re-upload). The check groups
    // them and reports both indices; the distinct episode 1 (same timing, different content) is not.
    let dup = || vec![stream_hashed("cam", "wall", &[0, 100, 200], &[1, 2, 3])];
    let distinct = vec![stream_hashed("cam", "wall", &[0, 100, 200], &[9, 9, 9])];
    let d = dataset(vec![
        episode(0, dup()),
        episode(1, distinct),
        episode(2, dup()),
    ]);
    let f = structural::DuplicateEpisode.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STRUCTURAL.DUPLICATE_EPISODE");
    assert_eq!(f[0].severity, Severity::Warning);
    // Both duplicate indices are named; the distinct episode is not.
    assert!(f[0].message.contains('0') && f[0].message.contains('2'));
    assert!(!f[0].message.contains('1'));
}

#[test]
fn same_timing_but_different_content_is_not_a_duplicate() {
    // The false-positive guard: two episodes with identical timestamps, schema, and stored stats but
    // DIFFERENT frame content are NOT duplicates. Without this, every same-length LeRobot episode
    // (shared relative time base + dataset-global stats) would be mis-flagged.
    let stats = Some(veridex_core::cdm::StreamStats {
        min: 0.0,
        max: 1.0,
        mean: 0.5,
        std: 0.1,
    });
    let mut a = stream_hashed("cam", "wall", &[0, 100, 200], &[1, 2, 3]);
    a.stats = stats;
    let mut b = stream_hashed("cam", "wall", &[0, 100, 200], &[4, 5, 6]); // same timing, other content
    b.stats = stats;
    let d = dataset(vec![episode(0, vec![a]), episode(1, vec![b])]);
    assert!(structural::DuplicateEpisode.run(&d).is_empty());
}

#[test]
fn episodes_without_content_hashes_are_never_flagged_as_duplicates() {
    // The `stream` helper builds hashless frames (content_hash: None). Two structurally-identical
    // such episodes must NOT be flagged, because duplication can't be proven without frame content —
    // this is exactly the shape-only coincidence that would false-positive on real datasets.
    let ep_streams = || vec![stream("cam", "wall", Some(10.0), &[0, 100, 200])];
    let d = dataset(vec![episode(0, ep_streams()), episode(1, ep_streams())]);
    assert!(structural::DuplicateEpisode.run(&d).is_empty());
}

/// A stream with a given modality whose frames carry the given per-frame content bytes (`content_hash
/// = [byte; 32]`). Used to exercise the frozen-sensor check on real content.
fn stream_with_content(name: &str, modality: Modality, contents: &[u8]) -> Stream {
    let frames = contents
        .iter()
        .enumerate()
        .map(|(i, c)| Frame {
            ts: i as i64 * 1_000_000,
            value_ref: ValueRef {
                uri: name.into(),
                byte_offset: None,
                byte_len: None,
                content_hash: Some([*c; 32]),
            },
        })
        .collect();
    Stream {
        name: name.into(),
        modality,
        declared_rate_hz: Some(30.0),
        clock_id: "c".into(),
        clock_kind: ClockKind::Measured,
        dtype: None,
        shape: None,
        dim_names: None,
        stats: None,
        dim_stats: None,
        observed_stats: None,
        observed_saturation: None,
        observed_non_finite: None,
        observed_dim_stats: None,
        latched: None,
        declared_range: None,
        point_fields: None,
        observed_diagnostics: None,
        observed_point_counts: None,
        observed_image_dims: None,
        observed_body_decodes: None,
        observed_byte_order: None,
        observed_header_stamps: None,
        observed_sequence: None,
        observed_fix_availability: None,
        observed_gnss_travel: None,
        observed_imu_rotation: None,
        media: None,
        frame_id: None,
        frames,
    }
}

#[test]
fn a_frozen_video_stream_is_flagged_as_stuck() {
    // Eight byte-identical camera frames while timestamps advance — a frozen feed (run 8 ≥ 5).
    let cam = stream_with_content("camera", Modality::Video, &[7; 8]);
    let d = dataset(vec![episode(0, vec![cam])]);
    let f = structural::StuckStream.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STRUCTURAL.STUCK_STREAM");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(f[0].message.contains("frozen") || f[0].message.contains("stuck"));
}

#[test]
fn a_short_repeat_and_a_varying_video_stream_are_clean() {
    // A brief 3-frame repeat (an encoder hiccup, under the run-of-5 threshold) is not a freeze.
    let hiccup = stream_with_content("camera", Modality::Video, &[1, 1, 1, 2, 3, 4, 5, 6]);
    assert!(structural::StuckStream
        .run(&dataset(vec![episode(0, vec![hiccup])]))
        .is_empty());
    // A normal camera (every frame distinct) is clean.
    let varying = stream_with_content("camera", Modality::Video, &[1, 2, 3, 4, 5, 6, 7, 8]);
    assert!(structural::StuckStream
        .run(&dataset(vec![episode(0, vec![varying])]))
        .is_empty());
}

#[test]
fn a_constant_scalar_stream_is_not_a_stuck_video() {
    // A scalar stream held constant (an arm at rest) is legitimate — DEGENERATE's concern, not this.
    // The frozen-sensor check is scoped to Video, so an identical-content ScalarState is ignored.
    let rest = stream_with_content("state", Modality::ScalarState, &[9; 8]);
    assert!(structural::StuckStream
        .run(&dataset(vec![episode(0, vec![rest])]))
        .is_empty());
}

#[test]
fn a_hashless_video_stream_is_not_flagged_as_stuck() {
    // Without content hashes the check can't prove frames repeat, so it abstains (no false positive
    // on LeRobot video features, which live outside the Parquet and are unhashed).
    let cam = stream(
        "camera_hashless",
        "c",
        Some(30.0),
        &[0, 1, 2, 3, 4, 5, 6, 7],
    );
    let mut cam = cam;
    cam.modality = Modality::Video;
    assert!(structural::StuckStream
        .run(&dataset(vec![episode(0, vec![cam])]))
        .is_empty());
}

fn shaped(name: &str, dtype: Option<&str>, shape: Option<Vec<u64>>, ts: &[i64]) -> Stream {
    Stream {
        name: name.into(),
        modality: Modality::ScalarState,
        declared_rate_hz: None,
        clock_id: "c".into(),
        clock_kind: ClockKind::Measured,
        dtype: dtype.map(Into::into),
        shape,
        stats: None,
        dim_stats: None,
        observed_stats: None,
        observed_saturation: None,
        observed_non_finite: None,
        observed_dim_stats: None,
        latched: None,
        declared_range: None,
        point_fields: None,
        observed_diagnostics: None,
        observed_point_counts: None,
        observed_image_dims: None,
        observed_body_decodes: None,
        observed_byte_order: None,
        observed_header_stamps: None,
        observed_sequence: None,
        observed_fix_availability: None,
        observed_gnss_travel: None,
        observed_imu_rotation: None,
        media: None,
        frame_id: None,
        dim_names: None,
        frames: frames_at(ts),
    }
}

#[test]
fn shape_mismatch_across_episodes_is_flagged() {
    let d = dataset(vec![
        episode(
            0,
            vec![shaped(
                "observation.state",
                Some("float32"),
                Some(vec![6]),
                &[0],
            )],
        ),
        episode(
            1,
            vec![shaped(
                "observation.state",
                Some("float32"),
                Some(vec![7]),
                &[0],
            )],
        ),
    ]);
    let f = structural::ShapeConsistency.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STRUCTURAL.SHAPE_MISMATCH");
    assert_eq!(f[0].severity, Severity::Error);
}

#[test]
fn dtype_mismatch_across_episodes_is_flagged() {
    let d = dataset(vec![
        episode(0, vec![shaped("action", Some("float32"), None, &[0])]),
        episode(1, vec![shaped("action", Some("int64"), None, &[0])]),
    ]);
    let f = structural::ShapeConsistency.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STRUCTURAL.SHAPE_MISMATCH");
}

#[test]
fn consistent_shapes_produce_no_finding_and_drift_reports_once() {
    // Consistent across episodes → clean.
    let clean = dataset(vec![
        episode(0, vec![shaped("s", Some("float32"), Some(vec![4]), &[0])]),
        episode(1, vec![shaped("s", Some("float32"), Some(vec![4]), &[0])]),
    ]);
    assert!(structural::ShapeConsistency.run(&clean).is_empty());

    // A stream that never declares a schema is skipped (Veridex never infers).
    let undeclared = dataset(vec![
        episode(0, vec![shaped("s", None, None, &[0])]),
        episode(1, vec![shaped("s", None, None, &[0])]),
    ]);
    assert!(structural::ShapeConsistency.run(&undeclared).is_empty());

    // Drift spanning three episodes yields exactly one finding, not two.
    let drift = dataset(vec![
        episode(0, vec![shaped("s", Some("float32"), Some(vec![4]), &[0])]),
        episode(1, vec![shaped("s", Some("float32"), Some(vec![5]), &[0])]),
        episode(2, vec![shaped("s", Some("float32"), Some(vec![6]), &[0])]),
    ]);
    assert_eq!(structural::ShapeConsistency.run(&drift).len(), 1);
}

#[test]
fn stream_missing_from_some_episodes_is_flagged() {
    // `wrist` is present in episode 0 but absent from episode 1.
    let d = dataset(vec![
        episode(
            0,
            vec![
                stream("base", "c", None, &[0, 1]),
                stream("wrist", "c", None, &[0, 1]),
            ],
        ),
        episode(1, vec![stream("base", "c", None, &[0, 1])]),
    ]);
    let findings = structural::StreamPresence.run(&d);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].code, "STRUCTURAL.STREAM_PRESENCE_INCONSISTENT");
    assert_eq!(findings[0].severity, Severity::Warning);
    assert!(findings[0].message.contains("wrist"));
    assert!(findings[0].message.contains("1 of 2"));
    assert!(findings[0].message.contains("missing from 1"));
}

#[test]
fn stream_present_in_every_episode_is_clean() {
    let d = dataset(vec![
        episode(0, vec![stream("base", "c", None, &[0, 1])]),
        episode(1, vec![stream("base", "c", None, &[0, 1])]),
    ]);
    assert!(structural::StreamPresence.run(&d).is_empty());
}

#[test]
fn stream_presence_needs_two_populated_episodes_and_ignores_empty_ones() {
    // A single populated episode has nothing to compare against.
    let single = dataset(vec![episode(0, vec![stream("base", "c", None, &[0, 1])])]);
    assert!(structural::StreamPresence.run(&single).is_empty());

    // An empty episode is DegenerateEpisode's concern; it must not make `base` look inconsistent,
    // and with only one populated episode remaining there is nothing to compare.
    let with_empty = dataset(vec![
        episode(0, vec![stream("base", "c", None, &[0, 1])]),
        episode(1, vec![]),
    ]);
    assert!(structural::StreamPresence.run(&with_empty).is_empty());
}

#[test]
fn duplicate_episode_indices_do_not_produce_a_malformed_presence_finding() {
    // Two episodes share index 0 (a boundary corruption EpisodeBoundary flags). `base` is present in
    // both, so it is in every *distinct* episode — the presence check must stay silent rather than
    // emit "present in 1 of 2 episodes; missing from " with an empty list.
    let d = dataset(vec![
        episode(0, vec![stream("base", "c", None, &[0, 1])]),
        episode(0, vec![stream("base", "c", None, &[0, 1])]),
    ]);
    assert!(structural::StreamPresence.run(&d).is_empty());
}

// ---- near-duplicate episodes ----

/// A ten-frame stream whose contents are the given bytes, at 100 ms spacing from `start`.
fn near_stream(name: &str, start: i64, contents: &[u8]) -> veridex_core::cdm::Stream {
    let ts: Vec<i64> = (0..contents.len() as i64)
        .map(|i| start + i * 100_000_000)
        .collect();
    stream_hashed(name, "c", &ts, contents)
}

/// The check under test, at its default threshold.
fn near_duplicate() -> structural::NearDuplicateEpisode {
    structural::NearDuplicateEpisode { min_overlap: 0.8 }
}

#[test]
fn an_episode_re_uploaded_with_its_tail_trimmed_is_a_near_duplicate() {
    // The case the exact check cannot see: same recording, fewer frames, different timestamps.
    let original: Vec<u8> = (0..12).collect();
    let trimmed: Vec<u8> = (0..10).collect();
    let d = dataset(vec![
        episode(0, vec![near_stream("s", 0, &original)]),
        episode(1, vec![near_stream("s", 5_000_000_000, &trimmed)]),
    ]);
    // The exact check is silent, which is why this one has to speak.
    assert!(structural::DuplicateEpisode.run(&d).is_empty());

    let f = near_duplicate().run(&d);
    assert_eq!(f.len(), 1, "one root cause, one finding: {f:?}");
    assert_eq!(f[0].code, "STRUCTURAL.NEAR_DUPLICATE_EPISODE");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(f[0].message.contains("0, 1"), "{}", f[0].message);
    assert!(!f[0].risk.is_empty() && !f[0].remedy.is_empty());
}

#[test]
fn a_stream_exactly_at_the_distinct_floor_is_evidence() {
    // Eight distinct frames of ten is exactly `MIN_DISTINCT_FRACTION`, and "at least" includes it.
    let at_floor: Vec<u8> = vec![0, 1, 2, 3, 4, 5, 6, 7, 7, 7];
    let trimmed: Vec<u8> = (0..8).collect();
    let d = dataset(vec![
        episode(0, vec![near_stream("s", 0, &at_floor)]),
        episode(1, vec![near_stream("s", 5_000_000_000, &trimmed)]),
    ]);
    let f = near_duplicate().run(&d);
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "STRUCTURAL.NEAR_DUPLICATE_EPISODE");
}

#[test]
fn two_genuinely_different_episodes_are_not_near_duplicates() {
    let a: Vec<u8> = (0..12).collect();
    let b: Vec<u8> = (100..112).collect();
    let d = dataset(vec![
        episode(0, vec![near_stream("s", 0, &a)]),
        episode(1, vec![near_stream("s", 5_000_000_000, &b)]),
    ]);
    assert!(near_duplicate().run(&d).is_empty());

    // And a pair that overlaps, but not enough: 6 of 12 frames is half, under the 0.8 default.
    let half: Vec<u8> = (0..6).chain(200..206).collect();
    let d = dataset(vec![
        episode(0, vec![near_stream("s", 0, &a)]),
        episode(1, vec![near_stream("s", 5_000_000_000, &half)]),
    ]);
    assert!(
        near_duplicate().run(&d).is_empty(),
        "half an episode is not a copy of it"
    );
}

#[test]
fn a_stream_that_repeats_itself_is_not_evidence_of_anything() {
    // The false-positive class this check would otherwise fall into: an arm at rest, a locked
    // joint, a quantized channel. Every episode of the dataset shares those values, and that is a
    // fact about the sensor, not about duplication.
    let resting = [7u8; 12];
    let d = dataset(vec![
        episode(0, vec![near_stream("joint", 0, &resting)]),
        episode(1, vec![near_stream("joint", 5_000_000_000, &resting)]),
    ]);
    assert!(
        near_duplicate().run(&d).is_empty(),
        "a stream with one distinct value cannot evidence duplication"
    );

    // A short stream is not evidence either: two three-frame episodes coinciding is a coincidence.
    let short: Vec<u8> = (0..4).collect();
    let d = dataset(vec![
        episode(0, vec![near_stream("s", 0, &short)]),
        episode(1, vec![near_stream("s", 5_000_000_000, &short)]),
    ]);
    assert!(near_duplicate().run(&d).is_empty());
}

#[test]
fn one_agreeing_stream_cannot_outvote_a_disagreeing_one() {
    // Two episodes whose proprioception happens to repeat, and whose camera does not. The camera is
    // the evidence that these are different recordings, and it must win.
    let same: Vec<u8> = (0..12).collect();
    let different: Vec<u8> = (100..112).collect();
    let d = dataset(vec![
        episode(
            0,
            vec![near_stream("state", 0, &same), near_stream("cam", 0, &same)],
        ),
        episode(
            1,
            vec![
                near_stream("state", 5_000_000_000, &same),
                near_stream("cam", 5_000_000_000, &different),
            ],
        ),
    ]);
    assert!(
        near_duplicate().run(&d).is_empty(),
        "the weakest shared stream decides"
    );
}

#[test]
fn an_exact_duplicate_is_reported_once_by_the_check_that_proves_it() {
    // Both checks look at the same pair. The exact one proves more, so it speaks; this one must not
    // double the deduction — and the suppression is computed from the exact check's own signature,
    // so it can never be wider than what that check actually reports.
    let contents: Vec<u8> = (0..12).collect();
    let d = dataset(vec![
        episode(0, vec![near_stream("s", 0, &contents)]),
        episode(1, vec![near_stream("s", 0, &contents)]),
    ]);
    assert_eq!(structural::DuplicateEpisode.run(&d).len(), 1);
    assert!(
        near_duplicate().run(&d).is_empty(),
        "the exact check speaks for this pair"
    );

    // Same frames, *different* timestamps: the exact check is silent (its signature includes the
    // time base), so this one must not be silent too — that is the direction that loses a defect.
    let d = dataset(vec![
        episode(0, vec![near_stream("s", 0, &contents)]),
        episode(1, vec![near_stream("s", 5_000_000_000, &contents)]),
    ]);
    assert!(structural::DuplicateEpisode.run(&d).is_empty());
    assert_eq!(near_duplicate().run(&d).len(), 1);
}

#[test]
fn three_copies_of_one_recording_are_one_finding() {
    // The score deducts per finding, so a group of near-identical episodes must not be charged once
    // per pair.
    let contents: Vec<u8> = (0..12).collect();
    let d = dataset(vec![
        episode(0, vec![near_stream("s", 0, &contents)]),
        episode(1, vec![near_stream("s", 1_000_000_000, &contents[..11])]),
        episode(2, vec![near_stream("s", 2_000_000_000, &contents[..10])]),
    ]);
    let f = near_duplicate().run(&d);
    assert_eq!(f.len(), 1, "three pairs, one group, one finding: {f:?}");
    assert!(f[0].message.contains("0, 1, 2"), "{}", f[0].message);
}

#[test]
fn an_unhashed_stream_is_not_read_as_agreement() {
    // Without hashes there is no evidence either way, and "no evidence" must not read as "no
    // overlap" *or* as overlap. The dataset-level abstention is disclosed by
    // `structural.content-measurability`.
    let contents: Vec<u8> = (0..12).collect();
    let ts: Vec<i64> = (0..12).map(|i| i * 100_000_000).collect();
    let d = dataset(vec![
        episode(
            0,
            vec![
                near_stream("s", 0, &contents),
                stream("video", "c", None, &ts),
            ],
        ),
        episode(
            1,
            vec![
                near_stream("s", 5_000_000_000, &contents),
                stream("video", "c", None, &ts),
            ],
        ),
    ]);
    // The hashed stream still carries the claim; the unhashed one neither helps nor blocks it.
    assert_eq!(near_duplicate().run(&d).len(), 1);
}

#[test]
fn the_threshold_is_the_one_the_run_was_configured_with() {
    let a: Vec<u8> = (0..12).collect();
    let half: Vec<u8> = (0..6).chain(200..206).collect();
    let d = dataset(vec![
        episode(0, vec![near_stream("s", 0, &a)]),
        episode(1, vec![near_stream("s", 5_000_000_000, &half)]),
    ]);
    assert!(near_duplicate().run(&d).is_empty());
    let sensitive = structural::NearDuplicateEpisode { min_overlap: 0.5 };
    assert_eq!(sensitive.run(&d).len(), 1, "half clears a half threshold");
}

#[test]
fn a_recording_uploaded_forty_times_is_still_a_near_duplicate() {
    // The cap on how many episodes may share one frame hash exists to stop the pair counting going
    // quadratic on boilerplate — a home position, a calibration frame. Set too low it defeats the
    // very case the check is for: a recording ingested forty times shares *every* frame with
    // thirty-nine others, so every one of its hashes is over a cap of 32 and the whole group goes
    // unreported. The global pair ceiling is what bounds the pathological case, and it abstains
    // loudly rather than silently.
    let contents: Vec<u8> = (0..12).collect();
    let episodes: Vec<_> = (0..40u64)
        .map(|i| {
            // Different time base each upload, so the exact check is silent and this one must speak.
            episode(
                i,
                vec![near_stream("s", i as i64 * 1_000_000_000, &contents)],
            )
        })
        .collect();
    let d = dataset(episodes);
    assert!(
        structural::DuplicateEpisode.run(&d).is_empty(),
        "different time bases: the exact check does not speak for these"
    );

    let f = near_duplicate().run(&d);
    assert_eq!(f.len(), 1, "forty copies, one group, one finding: {f:?}");
    assert!(f[0].message.contains("39"), "{}", f[0].message);
}

#[test]
fn an_abstention_does_not_swallow_the_near_duplicates_already_found() {
    // The failure this pins: the abstention *replaced* the result. One boilerplate-only episode
    // among a thousand, or one pair past the tracking ceiling, and every near-duplicate the check
    // had already found was thrown away behind a note saying some episodes were not examined. A
    // reader saw an info line about coverage and no warning at all — the copy was not absent from
    // the report, it was deleted from it.
    //
    // The dataset: 600 episodes sharing one boilerplate frame content (past the per-hash ceiling,
    // so those are skipped), plus two episodes that are genuine near-duplicates of each other on
    // their own content.
    let boilerplate: Vec<u8> = (0..12).collect();
    let original: Vec<u8> = (100..112).collect();
    let trimmed: Vec<u8> = (100..110).collect();
    let mut episodes: Vec<_> = (0..600u64)
        .map(|i| {
            episode(
                i,
                vec![near_stream("s", i as i64 * 1_000_000_000, &boilerplate)],
            )
        })
        .collect();
    episodes.push(episode(600, vec![near_stream("s", 0, &original)]));
    episodes.push(episode(
        601,
        vec![near_stream("s", 9_000_000_000, &trimmed)],
    ));

    let f = near_duplicate().run(&dataset(episodes));
    let codes: Vec<&str> = f.iter().map(|x| x.code.as_str()).collect();
    assert!(
        codes.contains(&"STRUCTURAL.NEAR_DUPLICATE_EPISODE"),
        "the pair the check did find must survive the abstention: {codes:?}"
    );
    assert!(
        codes.contains(&"STRUCTURAL.NEAR_DUPLICATE_UNCHECKED"),
        "and the abstention must still be said: {codes:?}"
    );
    let pair = f
        .iter()
        .find(|x| x.code == "STRUCTURAL.NEAR_DUPLICATE_EPISODE")
        .expect("the pair");
    assert!(
        pair.message.contains("600") && pair.message.contains("601"),
        "{}",
        pair.message
    );
}

#[test]
fn episodes_the_boilerplate_rule_skipped_are_reported_not_passed_over() {
    // Past the boilerplate ceiling the check stops comparing — which is the right call for a home
    // position shared by every episode, and the wrong thing to do *silently* when it means an
    // episode was never examined at all. A silent skip and a clean result look identical.
    let contents: Vec<u8> = (0..12).collect();
    let episodes: Vec<_> = (0..600u64)
        .map(|i| {
            episode(
                i,
                vec![near_stream("s", i as i64 * 1_000_000_000, &contents)],
            )
        })
        .collect();
    let f = near_duplicate().run(&dataset(episodes));

    assert_eq!(f.len(), 1, "one abstention, not silence: {f:?}");
    assert_eq!(f[0].code, "STRUCTURAL.NEAR_DUPLICATE_UNCHECKED");
    assert_eq!(f[0].severity, Severity::Info);
    assert!(
        f[0].message.contains("600 episode(s)") && f[0].message.contains("boilerplate"),
        "{}",
        f[0].message
    );
}

// ---- temporal ----

#[test]
fn non_monotonic_timestamps_are_caught_with_frame_indices() {
    // decreases at frame 2
    let d = dataset(vec![episode(
        0,
        vec![stream("s", "c", None, &[0, 10, 5, 20])],
    )]);
    let f = temporal::Monotonicity.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "TEMPORAL.NON_MONOTONIC");
    assert!(f[0].message.contains("frame 2"));
}

#[test]
fn a_non_monotonic_stream_says_how_much_of_it_is_out_of_order() {
    // Logged as a converter batches it: three messages at each keyframe time, then one frame out
    // of order. The first fault alone reads the same as a single duplicated frame.
    let d = dataset(vec![episode(
        0,
        vec![stream("s", "c", None, &[0, 0, 0, 10, 10, 10, 5, 20])],
    )]);
    let f = temporal::Monotonicity.run(&d);
    assert_eq!(f.len(), 1, "{f:#?}");
    assert!(
        f[0].message
            .contains("of its 7 step(s), 4 repeat a timestamp and 1 go backwards"),
        "{}",
        f[0].message
    );
}

#[test]
fn repeated_timestamp_is_non_monotonic() {
    let d = dataset(vec![episode(0, vec![stream("s", "c", None, &[0, 10, 10])])]);
    assert_eq!(temporal::Monotonicity.run(&d).len(), 1);
}

#[test]
fn rate_conformance_flags_wrong_declared_rate() {
    // 11 frames over 1s => 10 Hz observed, but declared 50 Hz.
    let ts: Vec<i64> = (0..11).map(|i| i * 100_000_000).collect();
    let d = dataset(vec![episode(0, vec![stream("s", "c", Some(50.0), &ts)])]);
    let f = temporal::RateConformance::default().run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "TEMPORAL.RATE");

    // Declaring the correct 10 Hz produces no finding.
    let d_ok = dataset(vec![episode(0, vec![stream("s", "c", Some(10.0), &ts)])]);
    assert!(temporal::RateConformance::default().run(&d_ok).is_empty());
}

#[test]
fn rate_validity_flags_a_corrupt_declared_rate() {
    // Zero, negative, and non-finite declared rates are each corrupt metadata. Frames are provided
    // so this isn't confused with a degenerate stream; the fault is the declared rate itself.
    let ts = [0i64, 100_000_000, 200_000_000];
    for bad in [0.0, -30.0, f64::NAN, f64::INFINITY] {
        let d = dataset(vec![episode(0, vec![stream("s", "c", Some(bad), &ts)])]);
        let f = temporal::RateValidity.run(&d);
        assert_eq!(f.len(), 1, "declared rate {bad} should be flagged");
        assert_eq!(f[0].code, "TEMPORAL.INVALID_RATE");
        assert_eq!(f[0].severity, Severity::Error);
        // The rate/gap checks skip a corrupt rate silently — this is the check that catches it.
        assert!(temporal::RateConformance::default().run(&d).is_empty());
    }
}

#[test]
fn rate_validity_ignores_valid_and_absent_rates() {
    let ts = [0i64, 100_000_000, 200_000_000];
    // A positive, finite declared rate is fine.
    let good = dataset(vec![episode(0, vec![stream("s", "c", Some(10.0), &ts)])]);
    assert!(temporal::RateValidity.run(&good).is_empty());
    // No declared rate at all is fine — the check only judges a rate the source actually states.
    let absent = dataset(vec![episode(0, vec![stream("s", "c", None, &ts)])]);
    assert!(temporal::RateValidity.run(&absent).is_empty());
}

#[test]
fn rate_consistency_flags_a_stream_whose_rate_changes_between_episodes() {
    // `cam` is 30 Hz in episode 0 but 10 Hz in episode 2 — differently-configured sources pooled.
    let ts = [0i64, 100_000_000];
    let d = dataset(vec![
        episode(0, vec![stream("cam", "c", Some(30.0), &ts)]),
        episode(1, vec![stream("cam", "c", Some(30.0), &ts)]),
        episode(2, vec![stream("cam", "c", Some(10.0), &ts)]),
    ]);
    let f = temporal::RateConsistency.run(&d);
    assert_eq!(
        f.len(),
        1,
        "one finding per drifting stream, not per episode"
    );
    assert_eq!(f[0].code, "TEMPORAL.RATE_INCONSISTENT");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(f[0].message.contains("30.000") && f[0].message.contains("10.000"));
}

#[test]
fn rate_consistency_ignores_uniform_noise_and_absent_rates() {
    let ts = [0i64, 100_000_000];
    // Same rate across episodes → clean.
    let uniform = dataset(vec![
        episode(0, vec![stream("cam", "c", Some(30.0), &ts)]),
        episode(1, vec![stream("cam", "c", Some(30.0), &ts)]),
    ]);
    assert!(temporal::RateConsistency.run(&uniform).is_empty());
    // A sub-1% difference is floating-point noise, not a real rate change → clean.
    let noisy = dataset(vec![
        episode(0, vec![stream("cam", "c", Some(30.0), &ts)]),
        episode(1, vec![stream("cam", "c", Some(30.05), &ts)]),
    ]);
    assert!(temporal::RateConsistency.run(&noisy).is_empty());
    // Episodes that declare no rate can't be inconsistent.
    let absent = dataset(vec![
        episode(0, vec![stream("cam", "c", None, &ts)]),
        episode(1, vec![stream("cam", "c", None, &ts)]),
    ]);
    assert!(temporal::RateConsistency.run(&absent).is_empty());
}

/// An episode whose single stream spans `dur_ns` (frames at 0 and `dur_ns`), so
/// `episode_duration_ns` measures exactly `dur_ns`.
fn episode_lasting(index: u64, dur_ns: i64) -> Episode {
    episode(index, vec![stream("s", "c", None, &[0, dur_ns])])
}

#[test]
fn episode_duration_flags_a_truncated_episode() {
    // Four ~1 s episodes and one 10 ms fragment: median 1 s, so 10 ms is 100x shorter (> 10x).
    let d = dataset(vec![
        episode_lasting(0, 1_000_000_000),
        episode_lasting(1, 1_000_000_000),
        episode_lasting(2, 1_000_000_000),
        episode_lasting(3, 1_000_000_000),
        episode_lasting(4, 10_000_000),
    ]);
    let f = temporal::EpisodeDuration::default().run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "TEMPORAL.EPISODE_DURATION_OUTLIER");
    assert!(matches!(
        f[0].location,
        veridex_core::check::Location::Episode { episode: 4 }
    ));
}

#[test]
fn episode_duration_flags_a_stuck_recorder() {
    // One 20 s episode against four 1 s episodes: median 1 s, so 20 s is 20x longer (> 10x).
    let d = dataset(vec![
        episode_lasting(0, 1_000_000_000),
        episode_lasting(1, 1_000_000_000),
        episode_lasting(2, 1_000_000_000),
        episode_lasting(3, 1_000_000_000),
        episode_lasting(4, 20_000_000_000),
    ]);
    let f = temporal::EpisodeDuration::default().run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "TEMPORAL.EPISODE_DURATION_OUTLIER");
}

#[test]
fn the_duration_factor_bounds_are_inclusive_at_both_ends() {
    // The rule is `d < median / factor || d > median * factor`, so an episode exactly `factor` times
    // shorter or longer than the median is *at* the configured limit and not past it. Unpinned: the
    // sweep's `<` → `<=` mutation survived, and a user's `episode_duration_factor` could have been
    // silently tightened to flag an episode that sits on the boundary they chose. Reachable
    // exactly, because a median of 1 s over a factor of 10 is 100 ms in whole nanoseconds.
    let four_seconds_of_median = || {
        vec![
            episode_lasting(0, 1_000_000_000),
            episode_lasting(1, 1_000_000_000),
            episode_lasting(2, 1_000_000_000),
            episode_lasting(3, 1_000_000_000),
        ]
    };
    let judged = |dur: i64| {
        let mut eps = four_seconds_of_median();
        eps.push(episode_lasting(4, dur));
        temporal::EpisodeDuration { factor: 10.0 }
            .run(&dataset(eps))
            .len()
    };
    assert_eq!(
        judged(100_000_000),
        0,
        "exactly 10x shorter is at the limit"
    );
    assert_eq!(judged(10_000_000_000), 0, "and exactly 10x longer");
    assert_eq!(judged(99_000_000), 1, "past it in the short direction");
    assert_eq!(judged(10_100_000_000), 1, "and in the long one");
}

#[test]
fn episode_duration_abstains_below_the_minimum_episode_count() {
    // Only three episodes — too few for a stable median — so even a wild outlier is not flagged.
    let d = dataset(vec![
        episode_lasting(0, 1_000_000_000),
        episode_lasting(1, 1_000_000_000),
        episode_lasting(2, 1_000_000),
    ]);
    assert!(temporal::EpisodeDuration::default().run(&d).is_empty());
}

#[test]
fn episode_duration_ignores_natural_variation_within_factor() {
    // Durations 1–5 s all sit within 10x of the ~2.5 s median: normal task-length variation.
    let d = dataset(vec![
        episode_lasting(0, 1_000_000_000),
        episode_lasting(1, 2_000_000_000),
        episode_lasting(2, 3_000_000_000),
        episode_lasting(3, 5_000_000_000),
    ]);
    assert!(temporal::EpisodeDuration::default().run(&d).is_empty());
}

#[test]
fn gaps_are_detected_against_declared_rate() {
    // 10 Hz declared (100 ms expected); a 500 ms jump between frame 2 and 3 is a gap.
    let ts = [0i64, 100_000_000, 200_000_000, 700_000_000, 800_000_000];
    let d = dataset(vec![episode(0, vec![stream("s", "c", Some(10.0), &ts)])]);
    let f = temporal::Gaps::default().run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "TEMPORAL.GAP");
}

#[test]
fn a_grossly_overstated_rate_does_not_flood_the_gap_report() {
    // A stream declares 1 kHz (1 ms expected) but is actually sampled at ~10 Hz (100 ms intervals).
    // Trusting the declared rate would flag every one of the real intervals as a gap; the check must
    // fall back to the observed median and stay quiet on an otherwise-regular timeline. The wrong rate
    // itself is RateConformance's to report.
    let ts: Vec<i64> = (0..12).map(|i| i * 100_000_000).collect();
    let d = dataset(vec![episode(0, vec![stream("s", "c", Some(1000.0), &ts)])]);
    let gaps = temporal::Gaps::default().run(&d);
    assert!(
        gaps.is_empty(),
        "an overstated declared rate must not turn every interval into a gap: {} findings",
        gaps.len()
    );
    // A genuine gap on the same overstated-rate stream is still caught (observed-median baseline).
    let mut ts2: Vec<i64> = (0..12).map(|i| i * 100_000_000).collect();
    ts2.push(ts2.last().unwrap() + 1_000_000_000); // a 1 s hole ~10x the median
    let d2 = dataset(vec![episode(0, vec![stream("s", "c", Some(1000.0), &ts2)])]);
    let gaps2 = temporal::Gaps::default().run(&d2);
    assert_eq!(gaps2.len(), 1, "a real gap is still detected");
    assert_eq!(gaps2[0].code, "TEMPORAL.GAP");
}

/// A recorder that stops stops every stream at once. A shuttle bag paused that way 18 times, and
/// each pause came back once per topic: 434 gap warnings for one fact. It is reported once now, and
/// a stream that stopped on its own is still a gap of its own.
#[test]
fn a_pause_on_every_stream_at_once_is_one_finding_not_one_per_stream() {
    const MS: i64 = 1_000_000;
    // `a` at 10 Hz, `b` at 20 Hz offset by 5 ms; neither logs from 3 s to 8 s, and `a` alone drops
    // 1.0 s to 1.5 s.
    let a: Vec<i64> = (0..100)
        .map(|k| k * 100 * MS)
        .filter(|t| !(*t > 1_000 * MS && *t < 1_500 * MS) && !(*t > 3_000 * MS && *t < 8_000 * MS))
        .collect();
    let b: Vec<i64> = (0..200)
        .map(|k| k * 50 * MS + 5 * MS)
        .filter(|t| !(*t > 3_000 * MS && *t < 8_000 * MS))
        .collect();
    let d = dataset(vec![episode(
        0,
        vec![stream("a", "c", None, &a), stream("b", "c", None, &b)],
    )]);
    let f = temporal::Gaps::default().run(&d);
    let paused: Vec<_> = f
        .iter()
        .filter(|x| x.code == "TEMPORAL.RECORDING_PAUSED")
        .collect();
    assert_eq!(paused.len(), 1, "{f:#?}");
    assert!(
        paused[0].message.contains("1 time(s)"),
        "{}",
        paused[0].message
    );
    assert!(
        paused[0].message.contains("account for 2 gap(s)"),
        "{}",
        paused[0].message
    );
    let gaps: Vec<_> = f.iter().filter(|x| x.code == "TEMPORAL.GAP").collect();
    assert_eq!(gaps.len(), 1, "only `a`'s own drop: {f:#?}");
    assert!(
        gaps[0].message.contains("stream `a`"),
        "{}",
        gaps[0].message
    );

    // A silence covering less than half of a gap is not the recorder's: `b` logs once in the middle
    // of a 4 s hole in `a`, leaving silences of 2 s and 2 s on either side (each 50%), and once at
    // 1.2 s into it (silences of 1.2 s and 2.8 s: 70%). Only a silence of at least half the gap is
    // a pause; with `b` logging at 1 s, 2 s and 3 s (silences of 25%) it is `a`'s own gap.
    for (inside, paused) in [
        (vec![2_000i64], true),
        (vec![1_200], true),
        (vec![1_000, 2_000, 3_000], false),
    ] {
        let a: Vec<i64> = (0..100)
            .map(|k| k * 100 * MS)
            .filter(|t| !(*t > 3_000 * MS && *t < 7_000 * MS))
            .collect();
        let mut b: Vec<i64> = (0..200)
            .map(|k| k * 50 * MS + 5 * MS)
            .filter(|t| !(*t > 2_990 * MS && *t < 7_010 * MS))
            .collect();
        b.extend(inside.iter().map(|ms| (3_000 + ms) * MS));
        b.sort_unstable();
        // `b`'s own hole is bracketed by its frames at 2,955 ms and 7,055 ms; with them, the
        // silences inside `a`'s hole run from 3,000 ms to `b`'s first frame inside it, and so on.
        let d = dataset(vec![episode(
            0,
            vec![stream("a", "c", None, &a), stream("b", "c", None, &b)],
        )]);
        let f = temporal::Gaps::default().run(&d);
        let a_gap = f
            .iter()
            .any(|x| x.code == "TEMPORAL.GAP" && x.message.contains("stream `a`"));
        assert_eq!(a_gap, !paused, "inside {inside:?}: {f:#?}");
    }

    // Alone, a stream's silence is that stream's gap: nothing else was recording to say otherwise.
    let alone = dataset(vec![episode(0, vec![stream("b", "c", None, &b)])]);
    let f = temporal::Gaps::default().run(&alone);
    assert!(
        f.iter().all(|x| x.code != "TEMPORAL.RECORDING_PAUSED"),
        "{f:#?}"
    );
    assert_eq!(
        f.iter().filter(|x| x.code == "TEMPORAL.GAP").count(),
        1,
        "{f:#?}"
    );
}

#[test]
fn jitter_flags_an_irregular_timeline() {
    // Intervals alternate 40 ms / 160 ms: mean 100 ms, std 60 ms → cv 0.6, above the 0.5 default.
    // The mean rate is a clean 10 Hz, so RATE would not fire — jitter is the distinct signal.
    let ts = [
        0i64,
        40_000_000,
        200_000_000,
        240_000_000,
        400_000_000,
        440_000_000,
        600_000_000,
        640_000_000,
        800_000_000,
        840_000_000,
        1_000_000_000,
    ];
    let d = dataset(vec![episode(0, vec![stream("s", "c", Some(10.0), &ts)])]);
    // The mean rate is within tolerance, so rate-conformance stays quiet.
    assert!(temporal::RateConformance::default().run(&d).is_empty());
    let f = temporal::Jitter::default().run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "TEMPORAL.JITTER");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(f[0].message.contains("cv"));
}

#[test]
fn regular_timeline_has_no_jitter() {
    // 11 evenly-spaced frames at 100 ms → cv 0 → clean.
    let ts: Vec<i64> = (0..11).map(|i| i * 100_000_000).collect();
    let d = dataset(vec![episode(0, vec![stream("s", "c", Some(10.0), &ts)])]);
    assert!(temporal::Jitter::default().run(&d).is_empty());
}

#[test]
fn jitter_needs_enough_intervals_to_be_meaningful() {
    // Only 5 frames (4 intervals), even wildly irregular, is too small a sample to judge → skipped.
    let ts = [0i64, 10_000_000, 500_000_000, 510_000_000, 1_000_000_000];
    let d = dataset(vec![episode(0, vec![stream("s", "c", None, &ts)])]);
    assert!(temporal::Jitter::default().run(&d).is_empty());
}

#[test]
fn clock_skew_flags_streams_that_drift_apart() {
    // Both sample at 100 Hz: the camera spans 1000 ms, the robot 1200 ms => 200 ms drift, well beyond
    // the 50 ms default plus the 10 ms sampling quantum.
    let dense = |span_ns: i64| -> Vec<i64> {
        (0..=(span_ns / 10_000_000))
            .map(|i| i * 10_000_000)
            .collect()
    };
    let cam = stream("cam", "camera", None, &dense(1_000_000_000));
    let robot = stream("robot", "robot", None, &dense(1_200_000_000));
    let d = dataset(vec![episode(0, vec![cam, robot])]);
    let f = temporal::ClockSkew::default().run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "TEMPORAL.CLOCK_SKEW");
    assert_eq!(f[0].severity, Severity::Error);
    assert!(f[0].message.contains("drift"));
    assert!(f[0].risk.contains("observations") || f[0].risk.contains("action"));
}

#[test]
fn clock_skew_within_tolerance_is_clean() {
    // spans differ by 20 ms, under the 50 ms default tolerance.
    let cam = stream("cam", "camera", None, &[0, 1_000_000_000]);
    let robot = stream("robot", "robot", None, &[0, 1_020_000_000]);
    let d = dataset(vec![episode(0, vec![cam, robot])]);
    assert!(temporal::ClockSkew::default().run(&d).is_empty());
}

#[test]
fn the_clock_skew_allowance_is_a_boundary_the_config_promises() {
    // The headline check, and its threshold was unpinned: a mutation sweep flipping `>` to `>=`
    // left the suite green, so `clock_skew_ns` could have been silently tightened to fail a pair of
    // streams that sit exactly on the tolerance a user configured.
    //
    // The allowance is the configured tolerance widened by the larger sampling period, because two
    // synchronized streams sampling one window differ in span by up to that quantum. Both streams
    // here run at 100 Hz, so the quantum is exactly 10 ms and the allowance is exactly 60 ms at the
    // 50 ms default. Spans are whole 10 ms ticks, so 60 ms is landed on rather than approached.
    let dense = |span_ns: i64| -> Vec<i64> {
        (0..=(span_ns / 10_000_000))
            .map(|i| i * 10_000_000)
            .collect()
    };
    let pair = |robot_span: i64| {
        dataset(vec![episode(
            0,
            vec![
                stream("cam", "camera", None, &dense(1_000_000_000)),
                stream("robot", "robot", None, &dense(robot_span)),
            ],
        )])
    };
    assert!(
        temporal::ClockSkew::default()
            .run(&pair(1_060_000_000))
            .is_empty(),
        "a 60 ms drift is within a 60 ms allowance"
    );
    assert_eq!(
        temporal::ClockSkew::default()
            .run(&pair(1_070_000_000))
            .len(),
        1,
        "one tick past it, the clocks have drifted"
    );
}

#[test]
fn the_gap_threshold_is_a_multiple_of_the_cadence_not_a_number_near_it() {
    // `TEMPORAL.GAP` fires when an interval exceeds `expected × gap_factor`, so an interval of
    // exactly that product is the largest one the configured factor permits. Unpinned: the sweep's
    // `>` → `>=` mutation survived, and a user's `gap_factor` could have been silently tightened by
    // one cadence tick. Reachable exactly, because both the cadence and the interval are whole
    // nanoseconds.
    //
    // Ten frames at 10 ms, then one interval of exactly 3 × 10 ms at the default factor of 3.
    let with_gap = |gap_ns: i64| {
        let mut ts: Vec<i64> = (0..10).map(|i| i * 10_000_000).collect();
        let last = *ts.last().unwrap();
        ts.push(last + gap_ns);
        for k in 1..6 {
            ts.push(last + gap_ns + k * 10_000_000);
        }
        dataset(vec![episode(0, vec![stream("s", "wall", None, &ts)])])
    };
    let gaps = |gap_ns: i64| {
        temporal::Gaps { gap_factor: 3.0 }
            .run(&with_gap(gap_ns))
            .len()
    };
    assert_eq!(gaps(30_000_000), 0, "exactly 3x the cadence is not a gap");
    assert_eq!(gaps(40_000_000), 1, "4x is");
}

#[test]
fn a_bus_with_no_cadence_is_one_abstention_not_a_gap_per_idle() {
    // A multiplexed CAN topic: bursts of frames a fraction of a millisecond apart, then an idle on
    // the bus cycle. Its median interval is a burst spacing, so every idle sat above three medians
    // and was reported as dropped frames — 42,460 warnings on one topic of a real rig log. The
    // intervals between idles are spread too (CV ~0.50, one in six off the median by more than half
    // a period), so there is no cadence to fall short of.
    let cycle_us = [200, 200, 300, 200, 500, 100, 2_000];
    let mut bus = vec![0i64];
    for _ in 0..100 {
        for us in cycle_us {
            bus.push(bus.last().unwrap() + us * 1_000);
        }
    }
    // A steady 10 ms sensor that stops for 430 ms: the silence is still a gap.
    let mut sensor: Vec<i64> = (0..50).map(|i| i * 10_000_000).collect();
    let resume = sensor.last().unwrap() + 430_000_000;
    sensor.extend((0..50).map(|i| resume + i * 10_000_000));
    let d = dataset(vec![episode(
        0,
        vec![
            stream("bus", "wall", None, &bus),
            stream("sensor", "wall", None, &sensor),
        ],
    )]);
    let f = temporal::Gaps::default().run(&d);
    let gaps: Vec<_> = f.iter().filter(|f| f.code == "TEMPORAL.GAP").collect();
    assert_eq!(gaps.len(), 1, "only the sensor's silence is a gap: {f:#?}");
    assert!(gaps[0].message.contains("`sensor`"));
    let unmeasured: Vec<_> = f
        .iter()
        .filter(|f| f.code == "TEMPORAL.UNMEASURED_CADENCE")
        .collect();
    assert_eq!(unmeasured.len(), 1, "{f:#?}");
    assert_eq!(unmeasured[0].severity, Severity::Info);
    assert!(unmeasured[0]
        .message
        .contains("`bus` (interval spread 0.50, 83% on cadence)"));
    assert!(!unmeasured[0].message.contains("sensor"));

    // A declared rate is an intended cadence: against it, every idle is a real shortfall.
    let declared = dataset(vec![episode(
        0,
        vec![stream("bus", "wall", Some(5_000.0), &bus)],
    )]);
    let f = temporal::Gaps::default().run(&declared);
    assert_eq!(f.iter().filter(|f| f.code == "TEMPORAL.GAP").count(), 100);
    assert!(f.iter().all(|f| f.code != "TEMPORAL.UNMEASURED_CADENCE"));
}

#[test]
fn start_offset_flags_a_late_starting_stream_on_the_same_clock() {
    // Both on clock `wall`; the arm starts 200 ms after the camera — beyond the 50 ms default.
    let cam = stream("cam", "wall", None, &[0, 1_000_000_000]);
    let arm = stream("arm", "wall", None, &[200_000_000, 1_200_000_000]);
    let d = dataset(vec![episode(0, vec![cam, arm])]);
    let f = temporal::StartOffset::default().run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "TEMPORAL.START_OFFSET");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(f[0].message.contains("arm"));
}

#[test]
fn start_offset_ignores_streams_on_different_clocks() {
    // Same 200 ms start gap, but on different clocks → absolute times aren't comparable, so no
    // finding. (Cross-clock drift is CLOCK_SKEW's job, not this check's.)
    let cam = stream("cam", "cam_clock", None, &[0, 1_000_000_000]);
    let arm = stream("arm", "arm_clock", None, &[200_000_000, 1_200_000_000]);
    let d = dataset(vec![episode(0, vec![cam, arm])]);
    assert!(temporal::StartOffset::default().run(&d).is_empty());
}

#[test]
fn start_offset_within_tolerance_is_clean() {
    // 20 ms start gap on a shared clock, under the 50 ms default tolerance.
    let cam = stream("cam", "wall", None, &[0, 1_000_000_000]);
    let arm = stream("arm", "wall", None, &[20_000_000, 1_020_000_000]);
    let d = dataset(vec![episode(0, vec![cam, arm])]);
    assert!(temporal::StartOffset::default().run(&d).is_empty());
}

#[test]
fn end_offset_flags_an_early_ending_stream_on_the_same_clock() {
    // Both on clock `wall`, same start; the arm stops 200 ms before the camera — beyond the 50 ms
    // default. Same-start means CLOCK_SKEW would also catch it, but the check that owns a tail
    // misalignment is END_OFFSET.
    let cam = stream("cam", "wall", None, &[0, 1_200_000_000]);
    let arm = stream("arm", "wall", None, &[0, 1_000_000_000]);
    let d = dataset(vec![episode(0, vec![cam, arm])]);
    let f = temporal::EndOffset::default().run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "TEMPORAL.END_OFFSET");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(f[0].message.contains("arm"));
}

#[test]
fn end_offset_catches_a_tail_misalignment_start_and_skew_both_miss() {
    // The gap END_OFFSET exists to close: because end = start + duration, a stream can pass both
    // START_OFFSET (|Δstart| ≤ tol) and CLOCK_SKEW (|Δduration| ≤ tol) yet be misaligned at the tail
    // by up to 2·tol. cam spans [0, 1000ms]; arm spans [40ms, 1040ms]: Δstart = 40 ms (< 50),
    // Δduration = 0 (< 50), but Δend = 40 ms... push it past tolerance with a 60 ms tail gap while
    // keeping start and duration within tolerance.
    let cam = stream("cam", "wall", None, &[0, 1_000_000_000]);
    // arm starts 40 ms late (under tol) and runs 20 ms longer (duration drift 20 ms, under tol), so
    // it ends 60 ms after cam — over the 50 ms tolerance.
    let arm = stream("arm", "wall", None, &[40_000_000, 1_060_000_000]);
    let d = dataset(vec![episode(0, vec![cam, arm])]);
    assert!(
        temporal::StartOffset::default().run(&d).is_empty(),
        "start offset (40 ms) is within tolerance"
    );
    assert!(
        temporal::ClockSkew::default().run(&d).is_empty(),
        "duration drift (20 ms) is within tolerance"
    );
    let f = temporal::EndOffset::default().run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "TEMPORAL.END_OFFSET");
}

#[test]
fn end_offset_ignores_streams_on_different_clocks() {
    // Same 200 ms end gap, but on different clocks → absolute times aren't comparable, so no finding.
    let cam = stream("cam", "cam_clock", None, &[0, 1_200_000_000]);
    let arm = stream("arm", "arm_clock", None, &[0, 1_000_000_000]);
    let d = dataset(vec![episode(0, vec![cam, arm])]);
    assert!(temporal::EndOffset::default().run(&d).is_empty());
}

#[test]
fn end_offset_within_tolerance_is_clean() {
    // 20 ms end gap on a shared clock, under the 50 ms default tolerance.
    let cam = stream("cam", "wall", None, &[0, 1_020_000_000]);
    let arm = stream("arm", "wall", None, &[0, 1_000_000_000]);
    let d = dataset(vec![episode(0, vec![cam, arm])]);
    assert!(temporal::EndOffset::default().run(&d).is_empty());
}

#[test]
fn temporal_checks_do_not_overflow_on_extreme_timestamps() {
    // Corrupt timestamps spanning the full i64 range must not overflow the interval/span math
    // (which would panic in debug builds). Veridex's whole job is surviving bad data. The
    // subtractions saturate, so the checks simply run and report rather than crashing.
    let cam = stream("cam", "camera", Some(30.0), &[i64::MIN, i64::MAX]);
    let robot = stream("robot", "robot", Some(30.0), &[i64::MIN, 0]);
    let d = dataset(vec![episode(0, vec![cam, robot])]);

    // None of these should panic; each returns a (possibly empty) finding list.
    let _ = temporal::RateConformance::default().run(&d);
    let _ = temporal::Gaps::default().run(&d);
    let _ = temporal::ClockSkew::default().run(&d);
    let _ = temporal::StartOffset::default().run(&d);
    let _ = temporal::EndOffset::default().run(&d);
    // A stream with no declared rate exercises the median-interval path (also saturating).
    let no_rate = dataset(vec![episode(
        0,
        vec![stream("s", "c", None, &[i64::MIN, 0, i64::MAX])],
    )]);
    let _ = temporal::Gaps::default().run(&no_rate);

    // The duration-outlier check spans episodes: give four episodes declared boundaries covering the
    // full i64 range so `Episode::duration_ns` takes the `end - start` path on extreme values. It
    // must saturate, not panic.
    let mut extreme = dataset(vec![
        episode(0, vec![stream("s", "c", None, &[0, 1])]),
        episode(1, vec![stream("s", "c", None, &[0, 1])]),
        episode(2, vec![stream("s", "c", None, &[0, 1])]),
        episode(3, vec![stream("s", "c", None, &[0, 1])]),
    ]);
    for (i, ep) in extreme.episodes.iter_mut().enumerate() {
        ep.start_ts = Some(i64::MIN);
        ep.end_ts = Some(if i == 0 { 0 } else { i64::MAX });
    }
    let _ = temporal::EpisodeDuration::default().run(&extreme);
}

// ---- provenance completeness ----

fn dataset_with_provenance(elements: Vec<ProvenanceElement>) -> Dataset {
    let mut d = dataset(vec![episode(0, vec![stream("s", "c", None, &[0, 1])])]);
    d.provenance = vec![Provenance {
        scope: ProvenanceScope::Dataset,
        elements,
    }];
    d
}

fn el(key: &str, value: Option<&str>, class: ProvenanceClass) -> ProvenanceElement {
    ProvenanceElement {
        key: key.into(),
        value: value.map(|v| v.into()),
        class,
    }
}

#[test]
fn missing_license_and_sensor_are_surfaced() {
    // No provenance at all: every expected element is missing.
    let d = dataset(vec![episode(0, vec![stream("s", "c", None, &[0, 1])])]);
    let f = provenance::ProvenanceCompleteness.run(&d);
    let codes: Vec<&str> = f.iter().map(|x| x.code.as_str()).collect();
    assert!(codes.contains(&"PROVENANCE.MISSING_LICENSE"));
    assert!(codes.contains(&"PROVENANCE.MISSING_SENSOR"));
    // License absence is a warning; sensor absence is info.
    let lic = f
        .iter()
        .find(|x| x.code == "PROVENANCE.MISSING_LICENSE")
        .unwrap();
    assert_eq!(lic.severity, Severity::Warning);
}

#[test]
fn present_known_element_is_not_reported_missing() {
    let d = dataset_with_provenance(vec![el(
        "license",
        Some("apache-2.0"),
        ProvenanceClass::Known,
    )]);
    let f = provenance::ProvenanceCompleteness.run(&d);
    assert!(f.iter().all(|x| x.code != "PROVENANCE.MISSING_LICENSE"));
}

#[test]
fn unknown_class_still_counts_as_missing() {
    let d = dataset_with_provenance(vec![el("license", None, ProvenanceClass::Unknown)]);
    let f = provenance::ProvenanceCompleteness.run(&d);
    assert!(f.iter().any(|x| x.code == "PROVENANCE.MISSING_LICENSE"));
}

#[test]
fn placeholder_value_is_flagged_and_not_counted_as_present() {
    // A license "known" as the string "unknown" is present in form but empty in substance.
    let d = dataset_with_provenance(vec![el("license", Some("unknown"), ProvenanceClass::Known)]);
    let f = provenance::ProvenanceCompleteness.run(&d);
    let codes: Vec<&str> = f.iter().map(|x| x.code.as_str()).collect();
    // The placeholder is called out, and the element does not satisfy the presence check.
    assert!(codes.contains(&"PROVENANCE.PLACEHOLDER_VALUE"));
    assert!(codes.contains(&"PROVENANCE.MISSING_LICENSE"));
    let ph = f
        .iter()
        .find(|x| x.code == "PROVENANCE.PLACEHOLDER_VALUE")
        .unwrap();
    assert_eq!(ph.severity, Severity::Info);
}

#[test]
fn real_value_is_not_flagged_as_placeholder() {
    let d = dataset_with_provenance(vec![el(
        "license",
        Some("apache-2.0"),
        ProvenanceClass::Known,
    )]);
    let f = provenance::ProvenanceCompleteness.run(&d);
    assert!(f.iter().all(|x| x.code != "PROVENANCE.PLACEHOLDER_VALUE"));
}

/// `provenance.completeness` over a run that read frame payloads. `upstream` and `calibration` are
/// payload-derived, so the bare `run` deliberately abstains on them; the partiality of a per-episode
/// lineage is only reachable on a run that actually opened the payloads it lives in.
fn provenance_findings_after_full_read(d: &Dataset) -> Vec<veridex_core::check::Finding> {
    use veridex_core::check::{Check, CheckContext};
    provenance::ProvenanceCompleteness.run_in(
        d,
        &CheckContext {
            frames_read: true,
            attested_keys: Vec::new(),
            sampled: false,
        },
    )
}

/// A dataset of `episodes` episodes, with `upstream` recorded at episode scope for the first
/// `covered` of them.
fn dataset_with_episode_scoped_upstream(episodes: u64, covered: u64) -> Dataset {
    let mut d = dataset(
        (0..episodes)
            .map(|i| episode(i, vec![stream("s", "c", None, &[0, 1])]))
            .collect(),
    );
    d.provenance = (0..covered)
        .map(|i| Provenance {
            scope: ProvenanceScope::Episode(i),
            elements: vec![el(
                "upstream",
                Some(&format!("raw/session-{i}.bag")),
                ProvenanceClass::Known,
            )],
        })
        .collect();
    d
}

#[test]
fn lineage_on_one_episode_is_not_lineage_for_a_thousand() {
    // What an Open X-Embodiment conversion looks like when only part of the shards carried
    // `episode_metadata/file_path`. The element is *present*, so `PROVENANCE.MISSING_UPSTREAM` is
    // correctly silent — and the coverage percentage counts the strongest class found anywhere, so
    // the certificate reads `upstream: known` over 999 episodes with no origin at all. Nothing said
    // which was which.
    let d = dataset_with_episode_scoped_upstream(1000, 1);
    let f = provenance_findings_after_full_read(&d);
    let partial = f
        .iter()
        .find(|x| x.code == "PROVENANCE.PARTIAL")
        .unwrap_or_else(|| panic!("{f:?}"));
    assert_eq!(partial.severity, Severity::Info);
    assert!(
        partial.message.contains("`upstream`") && partial.message.contains("1 of 1000"),
        "{}",
        partial.message
    );
    assert!(
        f.iter().all(|x| x.code != "PROVENANCE.MISSING_UPSTREAM"),
        "it is present, so it is not missing — the two must never both fire: {f:?}"
    );
}

#[test]
fn an_attested_element_is_not_also_reported_partial() {
    // The precedent is exact: this report already said an element was both attested and missing,
    // and the remedy it printed was the one the reader had already followed. Signing for an element
    // is a claim about the *whole dataset* — that is what makes the trust score count it as covered
    // — so it settles the scope question the way a dataset-scoped record does. Reporting it partial
    // beside the attestation would have the same report say both again.
    use veridex_core::check::{Check, CheckContext};
    let d = dataset_with_episode_scoped_upstream(1000, 1);
    let context = CheckContext {
        frames_read: true,
        attested_keys: vec!["upstream".to_string()],
        sampled: false,
    };
    let f = provenance::ProvenanceCompleteness.run_in(&d, &context);
    assert!(f.iter().all(|x| x.code != "PROVENANCE.PARTIAL"), "{f:?}");
    // And without the attestation it is still reported — the silence is the signature's doing, not
    // the rule going quiet.
    assert!(provenance_findings_after_full_read(&d)
        .iter()
        .any(|x| x.code == "PROVENANCE.PARTIAL"));
}

#[test]
fn an_element_every_episode_records_is_not_partial() {
    let d = dataset_with_episode_scoped_upstream(4, 4);
    let f = provenance_findings_after_full_read(&d);
    assert!(f.iter().all(|x| x.code != "PROVENANCE.PARTIAL"), "{f:?}");
}

#[test]
fn a_dataset_scoped_element_covers_every_episode() {
    // A record at dataset scope speaks for the whole dataset by construction. Demanding a per-episode
    // record too would report every honest manifest-derived license as partial.
    let mut d = dataset_with_episode_scoped_upstream(1000, 0);
    d.provenance.push(Provenance {
        scope: ProvenanceScope::Dataset,
        elements: vec![el("license", Some("apache-2.0"), ProvenanceClass::Known)],
    });
    let f = provenance_findings_after_full_read(&d);
    assert!(f.iter().all(|x| x.code != "PROVENANCE.PARTIAL"), "{f:?}");
    assert!(f.iter().all(|x| x.code != "PROVENANCE.MISSING_LICENSE"));
}

#[test]
fn an_element_no_episode_records_is_missing_not_partial() {
    // Absent everywhere is the existing `MISSING_*` case, and must stay exactly one finding.
    let d = dataset_with_episode_scoped_upstream(4, 0);
    let f = provenance_findings_after_full_read(&d);
    assert!(f.iter().all(|x| x.code != "PROVENANCE.PARTIAL"), "{f:?}");
    assert!(f.iter().any(|x| x.code == "PROVENANCE.MISSING_UPSTREAM"));
}

#[test]
fn a_placeholder_on_one_episode_does_not_make_the_element_partially_present() {
    // A value of "unknown" is present in form and empty in substance, so it must not count as an
    // episode that carries the element — which would turn an absent element into a partial one and
    // silence `PROVENANCE.MISSING_UPSTREAM`.
    let mut d = dataset_with_episode_scoped_upstream(4, 1);
    d.provenance[0].elements[0].value = Some("n/a".into());
    let f = provenance_findings_after_full_read(&d);
    assert!(f.iter().all(|x| x.code != "PROVENANCE.PARTIAL"), "{f:?}");
    assert!(f.iter().any(|x| x.code == "PROVENANCE.MISSING_UPSTREAM"));
}

#[test]
fn internally_inconsistent_element_is_flagged() {
    // known but no value.
    let d = dataset_with_provenance(vec![el("license", None, ProvenanceClass::Known)]);
    let f = provenance::ProvenanceCompleteness.run(&d);
    assert!(f.iter().any(|x| x.code == "PROVENANCE.INCONSISTENT"));
}

#[test]
fn default_engine_runs_all_families_end_to_end() {
    // A dataset with a clock-skew problem should fail via the standard engine. Both streams sample at
    // 100 Hz, so the 500 ms drift is far larger than the sampling quantum a span comparison allows for.
    let dense = |span_ns: i64| -> Vec<i64> {
        (0..=(span_ns / 10_000_000))
            .map(|i| i * 10_000_000)
            .collect()
    };
    let cam = stream("cam", "camera", None, &dense(1_000_000_000));
    let robot = stream("robot", "robot", None, &dense(1_500_000_000));
    let d = dataset(vec![episode(0, vec![cam, robot])]);
    let engine = veridex_core::checks::default_engine().expect("standard checks have unique ids");
    let hash = veridex_core::content_hash(&d);
    let verdict = engine.run(&d, hash, &veridex_core::RunConfig::default());
    assert_eq!(verdict.status, veridex_core::Status::Fail);
    assert!(verdict
        .findings
        .iter()
        .any(|f| f.code == "TEMPORAL.CLOCK_SKEW"));
    assert_eq!(verdict.executed_checks.len(), 56);
}

#[test]
fn dataset_level_stat_checks_fire_once_regardless_of_episode_count() {
    // Regression guard for the dataset-level-stats duplication class: several checks read
    // dataset-level data (stored/recomputed stats) attached to every episode's copy of a stream, and
    // must report per stream, not per episode. The bug this guards produced findings at *different*
    // episode locations (ep0/s, ep1/s, …), so a (code, location) check would miss it — the real
    // invariant is that these codes' finding counts don't scale with episode count. (RangeSanity once
    // emitted DEGENERATE once per episode.)
    let mk = || {
        // A degenerate stored stat (DEGENERATE) plus a stored range the recompute escapes
        // (STATS_STALE), both dataset-level and repeated across every episode.
        let mut s = stream_with_stats("s", stats(0.0, 0.0, 0.0, 0.0));
        s.observed_stats = Some(stats(-1.0, 1.0, 0.0, 0.5));
        s
    };
    let run = |episode_count: u64| {
        let episodes: Vec<_> = (0..episode_count).map(|i| episode(i, vec![mk()])).collect();
        let d = dataset(episodes);
        let engine =
            veridex_core::checks::default_engine().expect("standard checks have unique ids");
        let hash = veridex_core::content_hash(&d);
        engine.run(&d, hash, &veridex_core::RunConfig::default())
    };

    // The dataset-level statistical codes must each fire exactly the same number of times whether the
    // dataset has 1 episode or 5 — their count is per stream, not per episode.
    let dataset_level_codes = [
        "STATISTICAL.DEGENERATE",
        "STATISTICAL.STATS_STALE",
        "STATISTICAL.NON_FINITE",
        "STATISTICAL.RANGE_INVERTED",
        "STATISTICAL.SATURATED",
        "STATISTICAL.OUTLIER",
        "STATISTICAL.NON_FINITE_OBSERVED",
    ];
    let count = |v: &veridex_core::Verdict, code: &str| {
        v.findings.iter().filter(|f| f.code == code).count()
    };
    let one = run(1);
    let five = run(5);
    for code in dataset_level_codes {
        assert_eq!(
            count(&one, code),
            count(&five, code),
            "`{code}` count must not scale with episode count (dataset-level stat)"
        );
    }
    // Sanity: at least one dataset-level check actually fired (else the guard proves nothing).
    assert!(count(&five, "STATISTICAL.DEGENERATE") >= 1);
}

#[test]
fn catalog_lists_every_standard_check_with_metadata() {
    let engine = veridex_core::checks::default_engine().expect("standard checks have unique ids");
    let catalog = engine.catalog();
    // One entry per registered check, in registration order.
    assert_eq!(catalog.len(), engine.check_ids().len());
    assert_eq!(
        catalog.iter().map(|c| c.id).collect::<Vec<_>>(),
        engine.check_ids()
    );
    // The new shape-consistency check is present with the expected metadata.
    let shape = catalog
        .iter()
        .find(|c| c.id == "structural.shape-consistency")
        .expect("shape-consistency is in the catalog");
    assert_eq!(shape.category, veridex_core::Category::Structural);
    assert_eq!(shape.default_severity, Severity::Error);
    assert!(!shape.title.is_empty());
}

// ---- statistical ----

fn stream_with_stats(name: &str, stats: veridex_core::cdm::StreamStats) -> Stream {
    let mut s = stream(name, "c", None, &[0, 1]);
    s.stats = Some(stats);
    s
}

fn stats(min: f64, max: f64, mean: f64, std: f64) -> veridex_core::cdm::StreamStats {
    veridex_core::cdm::StreamStats {
        min,
        max,
        mean,
        std,
    }
}

#[test]
fn inverted_stat_range_is_an_error() {
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats("s", stats(5.0, 1.0, 3.0, 1.0))],
    )]);
    let f = statistical::RangeSanity.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STATISTICAL.RANGE_INVERTED");
    assert_eq!(f[0].severity, Severity::Error);
}

#[test]
fn non_finite_stats_are_an_error() {
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats("s", stats(0.0, f64::NAN, 0.0, 1.0))],
    )]);
    let f = statistical::RangeSanity.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STATISTICAL.NON_FINITE");
}

#[test]
fn mean_outside_range_is_an_error() {
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats("s", stats(0.0, 10.0, 12.0, 1.0))],
    )]);
    let f = statistical::RangeSanity.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STATISTICAL.MEAN_OUT_OF_RANGE");
    assert_eq!(f[0].severity, Severity::Error);
}

#[test]
fn mean_one_ulp_outside_the_range_is_tolerated() {
    // A source's independently-rounded mean can land a hair past a bound on a near-constant stream.
    // That's honest rounding, not corrupt stats — the check must not raise a hard error on it.
    let m = 0.1_f64;
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats("s", stats(m, m, m + f64::EPSILON, 0.0))],
    )]);
    let mean_findings: Vec<_> = statistical::RangeSanity
        .run(&d)
        .into_iter()
        .filter(|f| f.code == "STATISTICAL.MEAN_OUT_OF_RANGE")
        .collect();
    assert!(
        mean_findings.is_empty(),
        "a one-ULP rounding overshoot must not trip MEAN_OUT_OF_RANGE"
    );
}

#[test]
fn std_exceeding_popoviciu_bound_is_an_error() {
    // For values in [0, 10] the std cannot exceed (10-0)/2 = 5; a stored std of 8 is impossible.
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats("s", stats(0.0, 10.0, 5.0, 8.0))],
    )]);
    let f = statistical::RangeSanity.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STATISTICAL.STD_IMPLAUSIBLE");
    assert_eq!(f[0].severity, Severity::Error);
}

#[test]
fn std_at_the_popoviciu_bound_is_accepted() {
    // std exactly (max-min)/2 is the extremal two-point distribution — valid, no finding.
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats("s", stats(0.0, 10.0, 5.0, 5.0))],
    )]);
    let f = statistical::RangeSanity.run(&d);
    assert!(f.is_empty());
}

#[test]
fn constant_stream_is_a_degenerate_warning() {
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats("s", stats(2.0, 2.0, 2.0, 0.0))],
    )]);
    let f = statistical::RangeSanity.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STATISTICAL.DEGENERATE");
    assert_eq!(f[0].severity, Severity::Warning);
}

#[test]
fn range_sanity_reports_dataset_level_stats_once_not_per_episode() {
    // Stored stats are dataset-level, attached to every episode's copy of the stream. A corrupt or
    // degenerate stored stat must produce one finding, not one per episode (the same dedup the other
    // stored-stats checks apply).
    let mk = || stream_with_stats("s", stats(2.0, 2.0, 2.0, 0.0)); // constant → DEGENERATE
    let d = dataset(vec![
        episode(0, vec![mk()]),
        episode(1, vec![mk()]),
        episode(2, vec![mk()]),
    ]);
    let f = statistical::RangeSanity.run(&d);
    assert_eq!(
        f.len(),
        1,
        "one finding for the dataset-level stat, not one per episode"
    );
    assert_eq!(f[0].code, "STATISTICAL.DEGENERATE");
}

#[test]
fn healthy_stats_produce_no_findings() {
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats("s", stats(-1.0, 1.0, 0.0, 0.5))],
    )]);
    assert!(statistical::RangeSanity.run(&d).is_empty());
}

#[test]
fn stats_outside_declared_dtype_range_is_an_error() {
    // A uint8 stream cannot hold 300; stored max 300 means the dtype or the stats are wrong.
    let mut s = stream_with_stats("img", stats(0.0, 300.0, 128.0, 40.0));
    s.dtype = Some("uint8".into());
    let f = statistical::RangeSanity.run(&dataset(vec![episode(0, vec![s])]));
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STATISTICAL.DTYPE_RANGE");
    assert_eq!(f[0].severity, Severity::Error);
}

#[test]
fn stats_within_declared_dtype_range_are_clean() {
    // uint8 stats within [0, 255] are fine.
    let mut s = stream_with_stats("img", stats(0.0, 255.0, 128.0, 40.0));
    s.dtype = Some("uint8".into());
    assert!(statistical::RangeSanity
        .run(&dataset(vec![episode(0, vec![s])]))
        .is_empty());

    // A float dtype has no integer bound to exceed, so nothing fires even for large values.
    let mut f32s = stream_with_stats("state", stats(-1000.0, 1000.0, 0.0, 100.0));
    f32s.dtype = Some("float32".into());
    assert!(statistical::RangeSanity
        .run(&dataset(vec![episode(0, vec![f32s])]))
        .is_empty());
}

/// A stream carrying a recomputed [`Saturation`] summary (as the LeRobot adapter would populate it).
fn stream_with_saturation(
    name: &str,
    sample_count: u64,
    at_min: u64,
    at_max: u64,
    min: f64,
    max: f64,
) -> Stream {
    let mut s = stream(name, "c", None, &[0, 1]);
    s.observed_saturation = Some(veridex_core::cdm::Saturation {
        sample_count,
        at_min,
        at_max,
        min,
        max,
        dim: 0,
    });
    s
}

#[test]
fn the_saturation_knobs_are_boundaries_a_user_configured() {
    // Both `saturation_fraction` and `saturation_min_samples` were unpinned: a mutation sweep
    // flipping `<` to `<=` at each gate left the suite green, so a stream sitting exactly on the
    // fraction a user configured, or carrying exactly the minimum sample count they set, could have
    // been silently dropped from the check they turned it on for. Both land exactly — one is a count
    // of whole samples, the other a ratio of two of them.
    let check = statistical::Saturation {
        min_fraction: 0.5,
        min_samples: 20,
    };
    let judged = |sample_count: u64, at_max: u64| {
        check
            .run(&dataset(vec![episode(
                0,
                vec![stream_with_saturation(
                    "state",
                    sample_count,
                    0,
                    at_max,
                    -1.0,
                    1.0,
                )],
            )]))
            .len()
    };

    // Exactly the minimum sample count is enough to judge, and exactly the fraction is saturated.
    assert_eq!(judged(20, 10), 1, "20 samples, exactly half at the rail");
    // One sample short of the minimum is not judged at all, however pinned it looks.
    assert_eq!(
        judged(19, 19),
        0,
        "below the sample floor, nothing is claimed"
    );
    // ...and just under the fraction is not saturation.
    assert_eq!(judged(100, 49), 0, "49% is under a 50% threshold");
    assert_eq!(judged(100, 50), 1, "50% is not");
}

#[test]
fn stream_pinned_at_its_max_is_saturated() {
    // 70 of 100 samples sit exactly at the max rail → saturated.
    let d = dataset(vec![episode(
        0,
        vec![stream_with_saturation("gripper", 100, 2, 70, 0.0, 1.0)],
    )]);
    let f = statistical::Saturation::default().run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STATISTICAL.SATURATED");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(f[0].message.contains("maximum"));
}

#[test]
fn saturation_names_a_multi_dimension_but_not_a_scalar() {
    // dim 0 (scalar): no "dimension" qualifier, to avoid noise.
    let d0 = dataset(vec![episode(
        0,
        vec![stream_with_saturation("gripper", 100, 2, 70, 0.0, 1.0)],
    )]);
    let f0 = statistical::Saturation::default().run(&d0);
    assert_eq!(f0.len(), 1);
    assert!(!f0[0].message.contains("dimension"));

    // dim 6 (a joint of a multi-DoF feature): the finding names it.
    let mut s = stream_with_saturation("action", 100, 2, 70, 0.0, 1.0);
    if let Some(sat) = s.observed_saturation.as_mut() {
        sat.dim = 6;
    }
    let d6 = dataset(vec![episode(0, vec![s])]);
    let f6 = statistical::Saturation::default().run(&d6);
    assert_eq!(f6.len(), 1);
    assert!(f6[0].message.contains("dimension 6"));
}

#[test]
fn stream_pinned_at_its_min_reports_the_minimum() {
    let d = dataset(vec![episode(
        0,
        vec![stream_with_saturation("actuator", 100, 80, 1, -1.0, 1.0)],
    )]);
    let f = statistical::Saturation::default().run(&d);
    assert_eq!(f.len(), 1);
    assert!(f[0].message.contains("minimum"));
}

#[test]
fn lightly_touched_limit_is_not_saturated() {
    // Only 10% of samples at the rail — normal contact, not saturation.
    let d = dataset(vec![episode(
        0,
        vec![stream_with_saturation("state", 100, 3, 10, 0.0, 5.0)],
    )]);
    assert!(statistical::Saturation::default().run(&d).is_empty());
}

#[test]
fn constant_stream_is_left_to_degenerate() {
    // min == max: every sample pins both ends, but that's DEGENERATE's job, not saturation.
    let d = dataset(vec![episode(
        0,
        vec![stream_with_saturation("const", 100, 100, 100, 2.0, 2.0)],
    )]);
    assert!(statistical::Saturation::default().run(&d).is_empty());
}

#[test]
fn too_few_samples_to_judge_saturation() {
    // Below min_samples the fraction says little, so the check abstains even at 100% pinned.
    let d = dataset(vec![episode(
        0,
        vec![stream_with_saturation("short", 5, 0, 5, 0.0, 1.0)],
    )]);
    assert!(statistical::Saturation::default().run(&d).is_empty());
}

#[test]
fn saturation_is_reported_once_per_stream_not_per_episode() {
    // The adapter attaches the same dataset-level summary to every episode's copy of the stream;
    // the check must report it once, not once per episode.
    let d = dataset(vec![
        episode(
            0,
            vec![stream_with_saturation("gripper", 100, 0, 90, 0.0, 1.0)],
        ),
        episode(
            1,
            vec![stream_with_saturation("gripper", 100, 0, 90, 0.0, 1.0)],
        ),
    ]);
    let f = statistical::Saturation::default().run(&d);
    assert_eq!(f.len(), 1);
}

/// A stream carrying a recomputed non-finite count (as the LeRobot adapter would populate it).
fn stream_with_non_finite(name: &str, count: u64) -> Stream {
    let mut s = stream(name, "c", None, &[0, 1]);
    s.observed_non_finite = Some(count);
    s
}

#[test]
fn non_finite_values_in_the_data_are_an_error() {
    let d = dataset(vec![episode(0, vec![stream_with_non_finite("state", 3)])]);
    let f = statistical::NonFiniteObserved.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STATISTICAL.NON_FINITE_OBSERVED");
    assert_eq!(f[0].severity, Severity::Error);
    assert!(f[0].message.contains('3'));
}

#[test]
fn clean_data_and_unread_values_do_not_flag_non_finite() {
    // Some(0): values were read and all finite. None: values were never read (e.g. MCAP).
    let clean = stream_with_non_finite("a", 0);
    let mut unread = stream("b", "c", None, &[0, 1]);
    unread.observed_non_finite = None;
    let d = dataset(vec![episode(0, vec![clean, unread])]);
    assert!(statistical::NonFiniteObserved.run(&d).is_empty());
}

#[test]
fn non_finite_is_reported_once_per_stream_not_per_episode() {
    // The count is dataset-level, attached to every episode's copy of the stream.
    let d = dataset(vec![
        episode(0, vec![stream_with_non_finite("state", 2)]),
        episode(1, vec![stream_with_non_finite("state", 2)]),
    ]);
    let f = statistical::NonFiniteObserved.run(&d);
    assert_eq!(f.len(), 1);
}

#[test]
fn stale_stats_on_dataset_level_stats_are_reported_once_not_per_episode() {
    // Stored + recomputed stats are dataset-level, attached to every episode's copy of the stream.
    // A stored range that doesn't bound the data must produce one STATS_STALE, not one per episode.
    let mk = || {
        let mut s = stream_with_stats("state", stats(0.0, 3.0, 1.5, 1.0));
        s.observed_stats = Some(stats(0.0, 5.0, 2.0, 1.0)); // real max 5 exceeds stored 3
        s
    };
    let d = dataset(vec![
        episode(0, vec![mk()]),
        episode(1, vec![mk()]),
        episode(2, vec![mk()]),
    ]);
    let f = statistical::StoredVsObserved.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STATISTICAL.STATS_STALE");
}

#[test]
fn a_lone_extreme_far_from_the_mean_is_an_outlier() {
    // Bulk near 0 (tiny std), one spike at 100 → max is 100σ from mean → OUTLIER.
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats("state", stats(0.0, 100.0, 0.0, 1.0))],
    )]);
    let f = statistical::ExtremeOutlier::default().run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STATISTICAL.OUTLIER");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(f[0].message.contains("maximum"));
}

#[test]
fn outlier_on_dataset_level_stats_is_reported_once_not_per_episode() {
    // Stored/recomputed stats are dataset-level, attached to every episode's copy of the stream.
    // The check must report the outlier once, not once per episode.
    let d = dataset(vec![
        episode(
            0,
            vec![stream_with_stats("state", stats(0.0, 100.0, 0.0, 1.0))],
        ),
        episode(
            1,
            vec![stream_with_stats("state", stats(0.0, 100.0, 0.0, 1.0))],
        ),
        episode(
            2,
            vec![stream_with_stats("state", stats(0.0, 100.0, 0.0, 1.0))],
        ),
    ]);
    let f = statistical::ExtremeOutlier::default().run(&d);
    assert_eq!(f.len(), 1);
}

#[test]
fn a_low_spike_reports_the_minimum() {
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats("state", stats(-100.0, 1.0, 0.0, 1.0))],
    )]);
    let f = statistical::ExtremeOutlier::default().run(&d);
    assert_eq!(f.len(), 1);
    assert!(f[0].message.contains("minimum"));
}

#[test]
fn a_wide_but_normal_distribution_is_not_an_outlier() {
    // Extremes only ~2σ out — a broad distribution, not a spike.
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats("state", stats(-2.0, 2.0, 0.0, 1.0))],
    )]);
    assert!(statistical::ExtremeOutlier::default().run(&d).is_empty());
}

#[test]
fn extreme_outlier_leaves_corrupt_and_degenerate_stats_to_range_sanity() {
    // std == 0 (degenerate): no z-scale, so this check abstains (DEGENERATE owns it).
    let degenerate = dataset(vec![episode(
        0,
        vec![stream_with_stats("c", stats(5.0, 5.0, 5.0, 0.0))],
    )]);
    assert!(statistical::ExtremeOutlier::default()
        .run(&degenerate)
        .is_empty());
    // Non-finite stats: RangeSanity's error, skipped here.
    let corrupt = dataset(vec![episode(
        0,
        vec![stream_with_stats("c", stats(0.0, f64::NAN, 0.0, 1.0))],
    )]);
    assert!(statistical::ExtremeOutlier::default()
        .run(&corrupt)
        .is_empty());
}

// ---- semantic ----

/// An episode carrying a specific task string.
fn episode_with_task(index: u64, task: Option<&str>) -> Episode {
    let mut ep = episode(index, vec![stream("s", "c", None, &[0, 1])]);
    ep.task = task.map(Into::into);
    ep
}

/// An episode over frames ts 0..10 carrying the given language labels.
fn episode_with_labels(index: u64, labels: Vec<Label>) -> Episode {
    let mut ep = episode(index, vec![stream("s", "c", None, &[0, 5, 10])]);
    ep.labels = labels;
    ep
}

fn lang(value: &str, ts: Option<i64>) -> Label {
    Label {
        key: "language".into(),
        value: value.into(),
        ts,
    }
}

#[test]
fn a_language_annotation_outside_the_episode_span_is_unaligned() {
    // Frames span [0, 10]; an annotation at ts 50 references a moment the episode never recorded.
    let d = dataset(vec![episode_with_labels(0, vec![lang("push", Some(50))])]);
    let f = semantic::AnnotationIntegrity.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "SEMANTIC.ANNOTATION_UNALIGNED");
    assert_eq!(f[0].severity, Severity::Error);
}

#[test]
fn an_annotation_on_a_recorded_frame_outside_narrow_declared_bounds_is_aligned() {
    // The episode declares a window [0, 5] that is narrower than its recorded frames (ts 0..10).
    // An annotation at ts 8 lands on a genuinely recorded moment, so it must NOT be flagged
    // unaligned just because the declared bounds under-report the episode's real extent.
    let mut ep = episode_with_labels(0, vec![lang("grasp", Some(8))]);
    ep.start_ts = Some(0);
    ep.end_ts = Some(5);
    let d = dataset(vec![ep]);
    assert!(semantic::AnnotationIntegrity.run(&d).is_empty());
}

#[test]
fn an_aligned_annotation_is_clean() {
    let d = dataset(vec![episode_with_labels(
        0,
        vec![lang("push the block", Some(5))],
    )]);
    assert!(semantic::AnnotationIntegrity.run(&d).is_empty());
}

#[test]
fn conflicting_annotations_at_one_timestamp_are_flagged() {
    let d = dataset(vec![episode_with_labels(
        0,
        vec![lang("push", Some(5)), lang("pull", Some(5))],
    )]);
    let f = semantic::AnnotationIntegrity.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "SEMANTIC.ANNOTATION_CONFLICT");
    assert_eq!(f[0].severity, Severity::Warning);
}

#[test]
fn identical_annotations_at_one_timestamp_do_not_conflict() {
    let d = dataset(vec![episode_with_labels(
        0,
        vec![lang("push", Some(5)), lang("push", Some(5))],
    )]);
    assert!(semantic::AnnotationIntegrity.run(&d).is_empty());
}

#[test]
fn an_empty_language_annotation_is_flagged() {
    let d = dataset(vec![episode_with_labels(0, vec![lang("   ", Some(5))])]);
    let f = semantic::AnnotationIntegrity.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "SEMANTIC.EMPTY_ANNOTATION");
}

#[test]
fn non_language_labels_are_ignored_by_the_annotation_check() {
    // A `success` label out of span is not a language annotation → not this check's concern.
    let d = dataset(vec![episode_with_labels(
        0,
        vec![Label {
            key: "success".into(),
            value: "true".into(),
            ts: Some(999),
        }],
    )]);
    let f = semantic::AnnotationIntegrity.run(&d);
    assert!(
        f.iter().all(|x| x.code != "SEMANTIC.ANNOTATION_UNALIGNED"),
        "{f:?}"
    );
    // What it *does* say is that it judged nothing: a non-language label leaves the three
    // annotation rules with no annotation, and silence there is indistinguishable from three rules
    // that ran over real annotations and found them sound.
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "SEMANTIC.NO_ANNOTATIONS");
    assert_eq!(f[0].severity, Severity::Info);
}

#[test]
fn empty_task_string_is_flagged() {
    let d = dataset(vec![episode_with_task(0, Some("   "))]);
    let f = semantic::TaskQuality.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "SEMANTIC.EMPTY_TASK");
    assert_eq!(f[0].severity, Severity::Warning);
}

#[test]
fn placeholder_task_is_low_information() {
    let d = dataset(vec![episode_with_task(0, Some("Hold"))]);
    let f = semantic::TaskQuality.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "SEMANTIC.PLACEHOLDER_TASK");
    assert_eq!(f[0].severity, Severity::Info);
}

#[test]
fn stream_keys_colliding_by_case_are_ambiguous() {
    let d = dataset(vec![episode(
        0,
        vec![
            stream("observation.images.top", "c", None, &[0, 1]),
            stream("observation.images.Top", "c", None, &[0, 1]),
        ],
    )]);
    let f = semantic::StreamKeyClarity.run(&d);
    // Both members of the colliding group are reported.
    assert_eq!(f.len(), 2);
    assert!(f.iter().all(|x| x.code == "SEMANTIC.AMBIGUOUS_STREAM_KEY"));
    assert!(f.iter().all(|x| x.severity == Severity::Warning));
}

#[test]
fn distinct_stream_keys_are_not_flagged() {
    let d = dataset(vec![episode(
        0,
        vec![
            stream("observation.images.top", "c", None, &[0, 1]),
            stream("observation.images.wrist", "c", None, &[0, 1]),
        ],
    )]);
    assert!(semantic::StreamKeyClarity.run(&d).is_empty());
}

#[test]
fn exact_duplicate_stream_key_is_an_error_not_a_broken_ambiguity() {
    // Two streams with the identical name in one episode violate the CDM's uniqueness invariant.
    // This must be a single, well-formed DUPLICATE_STREAM_KEY error — not the malformed
    // "ambiguous with " (empty list) that the case/whitespace path would otherwise produce.
    let d = dataset(vec![episode(
        0,
        vec![
            stream("cam", "c", None, &[0, 1]),
            stream("cam", "c", None, &[0, 1]),
        ],
    )]);
    let f = semantic::StreamKeyClarity.run(&d);
    assert_eq!(
        f.len(),
        1,
        "one finding per duplicated name, not per occurrence"
    );
    assert_eq!(f[0].code, "SEMANTIC.DUPLICATE_STREAM_KEY");
    assert_eq!(f[0].severity, Severity::Error);
    assert!(f[0].message.contains("appears 2 times"));
    // The ambiguity path must not fire for an exact duplicate (no empty "ambiguous with" clause).
    assert!(f.iter().all(|x| x.code != "SEMANTIC.AMBIGUOUS_STREAM_KEY"));
}

#[test]
fn a_metadata_only_run_is_not_a_dataset_that_carries_no_instructions() {
    // The abstention's cause matters, and this one had it wrong. The task is resolved from the
    // *data* on the formats that have one — a LeRobot episode's from its `task_index` column, an
    // RLDS episode's from a per-step language feature — so under `--metadata-only` no dataset
    // resolves a task, and `SEMANTIC.NO_TASKS` fired on datasets whose instructions are all present
    // and well written. Caught on the demo's own `video` fixture, which reads "no episode in this
    // dataset carries one" under the flag and reports nothing at all on a full run: the finding was
    // describing the request, not the recording. `COVERAGE.METADATA_ONLY` already states the run's
    // shape.
    use veridex_core::check::CheckContext;
    let d = dataset(vec![episode_with_task(0, None)]);
    let metadata_only = CheckContext {
        frames_read: false,
        ..Default::default()
    };
    let full = CheckContext {
        frames_read: true,
        ..Default::default()
    };
    assert!(semantic::TaskQuality.run_in(&d, &metadata_only).is_empty());
    assert_eq!(semantic::TaskQuality.run_in(&d, &full).len(), 1);

    // The annotation half is data too — a LeRobot mid-episode task change is read from the rows.
    let no_labels = dataset(vec![episode_with_labels(0, vec![])]);
    assert!(semantic::AnnotationIntegrity
        .run_in(&no_labels, &metadata_only)
        .is_empty());
    assert_eq!(
        semantic::AnnotationIntegrity
            .run_in(&no_labels, &full)
            .len(),
        1
    );
}

#[test]
fn meaningful_and_absent_tasks_are_not_flagged() {
    // A real instruction is clean.
    let good = dataset(vec![episode_with_task(0, Some("pick up the red cube"))]);
    assert!(semantic::TaskQuality.run(&good).is_empty());
    // An unresolved (None) task is deliberately not *flagged* — it means "unknown", not "empty", and
    // a fault finding over it would fire on every format that has no task concept.
    let absent = dataset(vec![episode_with_task(0, None)]);
    let f = semantic::TaskQuality.run(&absent);
    assert!(
        f.iter()
            .all(|x| x.code != "SEMANTIC.EMPTY_TASK" && x.code != "SEMANTIC.PLACEHOLDER_TASK"),
        "{f:?}"
    );
    // But it is disclosed. Not flagging it and not mentioning it are different things, and the
    // second is what made a dataset with no instructions at all read exactly like one whose
    // instructions were judged and found good.
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "SEMANTIC.NO_TASKS");
    assert_eq!(f[0].severity, Severity::Info);
    assert!(
        f[0].message
            .contains("no episode in this dataset carries one"),
        "{}",
        f[0].message
    );
}

// ---- documentation drift guard ----

/// The README's own picture of the engine must name every check family the engine runs.
///
/// It named three of seven. The flowchart read "structural · temporal · provenance checks" and the
/// sequence diagram said the same, so the front page of the project understated its own catalog by
/// four families — including `autonomy`, which is most of what a rig log is checked for. Prose that
/// summarizes a list drifts the moment the list grows, and nothing was watching: the `docs/checks.md`
/// guards below cover the catalog page and not the page most readers see first.
#[test]
fn the_readme_names_every_check_family_the_engine_runs() {
    let readme = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../README.md"))
        .expect("README.md is readable");
    let engine = veridex_core::checks::default_engine().expect("standard checks have unique ids");
    let families: std::collections::BTreeSet<&str> =
        engine.catalog().iter().map(|c| c.category.tag()).collect();
    assert!(!families.is_empty(), "the catalog has categories");

    // The flowchart node, which is the picture a reader forms of what the engine does.
    let engine_node = readme
        .lines()
        .find(|l| l.contains("Validation engine"))
        .expect("the README's flowchart names the validation engine");
    for family in &families {
        assert!(
            engine_node.to_ascii_lowercase().contains(*family),
            "the README's engine node does not name the `{family}` family:\n  {engine_node}"
        );
    }

    // ...and the count the status table commits to. The sensor-rig row used to enumerate finding
    // codes and had silently fallen four rules behind the catalog; it is a summary now, and a
    // summary that counts is only useful while the count is right. Words rather than digits,
    // because that is how the row reads.
    let autonomy = engine
        .catalog()
        .iter()
        .filter(|c| c.category == veridex_core::Category::Autonomy)
        .count();
    let spelled = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
        "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen",
    ];
    let claim = format!(
        "{} checks over an autonomy rig",
        spelled.get(autonomy).copied().unwrap_or("?")
    );
    let row = readme
        .lines()
        .find(|l| l.contains("**Sensor-rig checks**"))
        .expect("the README's status table has a sensor-rig row");
    assert!(
        row.to_ascii_lowercase().contains(&claim),
        "the README's sensor-rig row should read `{claim}`:\n  {row}"
    );
}

#[test]
fn every_registered_check_is_documented_in_docs_checks_md() {
    // docs/checks.md is the user-facing catalog reference; guard it against silently drifting when a
    // check is added. Path is relative to this crate's manifest (repo-root/docs/checks.md).
    let doc = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/checks.md"))
        .expect("docs/checks.md is readable");
    let engine = veridex_core::checks::default_engine().expect("standard checks have unique ids");
    for id in engine.check_ids() {
        assert!(
            doc.contains(id),
            "check `{id}` is registered but missing from docs/checks.md"
        );
    }
    // Every finding code a check declares must also appear in the catalog page — so a newly emitted
    // code can't ship undocumented.
    for c in engine.catalog() {
        for code in c.finding_codes {
            assert!(
                doc.contains(code),
                "finding code `{code}` (check `{}`) is missing from docs/checks.md",
                c.id
            );
        }
    }
}

#[test]
fn docs_checks_md_lists_no_unknown_finding_codes() {
    // The reverse guard: every `FAMILY.CODE`-shaped token in docs/checks.md must be a code some
    // registered check actually emits, so a stale row for a renamed/removed code can't linger.
    let doc = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/checks.md"))
        .expect("docs/checks.md is readable");
    let engine = veridex_core::checks::default_engine().expect("standard checks have unique ids");
    let registered: std::collections::HashSet<&str> = engine
        .catalog()
        .into_iter()
        .flat_map(|c| c.finding_codes.iter().copied())
        .collect();

    // A finding code looks like FAMILY.CODE — uppercase family, '.', then uppercase/underscore.
    // The one namespace the docs may name that no registered check emits: the **example pack** in
    // the check-pack sections of `README.md` and `docs/checks.md`. The plugin surface's whole point
    // is codes the catalog does not have, so a snippet showing one cannot satisfy this guard — and
    // writing the example with a non-code-shaped string would make it a worse example. Exempted by
    // one narrow prefix rather than by pattern, so a *catalog* code with a typo in it is still
    // caught, and `tests/variant_docs.rs`-style vacuity is impossible: the assertion below requires
    // the example to actually appear.
    const EXAMPLE_PACK_PREFIX: &str = "MYLAB.";
    let is_finding_code = |s: &str| -> bool {
        if s.starts_with(EXAMPLE_PACK_PREFIX) {
            return false;
        }
        match s.split_once('.') {
            Some((family, code)) => {
                !family.is_empty()
                    && family.chars().all(|c| c.is_ascii_uppercase())
                    && !code.is_empty()
                    && code.chars().all(|c| c.is_ascii_uppercase() || c == '_')
            }
            None => false,
        }
    };

    // The engine's own coverage disclosure. Not emitted by a registered check — coverage is a
    // property of the ingest, which no check can read from the CDM — so it is documented without
    // appearing in the catalog. Named explicitly here rather than pattern-matched away, so a typo in
    // either the docs or the engine is still caught.
    let engine_emitted: std::collections::BTreeSet<&str> = [
        "COVERAGE.SAMPLE",
        "COVERAGE.METADATA_ONLY",
        // Source the adapter declined to read. Also a property of the ingest, and the one the
        // `coverage` field cannot express: a `Coverage::Full` ingest read everything it was
        // *willing* to read, which is not everything the dataset declared.
        "COVERAGE.SOURCE_UNREAD",
        // A run that was stopped partway, and one that validated a saved CDM rather than a
        // dataset. Both are properties of the run itself — how far it got, and what its input was —
        // which no check can read from the CDM.
        "COVERAGE.CANCELLED",
        "COVERAGE.CACHED_CDM",
        // The scope disclosure, emitted by the engine for the same reason: whether the catalog was
        // narrowed is a property of the run's configuration, which no check can read from the CDM.
        "SCOPE.NARROWED",
        // A check that crashed. Emitted as a SARIF rule id by the reporter, so no registered check
        // declares it either.
        "VERIDEX.CHECK_ERRORED",
        // A profile's readiness verdict, synthesized as a SARIF result for the same reason a
        // crashed check is: results are the only channel a code-scanning system reads.
        "VERIDEX.PROFILE_NOT_READY",
        // The redaction disclosure. Attached at render time by `--redact`, not by a check: what a
        // report may quote is a property of who will read it, which nothing in the CDM knows.
        "REPORT.REDACTED",
        // A producer attestation applied to the run, and any value in it that contradicts the data.
        // Emitted by the engine for the same reason coverage is: whether someone signed for a
        // provenance element is a property of the run's inputs, not of the CDM.
        "PROVENANCE.ATTESTED",
        "PROVENANCE.ATTESTATION_CONFLICT",
    ]
    .into();

    // Forward direction, which did not exist: this list was consulted *only* to excuse a code the
    // docs mention that no check emits. Nothing required an engine-emitted code to be documented at
    // all, so `COVERAGE.*` and `SCOPE.NARROWED` were documented by luck and `VERIDEX.CHECK_ERRORED`
    // — which SARIF hands to code scanning with a `helpUri` pointing at this very page — was not
    // documented and nothing noticed.
    for code in &engine_emitted {
        assert!(
            doc.contains(&format!("`{code}`")),
            "the engine can emit `{code}`, but docs/checks.md does not document it"
        );
    }

    // The same set, held against the table `veridex explain` reads. Two hand-written lists of the
    // codes no check owns is one too many: this one carries the reason each is outside the catalog,
    // that one carries the sentence a reader gets — and a code in one and not the other is either a
    // code the docs guard ignores or a code `explain` cannot answer.
    let in_table: std::collections::BTreeSet<&str> = veridex_core::engine::ENGINE_EMITTED_CODES
        .iter()
        .map(|(code, _, _)| *code)
        .collect();
    assert_eq!(
        engine_emitted, in_table,
        "the engine-emitted codes this guard knows and the ones `explain` can answer must be the \
         same set"
    );

    // Backtick-delimited spans are the odd-indexed pieces when splitting on '`'.
    for token in doc.split('`').skip(1).step_by(2) {
        if is_finding_code(token) {
            assert!(
                registered.contains(token) || engine_emitted.contains(token),
                "docs/checks.md lists `{token}`, which no registered check emits"
            );
        }
    }

    // Every *other* page too. The guard covered `docs/checks.md` alone, and it is not the only page
    // that names finding codes: the README's headline list, the format walkthroughs, the quickstart
    // and the profile reference all quote them, all as the thing a reader should expect to see. A
    // renamed code would leave those pages pointing at something that can never fire, and only the
    // catalog page would have said so.
    //
    // Here a code is looked for unquoted as well, because these pages paste real terminal output,
    // where a code appears bare: `  [error] AUTONOMY.RIG_SYNC  episode 0`.
    let root = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
    let mut pages: Vec<std::path::PathBuf> = vec![root.join("README.md")];
    for entry in std::fs::read_dir(root.join("docs")).expect("docs/ is readable") {
        let path = entry.expect("a directory entry").path();
        if path.extension().is_some_and(|e| e == "md") {
            pages.push(path);
        }
    }
    pages.sort();
    let mut checked = 0usize;
    for page in &pages {
        let text = std::fs::read_to_string(page).expect("the page is readable");
        let name = page.file_name().unwrap().to_string_lossy();
        for token in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '_')) {
            if !is_finding_code(token) {
                continue;
            }
            checked += 1;
            assert!(
                registered.contains(token) || engine_emitted.contains(token),
                "{name} names `{token}`, which no registered check emits"
            );
        }
    }
    // The exemption is not dead: the example pack is documented on both pages, and if it ever stops
    // being, the exemption should go with it rather than sit here excusing a namespace nobody uses.
    for page in ["README.md", "docs/checks.md"] {
        let text = std::fs::read_to_string(root.join(page)).expect("the page is readable");
        assert!(
            text.contains(EXAMPLE_PACK_PREFIX),
            "{page} no longer shows the example check-pack, so the `{EXAMPLE_PACK_PREFIX}` \
             exemption above has nothing to excuse and should be removed"
        );
    }
    assert!(
        checked > 100,
        "the sweep must actually find codes to check: {checked}"
    );
}

#[test]
fn the_engines_coverage_codes_are_the_ones_it_actually_emits() {
    // The pair above is hand-maintained, so it is pinned to the engine's real output: a renamed
    // code would otherwise be waved through the catalog gate by a stale exemption.
    let d = dataset(vec![episode(0, vec![stream("a", "c", None, &[0, 1])])]);
    let hash = veridex_core::content_hash(&d);
    let engine = veridex_core::checks::default_engine().unwrap();
    let config = veridex_core::RunConfig::default();

    for (coverage, expected) in [
        (
            veridex_core::CoverageNote::Sample {
                request: "first 1 episode(s) by index".into(),
                episodes_ingested: 1,
            },
            "COVERAGE.SAMPLE",
        ),
        (
            veridex_core::CoverageNote::MetadataOnly {
                episodes_declared: 1,
            },
            "COVERAGE.METADATA_ONLY",
        ),
    ] {
        let v = engine.run_over(&d, hash, &config, coverage);
        assert!(
            v.findings.iter().any(|f| f.code == expected),
            "expected {expected}, got {:?}",
            v.findings.iter().map(|f| &f.code).collect::<Vec<_>>()
        );
    }
    // And a full run says nothing about coverage at all.
    let full = engine.run(&d, hash, &config);
    assert!(!full
        .findings
        .iter()
        .any(|f| f.code.starts_with("COVERAGE.")));
}

#[test]
fn every_check_declares_at_least_one_unique_finding_code() {
    // Each check must own a non-empty, globally-unique set of finding codes; a code belongs to
    // exactly one check so findings trace back unambiguously.
    let engine = veridex_core::checks::default_engine().expect("standard checks have unique ids");
    let mut seen = std::collections::HashSet::new();
    for c in engine.catalog() {
        assert!(
            !c.finding_codes.is_empty(),
            "check `{}` declares no finding codes",
            c.id
        );
        for code in c.finding_codes {
            assert!(
                seen.insert(*code),
                "finding code `{code}` is declared by more than one check"
            );
        }
    }
}

#[test]
fn canonicalizing_order_makes_the_verdict_order_independent() {
    // The content hash is order-independent (episodes sort by index, streams by name). After
    // `canonicalize_order`, the verdict and its `result_content_hash` must be too: two datasets that
    // differ only in episode/stream `Vec` order produce byte-identical verdicts. Uses a shape
    // mismatch across episodes — an order-sensitive check (its "baseline" was first-seen) — as the probe.
    let build = |episodes: Vec<Episode>| {
        let mut d = dataset(episodes);
        d.canonicalize_order();
        d
    };
    let ep0 = episode(
        0,
        vec![
            shaped("action", Some("float32"), Some(vec![6]), &[0]),
            shaped("observation.state", Some("float32"), Some(vec![6]), &[0]),
        ],
    );
    let ep1 = episode(
        1,
        vec![
            shaped("observation.state", Some("float32"), Some(vec![7]), &[0]),
            shaped("action", Some("float32"), Some(vec![6]), &[0]),
        ],
    );
    // Same content, opposite episode order and opposite stream order within an episode.
    let a = build(vec![ep0.clone(), ep1.clone()]);
    let b = build(vec![ep1, ep0]);

    let engine = veridex_core::checks::default_engine().unwrap();
    let cfg = veridex_core::RunConfig::default();
    let va = engine.run(&a, veridex_core::content_hash(&a), &cfg);
    let vb = engine.run(&b, veridex_core::content_hash(&b), &cfg);

    assert_eq!(
        va.result_content_hash, vb.result_content_hash,
        "canonicalized order must yield identical verdict hashes"
    );
    assert_eq!(
        veridex_core::render_json(&va, None),
        veridex_core::render_json(&vb, None),
        "canonicalized order must yield byte-identical report JSON"
    );
}

#[test]
fn non_finite_tolerances_are_sanitized_to_defaults() {
    // A direct library caller can build a Tolerances with a non-finite field; that would serialize to
    // JSON `null` (breaking certificate round-trip) and silently disable the guarding check. The
    // sanitizer replaces it with the finite default.
    let dirty = veridex_core::engine::Tolerances {
        rate_deviation: f64::NAN,
        gap_factor: f64::INFINITY,
        ..veridex_core::engine::Tolerances::default()
    };
    let clean = dirty.finite_or_default();
    let d = veridex_core::engine::Tolerances::default();
    assert_eq!(clean.rate_deviation, d.rate_deviation);
    assert_eq!(clean.gap_factor, d.gap_factor);
    assert!(clean.rate_deviation.is_finite() && clean.gap_factor.is_finite());
}

// ---- temporal: the cross-stream checks had nothing to compare ----

#[test]
fn a_dataset_where_nothing_could_be_compared_says_so() {
    // `CLOCK_SKEW`, `START_OFFSET` and `END_OFFSET` are the three checks that answer whether a
    // dataset's sensors are aligned, and all three need two streams on one clock. Given fewer they
    // report nothing — which is the same silence a perfectly synchronized dataset produces, and it
    // reaches the certificate's list of executed checks looking exactly like that.
    //
    // The sharp case is a ROS bag holding only latched topics: a transform tree and a robot
    // description, each published once. No sensor data at all, and it scored `data 100` with not one
    // temporal finding.
    let mut tf = stream("/tf_static", "bag", None, &[0]);
    tf.latched = Some(true);
    let mut desc = stream("/robot_description", "bag", None, &[0]);
    desc.latched = Some(true);
    let f = temporal::ClockMeasurability.run(&dataset(vec![episode(0, vec![tf, desc])]));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "TEMPORAL.UNCOMPARED_STREAMS");
    assert_eq!(f[0].severity, Severity::Info);
    assert!(f[0].message.contains("1 of 1 episode"), "{}", f[0].message);
}

#[test]
fn two_comparable_streams_are_enough_to_stay_quiet() {
    let ep = episode(
        0,
        vec![
            stream("a", "bag", None, &[0, 1_000_000, 2_000_000]),
            stream("b", "bag", None, &[0, 1_000_000, 2_000_000]),
        ],
    );
    assert!(temporal::ClockMeasurability
        .run(&dataset(vec![ep]))
        .is_empty());
}

#[test]
fn a_step_index_dataset_is_not_told_twice() {
    // An episode with no measured time at all is already covered, in full, by
    // `TEMPORAL.UNMEASURED_CLOCK`. Saying it twice is noise on every RLDS dataset — and the
    // suppression is deliberately narrower than that finding's precondition, so nothing goes
    // unreported: `UNMEASURED_CLOCK` fires for *any* step-index stream, so an episode with none
    // measured always reaches it.
    let mut a = stream("a", "step", None, &[0, 1, 2]);
    a.clock_kind = ClockKind::StepIndex;
    let f = temporal::ClockMeasurability.run(&dataset(vec![episode(0, vec![a])]));
    let codes: Vec<&str> = f.iter().map(|x| x.code.as_str()).collect();
    assert_eq!(codes, vec!["TEMPORAL.UNMEASURED_CLOCK"], "{f:?}");
}

#[test]
fn an_episode_mixing_measured_and_step_index_streams_gets_both_disclosures() {
    // The boundary the suppression above must not overshoot: one measured stream (too few to
    // compare) beside a step-index one. Both facts are true and both are reported.
    let measured = stream("measured", "wall", None, &[0, 1_000_000, 2_000_000]);
    let mut indexed = stream("indexed", "step", None, &[0, 1, 2]);
    indexed.clock_kind = ClockKind::StepIndex;
    let f = temporal::ClockMeasurability.run(&dataset(vec![episode(0, vec![measured, indexed])]));
    let mut codes: Vec<&str> = f.iter().map(|x| x.code.as_str()).collect();
    codes.sort_unstable();
    assert_eq!(
        codes,
        vec!["TEMPORAL.UNCOMPARED_STREAMS", "TEMPORAL.UNMEASURED_CLOCK"],
        "{f:?}"
    );
}

// ---- autonomy: rig-wide sync ----

/// A rig-sensor stream of a given modality spanning `span_ns` from t=0.
/// A rig sensor sampling at 100 Hz across `span_ns`. The cadence matters: a span comparison cannot
/// resolve drift smaller than a stream's own sampling period, so a two-frame stream spanning a second
/// is a 1 Hz sensor whose span is meaningless to a 50 ms tolerance (see `temporal::sampling_period_ns`).
fn rig_stream(name: &str, modality: Modality, span_ns: i64) -> Stream {
    const STEP_NS: i64 = 10_000_000; // 100 Hz
    let ts: Vec<i64> = (0..=(span_ns / STEP_NS)).map(|i| i * STEP_NS).collect();
    let mut s = stream(name, "rig", None, &ts);
    s.modality = modality;
    s
}

#[test]
fn a_sensor_silent_mid_run_is_a_gap_even_when_every_rig_check_passes() {
    // The per-tick alignment follow-up (every sensor present in each window) was set aside on the
    // claim that `TEMPORAL.GAP` already reports a sensor going silent mid-run. Built rather than
    // asserted: a LiDAR that stops for 0.4 s in a 10 s, 100 Hz drive keeps its start, its end and its
    // span — so the sync and offset checks cannot see it. `AUTONOMY.SEQUENCE_COMPLETE` rightly
    // abstains (a sensor that stopped and an on-change signal that idled leave the same timestamps),
    // and building this found that its abstention gave a false cause: "a cadence too irregular", of
    // a perfectly steady sensor. It now names the silence and points at the gap, which must fire.
    const STEP_NS: i64 = 10_000_000;
    let silent = 4_000_000_000..4_400_000_000;
    let lidar_ts: Vec<i64> = (0..=1_000)
        .map(|i| i * STEP_NS)
        .filter(|t| !silent.contains(t))
        .collect();
    let mut lidar = stream("lidar", "rig", None, &lidar_ts);
    lidar.modality = Modality::PointCloud;
    let d = dataset(vec![episode(
        0,
        vec![
            lidar,
            rig_stream("gnss", Modality::Gnss, 10_000_000_000),
            rig_stream("imu", Modality::Imu, 10_000_000_000),
        ],
    )]);
    let engine = veridex_core::checks::default_engine().unwrap();
    let verdict = engine.run(
        &d,
        veridex_core::content_hash(&d),
        &veridex_core::RunConfig::default(),
    );
    let codes: Vec<&str> = verdict.findings.iter().map(|f| f.code.as_str()).collect();
    for silent_check in [
        "AUTONOMY.RIG_SYNC",
        "AUTONOMY.SEQUENCE_COMPLETE",
        "TEMPORAL.START_OFFSET",
        "TEMPORAL.END_OFFSET",
    ] {
        assert!(
            !codes.contains(&silent_check),
            "{silent_check} in {codes:?}"
        );
    }
    let gap = verdict
        .findings
        .iter()
        .find(|f| f.code == "TEMPORAL.GAP")
        .unwrap_or_else(|| panic!("a 0.4 s silence must be reported: {codes:?}"));
    assert!(gap.message.contains("lidar"), "{}", gap.message);
    let abstention = verdict
        .findings
        .iter()
        .find(|f| f.code == "AUTONOMY.SEQUENCE_UNMEASURED")
        .expect("the drop count is abstained on, and says so");
    assert!(
        abstention
            .message
            .contains("lidar: 1 silence(s), longest 410.0 ms")
            && abstention
                .message
                .contains("`TEMPORAL.GAP` reports each one"),
        "{}",
        abstention.message
    );
    assert!(
        !abstention.message.contains("regular enough"),
        "a steady sensor is not irregular: {}",
        abstention.message
    );
}

#[test]
fn a_silence_is_exactly_what_the_gap_check_reports_and_no_more() {
    // The abstention names a sensor's silences and says `TEMPORAL.GAP` reports each one. GAP fires
    // on an interval *strictly* over three cadence periods, so an interval of exactly three is not a
    // silence — and it is still part of the cadence the regularity test judges. Both halves of that
    // partition are pinned here, because each comparison survived being flipped.
    const STEP_NS: i64 = 10_000_000;
    // Every tenth interval exactly three periods: CV 0.5, over the 0.40 gate, with nothing past 3x.
    let mut stutter = vec![0i64];
    for i in 1..=1_000 {
        let step = if i % 10 == 0 { 3 * STEP_NS } else { STEP_NS };
        stutter.push(stutter[stutter.len() - 1] + step);
    }
    // The same stutter, plus one real 0.41 s silence.
    let mut stutter_and_silence = stutter.clone();
    for t in stutter_and_silence.iter_mut().skip(500) {
        *t += 400_000_000;
    }
    // A steady cadence with one real silence and a few exact-3x intervals: the silence is counted,
    // the 3x intervals are not, and they are too sparse to make the rest irregular.
    let mut sparse_and_silence = vec![0i64];
    for i in 1..=1_000 {
        let step = if i % 100 == 0 { 3 * STEP_NS } else { STEP_NS };
        sparse_and_silence.push(sparse_and_silence[sparse_and_silence.len() - 1] + step);
    }
    for t in sparse_and_silence.iter_mut().skip(500) {
        *t += 400_000_000;
    }
    let sensor = |name: &str, ts: &[i64]| {
        let mut s = stream(name, "rig", None, ts);
        s.modality = Modality::PointCloud;
        s
    };
    let span = *stutter_and_silence.last().unwrap();
    let d = dataset(vec![episode(
        0,
        vec![
            sensor("stutter", &stutter),
            sensor("stutter_and_silence", &stutter_and_silence),
            sensor("sparse_and_silence", &sparse_and_silence),
            rig_stream("gnss", Modality::Gnss, span),
            rig_stream("imu", Modality::Imu, span),
        ],
    )]);
    let f = autonomy::SequenceComplete::default().run(&d);
    let abstention = f
        .iter()
        .find(|f| f.code == "AUTONOMY.SEQUENCE_UNMEASURED")
        .expect("both stuttering sensors are abstained on");
    // Neither is a steady cadence with silences: the stutter is the cadence's own irregularity, and
    // an exact-3x interval is no gap.
    assert!(
        abstention.message.contains(
            "regular enough to imply how many frames were due, so nothing here says \
                       whether they dropped any (stutter, stutter_and_silence)"
        ),
        "{}",
        abstention.message
    );
    // One silence, not one per exact-3x interval.
    assert!(
        abstention
            .message
            .contains("(sparse_and_silence: 1 silence(s), longest 430.0 ms)"),
        "{}",
        abstention.message
    );
}

#[test]
fn a_rig_with_a_drifting_sensor_is_flagged_once() {
    // Three AV-native rig sensors: LiDAR and GNSS span 1.0 s, the IMU only 0.7 s (0.3 s drift).
    let ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 700_000_000),
        ],
    );
    let f = autonomy::RigSync::default().run(&dataset(vec![ep]));
    assert_eq!(f.len(), 1, "one rig-wide finding, not pairwise");
    assert_eq!(f[0].code, "AUTONOMY.RIG_SYNC");
    assert_eq!(f[0].severity, Severity::Error);
    assert!(f[0].message.contains("imu"), "names the drifted sensor");
}

#[test]
fn a_startup_stagger_on_one_clock_is_named_as_a_late_start_not_drift() {
    // The first real rig log (a ROS 2 recording, one recorder clock) failed `RIG_SYNC` with "a
    // 2955 ms drift": CAN recorded from t=0 and the drivers came up 2.2–2.9 s later, all ending
    // together. On a single clock a span difference is nothing but the two edges — no rate drift is
    // measurable there, the capture clocks are `autonomy.sensor-clock`'s — so the finding stays,
    // but it must say what the edges show rather than claim a clock ran fast.
    let can: Vec<i64> = (0..=500).map(|i| i * 10_000_000).collect(); // 0..5 s
    let late: Vec<i64> = (290..=500).map(|i| i * 10_000_000).collect(); // 2.9..5 s
    let ep = episode(
        0,
        vec![
            rig_stream_ts("can", Modality::CanSignal, &can),
            rig_stream_ts("imu", Modality::Imu, &can),
            rig_stream_ts("lidar", Modality::PointCloud, &late),
        ],
    );
    let f = autonomy::RigSync::default().run(&dataset(vec![ep]));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.RIG_SYNC");
    assert_eq!(f[0].severity, Severity::Error);
    let m = &f[0].message;
    assert!(!m.contains("drift"), "a late start is not drift: {m}");
    assert!(
        m.contains("`lidar` starts 2900.0 ms after `imu`"),
        "names the late start and its size: {m}"
    );
    assert!(
        !m.contains("stops"),
        "the ends agree, so no tail is named: {m}"
    );
    assert!(f[0].remedy.to_lowercase().contains("trim"), "{f:?}");
}

#[test]
fn a_truncated_tail_on_one_clock_is_named_as_an_early_stop() {
    let ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 700_000_000),
        ],
    );
    let f = autonomy::RigSync::default().run(&dataset(vec![ep]));
    assert_eq!(f.len(), 1, "{f:?}");
    let m = &f[0].message;
    assert!(m.contains("`imu` stops 300.0 ms before `lidar`"), "{m}");
    assert!(!m.contains("starts"), "the starts agree: {m}");
    assert!(!m.contains("drift"), "{m}");
}

#[test]
fn a_span_difference_across_two_clocks_is_still_reported_as_drift() {
    // Across clocks no edge is comparable, so a duration difference is all there is to say — and
    // there it is the drift the check was written to find.
    let mut imu = rig_stream("imu", Modality::Imu, 700_000_000);
    imu.clock_id = "imu-clock".into();
    let ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            imu,
        ],
    );
    let f = autonomy::RigSync::default().run(&dataset(vec![ep]));
    assert_eq!(f.len(), 1, "{f:?}");
    assert!(f[0].message.contains("300.0 ms drift"), "{}", f[0].message);
}

/// A rig whose sensors cannot be *compared* is not a rig that was found synchronized.
///
/// One sensor published a single scan — a driver that came up and stopped — so only one stream has a
/// measurable span and there is no cross-sensor drift to measure. Before this said so, the check
/// emitted nothing, and `world-model-ready` reads "the check ran and found nothing" as a pass: the
/// rig certified against "rig sensors within a 20 ms cross-sensor span drift" on a comparison that
/// never happened.
#[test]
fn a_rig_with_only_one_measurable_sensor_says_it_compared_nothing() {
    // Three rig sensors, because fewer is not a rig at all (`RIG_SENSOR_THRESHOLD`) and this check
    // would skip the episode for that reason instead of the one under test.
    let mut dead_lidar = rig_stream("lidar", Modality::PointCloud, 1_000_000_000);
    dead_lidar.frames.truncate(1); // one scan, then silence: no span at all
    let mut dead_imu = rig_stream("imu", Modality::Imu, 1_000_000_000);
    dead_imu.frames.truncate(1);
    let ep = episode(
        0,
        vec![
            dead_lidar,
            dead_imu,
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
        ],
    );
    let f = autonomy::RigSync::default().run(&dataset(vec![ep]));
    assert_eq!(f.len(), 1, "{f:#?}");
    assert_eq!(f[0].code, "AUTONOMY.RIG_SYNC_UNCOMPARED");
    assert_eq!(f[0].severity, Severity::Info);
    // It is declared as an abstention, which is what carries it into the certificate and what makes
    // the readiness criterion refuse to pass on it.
    assert!(
        veridex_core::check::Check::abstention_codes(&autonomy::RigSync::default())
            .contains(&"AUTONOMY.RIG_SYNC_UNCOMPARED")
    );
}

/// The boundary the abstention promises, from the side that must stay silent.
///
/// "Fewer than two measurable spans" is the rule, so **exactly two** is the smallest rig this check
/// can compare — and it must compare it rather than abstain. A test that only ever shows three
/// sensors passes just as well with the comparison moved by one, which would turn the smallest real
/// rig into an unjudgeable one.
#[test]
fn exactly_two_measurable_sensors_are_compared_not_abstained_on() {
    let mut dead = rig_stream("imu", Modality::Imu, 1_000_000_000);
    dead.frames.truncate(1); // leaves lidar and gnss: exactly two measurable spans
    let ep = episode(
        0,
        vec![
            dead,
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
        ],
    );
    let f = autonomy::RigSync::default().run(&dataset(vec![ep]));
    assert!(
        !f.iter().any(|x| x.code == "AUTONOMY.RIG_SYNC_UNCOMPARED"),
        "two measurable spans are a comparison, not an abstention: {f:#?}"
    );
}

/// And the other direction: a rig that *was* compared says nothing about being uncompared.
#[test]
fn a_rig_that_could_be_compared_raises_no_abstention() {
    let ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
        ],
    );
    let f = autonomy::RigSync::default().run(&dataset(vec![ep]));
    assert!(
        !f.iter().any(|x| x.code == "AUTONOMY.RIG_SYNC_UNCOMPARED"),
        "{f:#?}"
    );
}

/// A metadata-only run has no frames *by request*, so nothing could be compared for a reason that is
/// about the run and not the rig. Saying "this rig could not be checked for drift" there would be a
/// claim about a recording nobody asked to read; `COVERAGE.*` already states what such a run skipped.
#[test]
fn a_metadata_only_run_raises_no_rig_sync_abstention() {
    let mut lidar = rig_stream("lidar", Modality::PointCloud, 1_000_000_000);
    let mut imu = rig_stream("imu", Modality::Imu, 1_000_000_000);
    let mut gnss = rig_stream("gnss", Modality::Gnss, 1_000_000_000);
    lidar.frames.clear();
    imu.frames.clear();
    gnss.frames.clear();
    let ep = episode(0, vec![lidar, imu, gnss]);
    let context = veridex_core::check::CheckContext {
        frames_read: false,
        attested_keys: Vec::new(),
        sampled: false,
    };
    let f = veridex_core::check::Check::run_in(
        &autonomy::RigSync::default(),
        &dataset(vec![ep]),
        &context,
    );
    assert!(f.is_empty(), "{f:#?}");
}

#[test]
fn the_rig_sync_allowance_is_a_boundary_the_profile_promises() {
    // `world-model-ready` attests "rig sensors within a 20 ms cross-sensor span drift", and the rule
    // is `spread > allowance` — so a spread of exactly the allowance is *within* it and passes.
    // Nothing pinned that: a mutation sweep flipping `>` to `>=` left the suite green, and the
    // tolerance could have been silently tightened to fail a rig that meets the criterion the
    // certificate names.
    //
    // The allowance is the configured tolerance widened by the slowest sensor's sampling period,
    // because a rig is multi-rate by construction and each span quantizes to its own period. Every
    // sensor here runs at 100 Hz, so the quantum is exactly 10 ms and the allowance is exactly
    // 60 ms at the default 50 ms tolerance. Spans are whole 10 ms ticks, so 60 ms is reachable
    // exactly rather than approached.
    let rig = |imu_span: i64| {
        dataset(vec![episode(
            0,
            vec![
                rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
                rig_stream("gnss", Modality::Gnss, 1_000_000_000),
                rig_stream("imu", Modality::Imu, imu_span),
            ],
        )])
    };
    assert!(
        autonomy::RigSync::default()
            .run(&rig(940_000_000))
            .is_empty(),
        "a 60 ms spread is within a 60 ms allowance"
    );
    assert_eq!(
        autonomy::RigSync::default().run(&rig(930_000_000)).len(),
        1,
        "one tick past it, the rig is out of sync"
    );
}

/// A rig sensor shifted whole by a constant latency: the same span, starting and ending later.
fn rig_stream_shifted(name: &str, modality: Modality, span_ns: i64, shift_ns: i64) -> Stream {
    const STEP_NS: i64 = 10_000_000; // 100 Hz
    let ts: Vec<i64> = (0..=(span_ns / STEP_NS))
        .map(|i| i * STEP_NS + shift_ns)
        .collect();
    let mut s = stream(name, "rig", None, &ts);
    s.modality = modality;
    s
}

#[test]
fn a_constant_sensor_latency_is_a_start_and_end_offset_not_a_sync_spread() {
    // A rig whose LiDAR is triggered a constant 200 ms after the rest is a known, ordinary rig
    // characteristic — and it is worth pinning which check says so, because the two answer different
    // questions and the docs described this case as the wrong one.
    //
    // `AUTONOMY.RIG_SYNC` compares *durations*, and a whole-stream shift does not change a duration,
    // so it is silent — correctly: nothing drifted. What is true is that the LiDAR starts and ends
    // later than its peers on the same clock, which is exactly `TEMPORAL.START_OFFSET` and its mirror
    // `TEMPORAL.END_OFFSET`. Anyone reading a rig report needs that boundary to hold.
    let ep = episode(
        0,
        vec![
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 1_000_000_000),
            rig_stream_shifted("lidar", Modality::PointCloud, 1_000_000_000, 200_000_000),
        ],
    );
    let d = dataset(vec![ep]);

    assert!(
        autonomy::RigSync::default().run(&d).is_empty(),
        "a constant latency shifts a sensor, it does not drift it: every span is still 1.0 s"
    );
    let starts = temporal::StartOffset::default().run(&d);
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].code, "TEMPORAL.START_OFFSET");
    assert!(starts[0].message.contains("lidar"), "{}", starts[0].message);
    let ends = temporal::EndOffset::default().run(&d);
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].code, "TEMPORAL.END_OFFSET");
}

/// The rig in [`a_constant_sensor_latency_is_a_start_and_end_offset_not_a_sync_spread`], with the
/// LiDAR shifted by `actual_ns`.
fn rig_with_late_lidar(actual_ns: i64) -> veridex_core::cdm::Dataset {
    dataset(vec![episode(
        0,
        vec![
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 1_000_000_000),
            rig_stream_shifted("lidar", Modality::PointCloud, 1_000_000_000, actual_ns),
        ],
    )])
}

fn declared(stream: &str, ms: i64) -> std::collections::BTreeMap<String, i64> {
    [(stream.to_string(), ms * 1_000_000)].into_iter().collect()
}

#[test]
fn a_declared_sensor_latency_is_netted_out_and_nothing_else_is() {
    // The follow-up the constant-latency test names: an operator who knows the LiDAR is triggered
    // 200 ms late can say so, and the edge checks stop reporting that 200 ms — and only that.
    let start = |d: &veridex_core::cdm::Dataset, table| {
        temporal::StartOffset {
            declared_ns: table,
            ..Default::default()
        }
        .run(d)
    };
    let end = |d: &veridex_core::cdm::Dataset, table| {
        temporal::EndOffset {
            declared_ns: table,
            ..Default::default()
        }
        .run(d)
    };

    // Exactly the declared latency: both edges are clean.
    let on_time = rig_with_late_lidar(200_000_000);
    assert!(start(&on_time, declared("lidar", 200)).is_empty());
    assert!(end(&on_time, declared("lidar", 200)).is_empty());

    // A further 300 ms the operator did not declare is still a finding, and the message says the
    // number is net of a claim rather than a raw measurement.
    let drifted = rig_with_late_lidar(500_000_000);
    let starts = start(&drifted, declared("lidar", 200));
    assert_eq!(starts.len(), 1, "{starts:?}");
    assert!(
        starts[0].message.contains("300.0 ms"),
        "{}",
        starts[0].message
    );
    assert!(
        starts[0]
            .message
            .contains("net of the declared offset (`lidar` 200.0 ms)"),
        "{}",
        starts[0].message
    );
    assert_eq!(end(&drifted, declared("lidar", 200)).len(), 1);

    // A declaration for a stream that is not the late one hides nothing.
    assert_eq!(start(&on_time, declared("imu", 200)).len(), 1);
    // Nor does one naming a stream the dataset does not carry.
    assert_eq!(start(&on_time, declared("camera", 200)).len(), 1);
}

#[test]
fn a_declared_offset_is_a_disclosed_narrowing_bound_into_the_result() {
    // The declaration makes a warning disappear on the operator's word, so it must be in the
    // effective config, in the result hash, and disclosed as `SCOPE.NARROWED` — which is what makes
    // `--min-score` and `certify` refuse it the way they refuse a loosened threshold.
    let run = |toml: &str| {
        let config = veridex_core::config::CheckConfig::from_toml(toml).expect("config parses");
        veridex_core::pipeline::check_ingested(
            veridex_core::Ingested {
                dataset: rig_with_late_lidar(200_000_000),
                report: veridex_core::adapter::IngestReport {
                    format_id: "test",
                    source_version: None,
                    coverage: veridex_core::adapter::Coverage::Full,
                    mapped_fields: vec![],
                    unmapped_fields: vec![],
                    unread_sources: vec![],
                    omitted_fields: vec![],
                },
            },
            &config.to_run_config(),
            None,
        )
        .verdict
    };
    let plain = run("");
    let declared_run = run("[stream_offsets_ms]\nlidar = 200\n");

    let codes = |v: &veridex_core::engine::Verdict| -> Vec<String> {
        v.findings.iter().map(|f| f.code.to_string()).collect()
    };
    assert!(codes(&plain).contains(&"TEMPORAL.START_OFFSET".to_string()));
    assert!(!codes(&plain).contains(&"SCOPE.NARROWED".to_string()));
    assert!(!codes(&declared_run).contains(&"TEMPORAL.START_OFFSET".to_string()));
    assert!(!codes(&declared_run).contains(&"TEMPORAL.END_OFFSET".to_string()));

    let scope = declared_run
        .findings
        .iter()
        .find(|f| f.code == "SCOPE.NARROWED")
        .expect("a declared offset is disclosed as a narrowing");
    assert!(
        scope
            .message
            .contains("stream offsets declared: lidar = 200 ms"),
        "{}",
        scope.message
    );
    assert!(declared_run.scope_narrowed());
    assert_eq!(
        declared_run.effective_config.stream_offsets_ns,
        declared("lidar", 200)
    );
    assert_ne!(
        declared_run.result_content_hash, plain.result_content_hash,
        "a run under a declared offset is a different result and says so"
    );
    // And a run that declares nothing serializes no such field, so existing hashes stand.
    assert!(!serde_json::to_string(&plain.effective_config)
        .unwrap()
        .contains("stream_offsets"));
}

#[test]
fn a_declared_offset_that_is_not_a_number_of_milliseconds_is_refused() {
    for bad in [
        "[stream_offsets_ms]\nlidar = nan\n",
        "[stream_offsets_ms]\nlidar = inf\n",
        "[stream_offsets_ms]\nlidar = 1e12\n",
        "[stream_offsets_ms]\n\"\" = 5\n",
        "[stream_offsets_ms]\nlidar = \"200ms\"\n",
    ] {
        assert!(
            veridex_core::config::CheckConfig::from_toml(bad).is_err(),
            "must be refused: {bad}"
        );
    }
    // Negative is a stream expected to run *earlier* than its peers, and is allowed.
    assert!(
        veridex_core::config::CheckConfig::from_toml("[stream_offsets_ms]\nlidar = -80\n").is_ok()
    );
}

#[test]
fn a_synced_rig_is_clean() {
    let ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 1_000_000_000),
        ],
    );
    assert!(autonomy::RigSync::default()
        .run(&dataset(vec![ep]))
        .is_empty());
}

#[test]
fn node_chatter_beside_a_rig_is_not_a_rig_sensor() {
    // Every `ros2 bag record -a` captures /rosout, /parameter_events and /diagnostics next to the
    // sensors. None of them observes the world, none keeps a sensor's cadence, and all three are
    // routinely short of the recording's window — a log line at 0.2 s and 0.35 s in a 1 s drive.
    //
    // Graded as rig sensors they made a perfectly synchronized rig FAIL: "rig sensors are out of
    // sync — `/rosout` spans 150.0 ms but `/imu/data` spans 1990.0 ms, a 1840.0 ms drift across 7
    // sensors". Error severity, on sound data, with a remedy (re-synchronize the rig) that sends
    // the reader after nothing. The check's own risk statement is about a sensor's observations
    // being mis-aligned from the other sensors; a log topic has no observations.
    let mut chatter = stream("/rosout", "rig", None, &[200_000_000, 350_000_000]);
    chatter.modality = Modality::ScalarState;
    let mut params = stream("/parameter_events", "rig", None, &[5_000_000, 900_000_000]);
    params.modality = Modality::Action;
    let ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 1_000_000_000),
            chatter,
            params,
        ],
    );
    assert!(
        autonomy::RigSync::default()
            .run(&dataset(vec![ep]))
            .is_empty(),
        "the rig is synchronized; the topics that are not sensors do not make it otherwise"
    );
}

#[test]
fn a_drifting_sensor_is_still_caught_beside_that_chatter() {
    // The guard above must narrow *who is compared*, not soften the comparison: the same rig with a
    // genuinely short IMU still fails, and still names the IMU.
    let mut chatter = stream("/rosout", "rig", None, &[200_000_000, 350_000_000]);
    chatter.modality = Modality::ScalarState;
    let ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 700_000_000),
            chatter,
        ],
    );
    let f = autonomy::RigSync::default().run(&dataset(vec![ep]));
    assert_eq!(f.len(), 1);
    assert!(f[0].message.contains("imu"), "{}", f[0].message);
    assert!(
        !f[0].message.contains("/rosout"),
        "the log topic is not one of the sensors compared: {}",
        f[0].message
    );
}

#[test]
fn a_camera_is_a_rig_sensor_for_sync_even_though_it_does_not_mark_a_rig() {
    // `Modality::is_rig_sensor` deliberately excludes Video, because a camera alone does not make a
    // dataset a rig — manipulation datasets have cameras. But once the episode *is* a rig, a camera
    // that dropped out early is exactly what this check is for, so the sync comparison must include
    // it.
    let ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 1_000_000_000),
            rig_stream("camera", Modality::Video, 600_000_000),
        ],
    );
    let f = autonomy::RigSync::default().run(&dataset(vec![ep]));
    assert_eq!(f.len(), 1);
    assert!(f[0].message.contains("camera"), "{}", f[0].message);
}

#[test]
fn too_few_rig_sensors_is_not_a_rig() {
    // Only two AV-native sensors — below the rig threshold, so the rig check abstains entirely
    // (the pairwise TEMPORAL.CLOCK_SKEW still covers this case).
    let ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 700_000_000),
        ],
    );
    assert!(autonomy::RigSync::default()
        .run(&dataset(vec![ep]))
        .is_empty());
}

#[test]
fn a_manipulation_dataset_is_never_a_rig() {
    // Video + scalar-state streams with a big duration drift: RigSync must abstain (not a rig), while
    // the pairwise ClockSkew still fires — manipulation behavior is unchanged.
    let ep = episode(
        0,
        vec![
            rig_stream("cam", Modality::Video, 1_000_000_000),
            rig_stream("state", Modality::ScalarState, 1_500_000_000),
            rig_stream("action", Modality::Action, 1_000_000_000),
        ],
    );
    let d = dataset(vec![ep]);
    assert!(autonomy::RigSync::default().run(&d).is_empty());
    assert!(
        temporal::ClockSkew::default()
            .run(&d)
            .iter()
            .any(|f| f.code == "TEMPORAL.CLOCK_SKEW"),
        "pairwise clock-skew still applies to a manipulation dataset"
    );
}

// ---- autonomy: sequence completeness ----

/// A rig-sensor stream of a given modality at explicit frame timestamps.
fn rig_stream_ts(name: &str, modality: Modality, ts: &[i64]) -> Stream {
    let mut s = stream(name, "rig", None, ts);
    s.modality = modality;
    s
}

#[test]
fn a_dropped_frame_sensor_is_flagged_incomplete() {
    // 20 nominal ticks at 100 ms (0..1900 ms). LiDAR and GNSS are complete; the IMU is missing 5 of
    // its 20 frames (25% drop), spread out so no single gap is huge and the median stays ~100 ms.
    let full: Vec<i64> = (0..20).map(|i| i * 100_000_000).collect();
    let dropped: Vec<i64> = full
        .iter()
        .enumerate()
        .filter(|(i, _)| ![3usize, 7, 11, 15, 17].contains(i))
        .map(|(_, t)| *t)
        .collect();
    let ep = episode(
        0,
        vec![
            rig_stream_ts("lidar", Modality::PointCloud, &full),
            rig_stream_ts("gnss", Modality::Gnss, &full),
            rig_stream_ts("imu", Modality::Imu, &dropped),
        ],
    );
    let f = autonomy::SequenceComplete::default().run(&dataset(vec![ep]));
    assert_eq!(f.len(), 1, "only the dropping sensor is flagged");
    assert_eq!(f[0].code, "AUTONOMY.SEQUENCE_COMPLETE");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(f[0].message.contains("imu"), "names the incomplete sensor");
}

#[test]
fn the_drop_fraction_threshold_is_a_boundary_the_wording_promises() {
    // `world-model-ready` attests "no rig sensor dropping more than 5% of its frames", and the rule
    // is `drop_fraction > max_drop_fraction` — so exactly 5% passes, which is what "more than" means.
    // Nothing pinned that: a mutation sweep flipping `>` to `>=` left the suite green, and the
    // threshold could have been silently tightened to reject a sensor that meets the criterion the
    // certificate names. Reachable exactly, because the fraction is a ratio of whole frames.
    //
    // 19 frames present of 20 nominal ticks: `missing` is 1, `expected` 20, so the fraction is
    // exactly 0.05.
    let full: Vec<i64> = (0..20).map(|i| i * 100_000_000).collect();
    let dropped_one: Vec<i64> = full
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 7)
        .map(|(_, t)| *t)
        .collect();
    let rig = |imu: &[i64]| {
        episode(
            0,
            vec![
                rig_stream_ts("lidar", Modality::PointCloud, &full),
                rig_stream_ts("gnss", Modality::Gnss, &full),
                rig_stream_ts("imu", Modality::Imu, imu),
            ],
        )
    };
    let judged = |imu: &[i64]| {
        autonomy::SequenceComplete::default()
            .run(&dataset(vec![rig(imu)]))
            .len()
    };
    assert_eq!(judged(&dropped_one), 0, "exactly 5% is not more than 5%");

    // Two of twenty is 10%, and past the threshold.
    let dropped_two: Vec<i64> = full
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 7 && *i != 13)
        .map(|(_, t)| *t)
        .collect();
    assert_eq!(judged(&dropped_two), 1, "past it, the sensor is flagged");
}

#[test]
fn a_complete_rig_sequence_is_clean() {
    let full: Vec<i64> = (0..20).map(|i| i * 100_000_000).collect();
    let ep = episode(
        0,
        vec![
            rig_stream_ts("lidar", Modality::PointCloud, &full),
            rig_stream_ts("gnss", Modality::Gnss, &full),
            rig_stream_ts("imu", Modality::Imu, &full),
        ],
    );
    assert!(autonomy::SequenceComplete::default()
        .run(&dataset(vec![ep]))
        .is_empty());
}

/// A rig sensor whose drops cannot be counted is not a sensor found complete.
///
/// This check reads publisher numbering where a recording preserved it and falls back to the
/// sensor's own cadence where it did not. A stream too short to establish a cadence gets neither —
/// and it emitted nothing, which `world-model-ready` reads as satisfying "no rig sensor dropping
/// more than 5% of its frames".
#[test]
fn rig_sensors_whose_drops_cannot_be_counted_are_named() {
    // Three sensors, so this is a rig; the LiDAR carries four frames, far below the eight this check
    // needs before a cadence means anything.
    let mut brief = rig_stream("lidar", Modality::PointCloud, 1_000_000_000);
    brief.frames.truncate(4);
    let ep = episode(
        0,
        vec![
            brief,
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 1_000_000_000),
        ],
    );
    let f = autonomy::SequenceComplete::default().run(&dataset(vec![ep]));
    let abstention = f
        .iter()
        .find(|x| x.code == "AUTONOMY.SEQUENCE_UNMEASURED")
        .unwrap_or_else(|| panic!("{f:#?}"));
    assert_eq!(abstention.severity, Severity::Info);
    assert!(
        abstention.message.contains("lidar"),
        "{}",
        abstention.message
    );
}

/// The boundary of "too few frames to imply a cadence": a stream with exactly the minimum is judged,
/// not abstained on. One frame fewer is the case the abstention exists for, and the test above shows
/// that side; this is the side that must stay silent.
#[test]
fn a_stream_with_exactly_the_minimum_frames_is_judged() {
    // `SequenceComplete::MIN_FRAMES` is 8, so eight frames is the shortest stream it will grade.
    let mut just_enough = rig_stream("lidar", Modality::PointCloud, 1_000_000_000);
    just_enough.frames.truncate(8);
    let ep = episode(
        0,
        vec![
            just_enough,
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 1_000_000_000),
        ],
    );
    let f = autonomy::SequenceComplete::default().run(&dataset(vec![ep]));
    assert!(
        !f.iter().any(|x| x.code == "AUTONOMY.SEQUENCE_UNMEASURED"),
        "eight frames is a cadence this check grades: {f:#?}"
    );
}

/// The noise direction, and the reason this counts only sensors: a rig log carries a latched
/// transform tree and a `CameraInfo` channel, neither of which has a cadence whose gaps mean lost
/// observations. Naming those would put an abstention on every sound recording.
#[test]
fn a_short_non_sensor_stream_is_not_reported_as_unjudged() {
    let mut latched = rig_stream("tf_static", Modality::Calibration, 1_000_000_000);
    latched.frames.truncate(1);
    let ep = episode(
        0,
        vec![
            latched,
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 1_000_000_000),
        ],
    );
    let f = autonomy::SequenceComplete::default().run(&dataset(vec![ep]));
    assert!(
        !f.iter().any(|x| x.code == "AUTONOMY.SEQUENCE_UNMEASURED"),
        "{f:#?}"
    );
}

/// A metadata-only run has no frames by request, so every sensor is unjudgeable for a reason that is
/// about the run rather than the rig.
#[test]
fn a_metadata_only_run_raises_no_sequence_abstention() {
    let mut lidar = rig_stream("lidar", Modality::PointCloud, 1_000_000_000);
    let mut gnss = rig_stream("gnss", Modality::Gnss, 1_000_000_000);
    let mut imu = rig_stream("imu", Modality::Imu, 1_000_000_000);
    for s in [&mut lidar, &mut gnss, &mut imu] {
        s.frames.clear();
    }
    let context = veridex_core::check::CheckContext {
        frames_read: false,
        attested_keys: Vec::new(),
        sampled: false,
    };
    let f = veridex_core::check::Check::run_in(
        &autonomy::SequenceComplete::default(),
        &dataset(vec![episode(0, vec![lidar, gnss, imu])]),
        &context,
    );
    assert!(f.is_empty(), "{f:#?}");
}

#[test]
fn sequence_completeness_only_runs_on_rigs() {
    // A manipulation dataset with a dropping stream is not a rig, so the check abstains.
    let full: Vec<i64> = (0..20).map(|i| i * 100_000_000).collect();
    let dropped: Vec<i64> = full.iter().step_by(2).copied().collect();
    let ep = episode(
        0,
        vec![
            rig_stream_ts("cam", Modality::Video, &full),
            rig_stream_ts("state", Modality::ScalarState, &dropped),
            rig_stream_ts("action", Modality::Action, &full),
        ],
    );
    assert!(autonomy::SequenceComplete::default()
        .run(&dataset(vec![ep]))
        .is_empty());
}

// ---- autonomy: ego-pose continuity ----

fn ego(ts: i64, x: f64, y: f64) -> veridex_core::cdm::EgoPose {
    veridex_core::cdm::EgoPose {
        ts,
        pose: veridex_core::cdm::Pose {
            translation: [x, y, 0.0],
            rotation: [0.0, 0.0, 0.0, 1.0],
        },
    }
}

/// A rig episode carrying the given ego trajectory (three rig sensors present just so it's a rig,
/// though EgoPoseContinuity itself only needs `ego_poses`).
fn rig_episode_with_ego(poses: Vec<veridex_core::cdm::EgoPose>) -> Episode {
    let mut ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 1_000_000_000),
        ],
    );
    ep.ego_poses = Some(poses);
    ep
}

/// A trajectory of one pose is not a trajectory that was found continuous.
///
/// Localization that published once and stopped leaves nothing to subtract, and the check emitted
/// nothing — which `world-model-ready` reads as satisfying "ego trajectory continuous (no step above
/// 100 m/s implied speed)". The criterion was signed on a comparison that never happened.
#[test]
fn an_ego_trajectory_of_one_pose_says_it_judged_nothing() {
    let f = autonomy::EgoPoseContinuity::default()
        .run(&dataset(vec![rig_episode_with_ego(vec![ego(0, 0.0, 0.0)])]));
    assert_eq!(f.len(), 1, "{f:#?}");
    assert_eq!(f[0].code, "AUTONOMY.EGO_POSE_UNMEASURED");
    assert_eq!(f[0].severity, Severity::Info);
}

/// The other way to measure nothing: poses that never advance in time. Distance over zero seconds is
/// no speed at all, so every pair is skipped and the continuity rule judges nothing.
#[test]
fn an_ego_trajectory_whose_time_never_advances_says_it_judged_nothing() {
    let poses = vec![ego(500, 0.0, 0.0), ego(500, 9.0, 0.0), ego(500, 90.0, 0.0)];
    let f = autonomy::EgoPoseContinuity::default().run(&dataset(vec![rig_episode_with_ego(poses)]));
    assert_eq!(f.len(), 1, "{f:#?}");
    assert_eq!(f[0].code, "AUTONOMY.EGO_POSE_UNMEASURED");
}

/// A recorder under load drains its queue in bursts: poses its localizer sampled 40 ms apart are
/// logged a tenth of a millisecond apart. Divided by that tenth, a shuttle bus's 16 cm step read as
/// 1,600 m/s, and a real bag carried 57 such "teleports". No step is timed shorter than the
/// trajectory's own cadence now — and a genuine jump is still one, at the cadence or inside a burst.
#[test]
fn a_burst_of_poses_logged_at_once_is_not_a_teleport_but_a_jump_inside_one_still_is() {
    const MS: i64 = 1_000_000;
    // 25 Hz at 4 m/s; every fifth pose logged 0.1 ms after the one before it.
    let mut poses = Vec::new();
    let (mut t, mut x) = (0i64, 0.0);
    for k in 0..50 {
        poses.push(ego(t, x, 0.0));
        x += 0.16;
        t += if k % 5 == 4 { MS / 10 } else { 40 * MS };
    }
    let f = autonomy::EgoPoseContinuity::default()
        .run(&dataset(vec![rig_episode_with_ego(poses.clone())]));
    assert!(
        !f.iter().any(|x| x.code == "AUTONOMY.EGO_POSE_CONTINUITY"),
        "{f:#?}"
    );

    // A recorder can also log a burst at one identical time, as a converted nuScenes log did. Those
    // steps have no duration at all and say nothing about the cadence: counted, they make the median
    // zero and switch the floor off, and the burst's 0.1 ms steps were teleports again.
    let mut tied = Vec::new();
    for p in &poses {
        tied.push(*p);
        tied.push(*p);
        tied.push(*p);
    }
    let f = autonomy::EgoPoseContinuity::default().run(&dataset(vec![rig_episode_with_ego(tied)]));
    assert!(
        !f.iter().any(|x| x.code == "AUTONOMY.EGO_POSE_CONTINUITY"),
        "{f:#?}"
    );

    // A 50 m reset inside a burst is 1,250 m/s even timed at the cadence; one between two poses on
    // cadence is too.
    for at in [4usize, 7] {
        let mut jumped = poses.clone();
        for p in &mut jumped[at + 1..] {
            p.pose.translation[0] += 50.0;
        }
        let f = autonomy::EgoPoseContinuity::default()
            .run(&dataset(vec![rig_episode_with_ego(jumped)]));
        let breaks: Vec<_> = f
            .iter()
            .filter(|x| x.code == "AUTONOMY.EGO_POSE_CONTINUITY")
            .collect();
        assert_eq!(breaks.len(), 1, "jump after pose {at}: {f:#?}");
        assert!(
            breaks[0].message.contains("1 discontinuity"),
            "{}",
            breaks[0].message
        );
    }
}

/// The same boundary for the trajectory: "fewer than two poses" means **exactly two** is the shortest
/// trajectory that can be judged, and it must be judged rather than abstained on.
#[test]
fn exactly_two_poses_are_judged_not_abstained_on() {
    let poses = vec![ego(0, 0.0, 0.0), ego(100_000_000, 0.1, 0.0)];
    let f = autonomy::EgoPoseContinuity::default().run(&dataset(vec![rig_episode_with_ego(poses)]));
    assert!(
        !f.iter().any(|x| x.code == "AUTONOMY.EGO_POSE_UNMEASURED"),
        "two poses are one measurable step, not nothing: {f:#?}"
    );
}

/// And a trajectory that *was* judged says nothing about being unjudged.
#[test]
fn a_measured_ego_trajectory_raises_no_abstention() {
    let poses = vec![
        ego(0, 0.0, 0.0),
        ego(100_000_000, 0.1, 0.0),
        ego(200_000_000, 0.2, 0.0),
    ];
    let f = autonomy::EgoPoseContinuity::default().run(&dataset(vec![rig_episode_with_ego(poses)]));
    assert!(
        !f.iter().any(|x| x.code == "AUTONOMY.EGO_POSE_UNMEASURED"),
        "{f:#?}"
    );
}

/// A metadata-only run carries no poses *by request*, so the reason nothing was measured is the
/// request rather than the recording — and `COVERAGE.*` already says what such a run skipped.
#[test]
fn a_metadata_only_run_raises_no_ego_pose_abstention() {
    let context = veridex_core::check::CheckContext {
        frames_read: false,
        attested_keys: Vec::new(),
        sampled: false,
    };
    let f = veridex_core::check::Check::run_in(
        &autonomy::EgoPoseContinuity::default(),
        &dataset(vec![rig_episode_with_ego(vec![ego(0, 0.0, 0.0)])]),
        &context,
    );
    assert!(f.is_empty(), "{f:#?}");
}

#[test]
fn a_teleporting_ego_trajectory_is_flagged() {
    // Smooth ~1 m/s for two steps, then a 500 m jump in 100 ms (5000 m/s) — a teleport.
    let poses = vec![
        ego(0, 0.0, 0.0),
        ego(100_000_000, 0.1, 0.0),
        ego(200_000_000, 0.2, 0.0),
        ego(300_000_000, 500.2, 0.0),
    ];
    let f = autonomy::EgoPoseContinuity::default().run(&dataset(vec![rig_episode_with_ego(poses)]));
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "AUTONOMY.EGO_POSE_CONTINUITY");
    assert_eq!(f[0].severity, Severity::Error);
}

#[test]
fn a_smooth_ego_trajectory_is_clean() {
    // Steady 10 m/s (1 m per 100 ms) — well under the 100 m/s ceiling.
    let poses: Vec<_> = (0..10)
        .map(|i| ego(i * 100_000_000, i as f64, 0.0))
        .collect();
    assert!(autonomy::EgoPoseContinuity::default()
        .run(&dataset(vec![rig_episode_with_ego(poses)]))
        .is_empty());
}

#[test]
fn the_ego_speed_ceiling_is_a_ceiling_not_a_limit_to_reach() {
    // `world-model-ready` attests "no step above 100 m/s implied speed", and the rule is
    // `speed > max_speed_mps` — so exactly 100 m/s passes, which is what "above" means. Nothing
    // pinned that: a mutation sweep flipping `>` to `>=` left the suite green, and the ceiling
    // could have been silently tightened to fail a trajectory that meets the criterion the
    // certificate names.
    //
    // 10 m in 100 ms is exactly 100 m/s, and both are exact in binary floating point, so the
    // comparison really does land on the boundary rather than near it.
    let at_ceiling = vec![ego(0, 0.0, 0.0), ego(100_000_000, 10.0, 0.0)];
    assert!(
        autonomy::EgoPoseContinuity::default()
            .run(&dataset(vec![rig_episode_with_ego(at_ceiling)]))
            .is_empty(),
        "exactly 100 m/s is not above 100 m/s"
    );

    // 10.5 m in the same 100 ms is 105 m/s, and past it.
    let past_ceiling = vec![ego(0, 0.0, 0.0), ego(100_000_000, 10.5, 0.0)];
    assert_eq!(
        autonomy::EgoPoseContinuity::default()
            .run(&dataset(vec![rig_episode_with_ego(past_ceiling)]))
            .len(),
        1,
        "past it, the step is a teleport"
    );
}

#[test]
fn ego_pose_continuity_abstains_without_a_trajectory() {
    // A rig with no ego_poses: nothing to check.
    let ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 1_000_000_000),
        ],
    );
    assert!(autonomy::EgoPoseContinuity::default()
        .run(&dataset(vec![ep]))
        .is_empty());
}

// ---- autonomy: calibration completeness ----

fn xf(parent: &str, child: &str) -> veridex_core::cdm::Transform {
    veridex_core::cdm::Transform {
        parent_frame: parent.into(),
        child_frame: child.into(),
        pose: veridex_core::cdm::Pose {
            translation: [0.0, 0.0, 0.0],
            rotation: [0.0, 0.0, 0.0, 1.0],
        },
        valid_from: None,
        valid_to: None,
    }
}

fn intr(stream: &str) -> veridex_core::cdm::CameraIntrinsics {
    veridex_core::cdm::CameraIntrinsics {
        stream: stream.into(),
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
    }
}

/// A rig (lidar+gnss+imu = 3 AV-native) plus a camera, with the given calibration.
fn rig_with_calibration(cal: Option<veridex_core::cdm::Calibration>) -> Dataset {
    let ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 1_000_000_000),
            rig_stream("cam", Modality::Video, 1_000_000_000),
        ],
    );
    let mut d = dataset(vec![ep]);
    d.calibration = cal;
    d
}

#[test]
fn a_rig_without_calibration_is_flagged() {
    let d = rig_with_calibration(None);
    let f = autonomy::CalibrationCompleteness.run(&d);
    assert!(f
        .iter()
        .any(|x| x.code == "AUTONOMY.CALIBRATION_INCOMPLETE"));
    assert!(f[0].message.contains("no transform"));
}

#[test]
fn a_calibration_on_a_rig_one_stream_under_the_bar_is_not_silently_unjudged() {
    // The rig rules are gated on three AV-native sensor streams across two modalities, and the gate
    // is right — a bus-only measurement is not what they reason about. Its *silence* was the fault:
    // a drive one stream under the bar got no calibration judgement and no word that none was made.
    // That is how the whole rig family came to stand down on a KITTI drive whose published
    // calibration sat beside it unexamined, and the report said nothing at all.
    let cal = veridex_core::cdm::Calibration {
        // A real calibration, and a broken one: `cam` has no intrinsics and the tree is in two
        // pieces. Neither is reported here, because neither rule ran.
        transforms: vec![xf("base_link", "lidar"), xf("mast", "cam")],
        intrinsics: vec![],
    };
    let ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("cam", Modality::Video, 1_000_000_000),
        ],
    );
    let mut d = dataset(vec![ep]);
    d.calibration = Some(cal);
    assert!(
        !veridex_core::checks::autonomy::is_rig_episode(&d.episodes[0]),
        "two rig-sensor streams is one under the threshold, which is the case under test"
    );

    let f = autonomy::CalibrationCompleteness.run(&d);
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.CALIBRATION_UNCHECKED");
    assert_eq!(
        f[0].severity,
        Severity::Info,
        "a statement about the run, not an accusation about the data"
    );
    // It names how far short the dataset fell, which is the number a reader fixes.
    assert!(
        f[0].message.contains("2 stream(s)") && f[0].message.contains("2 transform(s)"),
        "{}",
        f[0].message
    );

    // One more rig-sensor stream and the rules themselves run: the abstention gives way to the two
    // defects that were sitting there unexamined.
    let mut over = d.clone();
    over.episodes[0]
        .streams
        .push(rig_stream("imu", Modality::Imu, 1_000_000_000));
    let codes: Vec<String> = autonomy::CalibrationCompleteness
        .run(&over)
        .into_iter()
        .map(|x| x.code)
        .collect();
    assert!(
        !codes.iter().any(|c| c == "AUTONOMY.CALIBRATION_UNCHECKED"),
        "{codes:?}"
    );
    assert!(
        codes.iter().any(|c| c == "AUTONOMY.CALIBRATION_INCOMPLETE"),
        "{codes:?}"
    );

    // And a dataset with a transform tree and no AV-native sensor at all is not a rig that fell
    // short: an arm recording must not be told that rules it was never measured for did not run.
    let mut arm = dataset(vec![episode(
        0,
        vec![rig_stream("cam", Modality::Video, 1_000_000_000)],
    )]);
    arm.calibration = Some(veridex_core::cdm::Calibration {
        transforms: vec![xf("base_link", "cam")],
        intrinsics: vec![intr("cam")],
    });
    assert!(
        autonomy::CalibrationCompleteness.run(&arm).is_empty(),
        "an arm with a transform tree is not an under-threshold rig"
    );
}

#[test]
fn a_fully_calibrated_rig_is_clean() {
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![xf("base_link", "lidar"), xf("base_link", "cam")],
        intrinsics: vec![intr("cam")],
    };
    let d = rig_with_calibration(Some(cal));
    assert!(autonomy::CalibrationCompleteness.run(&d).is_empty());
}

#[test]
fn a_disconnected_transform_tree_is_flagged() {
    // Two components: {base_link, lidar} and {map, cam}.
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![xf("base_link", "lidar"), xf("map", "cam")],
        intrinsics: vec![intr("cam")],
    };
    let d = rig_with_calibration(Some(cal));
    let f = autonomy::CalibrationCompleteness.run(&d);
    assert!(f.iter().any(|x| x.message.contains("disconnected")));
}

#[test]
fn a_rig_camera_without_intrinsics_is_flagged() {
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![xf("base_link", "lidar"), xf("base_link", "cam")],
        intrinsics: vec![], // no CameraInfo
    };
    let d = rig_with_calibration(Some(cal));
    let f = autonomy::CalibrationCompleteness.run(&d);
    assert!(f.iter().any(|x| x.message.contains("no camera intrinsics")));
}

#[test]
fn a_bus_only_measurement_is_not_treated_as_a_sensor_rig() {
    // A CAN or MF4 log is dozens of `CanSignal` streams off one bus, not several sensors observing
    // the world from different places. Treating it as a rig made ordinary raster differences (a 1 Hz
    // group vs a 100 Hz group over one measurement) read as cross-sensor clock drift.
    use veridex_core::cdm::Modality;
    let ep = |modalities: &[Modality]| veridex_core::cdm::Episode {
        index: 0,
        start_ts: Some(0),
        end_ts: Some(1_000_000_000),
        streams: modalities
            .iter()
            .enumerate()
            .map(|(i, &m)| veridex_core::cdm::Stream {
                name: format!("s{i}"),
                modality: m,
                declared_rate_hz: None,
                clock_id: "c".into(),
                clock_kind: ClockKind::Measured,
                dtype: None,
                shape: None,
                dim_names: None,
                frames: vec![],
                stats: None,
                dim_stats: None,
                observed_stats: None,
                observed_saturation: None,
                observed_non_finite: None,
                observed_dim_stats: None,
                latched: None,
                declared_range: None,
                point_fields: None,
                observed_diagnostics: None,
                observed_point_counts: None,
                observed_image_dims: None,
                observed_body_decodes: None,
                observed_byte_order: None,
                observed_header_stamps: None,
                observed_sequence: None,
                observed_fix_availability: None,
                observed_gnss_travel: None,
                observed_imu_rotation: None,
                media: None,
                frame_id: None,
            })
            .collect(),
        task: None,
        labels: vec![],
        ego_poses: None,
        ego_frame: None,
        declared_frame_count: None,
    };
    let is_rig = veridex_core::checks::autonomy::is_rig_episode;

    assert!(
        !is_rig(&ep(&[
            Modality::CanSignal,
            Modality::CanSignal,
            Modality::CanSignal,
            Modality::CanSignal
        ])),
        "one bus is not a rig, however many signals it carries"
    );
    // A real rig always mixes modalities, and is unaffected.
    assert!(is_rig(&ep(&[
        Modality::PointCloud,
        Modality::Imu,
        Modality::Gnss
    ])));
    assert!(is_rig(&ep(&[
        Modality::CanSignal,
        Modality::CanSignal,
        Modality::EgoPose
    ])));
}

#[test]
fn one_shared_timeline_reports_once_and_an_event_driven_signal_is_not_called_incomplete() {
    // An MF4 channel group samples every channel on one raster, and a CAN message decodes into many
    // signals off the same frames: their timing is one fact, not N. And a change-triggered signal has
    // no cadence to fall short of, so a complete log must not read as 88% dropped.
    use veridex_core::cdm::{Dataset, Episode, Frame, Modality, Stream, ValueRef};
    use veridex_core::check::Check;

    // Bursts of 20 samples 10 ms apart, separated by 2 s idles — a normal on-change log.
    let mut ts = Vec::new();
    let mut t = 0i64;
    for _ in 0..4 {
        for _ in 0..20 {
            ts.push(t);
            t += 10_000_000;
        }
        t += 2_000_000_000;
    }
    let stream = |name: &str| Stream {
        name: name.into(),
        modality: Modality::CanSignal,
        declared_rate_hz: None,
        clock_id: "bus".into(),
        clock_kind: ClockKind::Measured,
        dtype: None,
        shape: None,
        dim_names: None,
        frames: ts
            .iter()
            .map(|&ts| Frame {
                ts,
                value_ref: ValueRef {
                    uri: "u".into(),
                    byte_offset: None,
                    byte_len: None,
                    content_hash: None,
                },
            })
            .collect(),
        stats: None,
        dim_stats: None,
        observed_stats: None,
        observed_saturation: None,
        observed_non_finite: None,
        observed_dim_stats: None,
        latched: None,
        declared_range: None,
        point_fields: None,
        observed_diagnostics: None,
        observed_point_counts: None,
        observed_image_dims: None,
        observed_body_decodes: None,
        observed_byte_order: None,
        observed_header_stamps: None,
        observed_sequence: None,
        observed_fix_availability: None,
        observed_gnss_travel: None,
        observed_imu_rotation: None,
        media: None,
        frame_id: None,
    };
    let dataset = Dataset {
        id: "bus".into(),
        metadata: vec![],
        provenance: vec![],
        episodes: vec![Episode {
            index: 0,
            start_ts: Some(0),
            end_ts: Some(t),
            streams: (0..8).map(|i| stream(&format!("sig{i}"))).collect(),
            task: None,
            labels: vec![],
            ego_poses: None,
            ego_frame: None,
            declared_frame_count: None,
        }],
        calibration: None,
    };

    // Eight streams, one timeline: each timing finding is reported once, naming the others.
    let gaps = veridex_core::checks::temporal::Gaps::default().run(&dataset);
    assert!(
        !gaps.is_empty(),
        "the idles are still real gaps worth reporting"
    );
    let per_stream: std::collections::BTreeSet<&str> = gaps
        .iter()
        .filter_map(|f| match &f.location {
            veridex_core::check::Location::TimeRange { stream, .. } => Some(stream.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        per_stream.len(),
        1,
        "one timeline must not produce one finding per stream: {gaps:#?}"
    );
    assert!(
        gaps[0]
            .message
            .contains("other stream(s) on the same timeline"),
        "{}",
        gaps[0].message
    );

    let jitter = veridex_core::checks::temporal::Jitter::default().run(&dataset);
    assert!(
        jitter.len() <= 1,
        "jitter is one fact per timeline too: {jitter:#?}"
    );

    // And the burst pattern is not a "dropped frames" claim.
    let seq = veridex_core::checks::autonomy::SequenceComplete::default().run(&dataset);
    assert!(
        seq.is_empty(),
        "an event-driven signal has no cadence to fall short of: {seq:#?}"
    );
}

#[test]
fn corrupt_stats_in_a_later_episode_are_not_masked_by_a_clean_earlier_one() {
    // Stored stats are dataset-level today, so RangeSanity reports each stream once. It must claim
    // the stream when it finds something, not when it first *sees* it: a clean episode 0 followed by
    // a corrupt episode 1 (which per-episode stats would produce) must still be reported.
    let d = dataset(vec![
        episode(0, vec![stream_with_stats("s", stats(0.0, 1.0, 0.5, 0.2))]),
        episode(1, vec![stream_with_stats("s", stats(5.0, 1.0, 3.0, 1.0))]),
    ]);
    let f = statistical::RangeSanity.run(&d);
    assert_eq!(f.len(), 1, "the corrupt episode must be reported: {f:?}");
    assert_eq!(f[0].code, "STATISTICAL.RANGE_INVERTED");
    // And it is attributed to the episode it was actually found in.
    assert!(
        format!("{:?}", f[0].location).contains('1'),
        "expected episode 1, got {:?}",
        f[0].location
    );
}

#[test]
fn the_configured_autonomy_tolerances_reach_the_checks() {
    // The autonomy thresholds are config-wired like every other family: an engine built at a looser
    // ego-speed ceiling must stop flagging a trajectory the default ceiling rejects.
    let poses = vec![
        ego(0, 0.0, 0.0),
        ego(100_000_000, 0.1, 0.0),
        ego(200_000_000, 50.1, 0.0), // 500 m/s
    ];
    let d = dataset(vec![rig_episode_with_ego(poses)]);
    let run_at = |ego_max_speed_mps: f64| {
        let tolerances = veridex_core::Tolerances {
            ego_max_speed_mps,
            ..Default::default()
        };
        let engine = veridex_core::checks::default_engine_with(&tolerances)
            .expect("standard checks have unique ids");
        let hash = veridex_core::content_hash(&d);
        let verdict = engine.run(
            &d,
            hash,
            &veridex_core::RunConfig {
                tolerances,
                ..Default::default()
            },
        );
        verdict
            .findings
            .iter()
            .filter(|f| f.code == "AUTONOMY.EGO_POSE_CONTINUITY")
            .count()
    };
    assert_eq!(run_at(100.0), 1, "500 m/s exceeds the default 100 m/s");
    assert_eq!(run_at(600.0), 0, "a 600 m/s ceiling tolerates it");
}

// ---- regression: span comparisons must allow for each stream's own sampling period ----

/// Timestamps for a sensor of period `period_ns` observing a window of `window_ns`.
fn sampled(period_ns: i64, window_ns: i64) -> Vec<i64> {
    (0..=(window_ns / period_ns))
        .map(|i| i * period_ns)
        .collect()
}

#[test]
fn a_synchronized_multi_rate_rig_is_clean() {
    // A perfectly synchronized rig with zero drift: LiDAR 10 Hz, IMU 100 Hz, GNSS 5 Hz, all observing
    // the same ~30 s window. Each sensor's span quantizes to its own period, so the raw spans differ
    // by up to 200 ms with nothing wrong — which the check used to report as a 200 ms "drift".
    let window = 30_070_000_000;
    let ep = episode(
        0,
        vec![
            rig_stream_ts("lidar", Modality::PointCloud, &sampled(100_000_000, window)),
            rig_stream_ts("imu", Modality::Imu, &sampled(10_000_000, window)),
            rig_stream_ts("gnss", Modality::Gnss, &sampled(200_000_000, window)),
        ],
    );
    let f = autonomy::RigSync::default().run(&dataset(vec![ep]));
    assert!(
        f.is_empty(),
        "a synchronized rig must not be flagged: {f:?}"
    );
}

#[test]
fn a_multi_rate_pair_is_not_reported_as_clock_skew() {
    // 30 fps camera against a 10 Hz state stream over one window — the ordinary manipulation shape.
    let window = 30_070_000_000;
    let d = dataset(vec![episode(
        0,
        vec![
            stream("cam", "c", None, &sampled(33_000_000, window)),
            stream("state", "c", None, &sampled(100_000_000, window)),
        ],
    )]);
    assert!(
        temporal::ClockSkew::default().run(&d).is_empty(),
        "differing sample rates are not clock skew"
    );
}

#[test]
fn a_slow_sensor_that_really_drifts_is_still_flagged() {
    // The allowance is one sampling period, not a blank cheque: a 10 Hz LiDAR cut half a second short
    // is still well past it.
    let ep = episode(
        0,
        vec![
            rig_stream_ts(
                "lidar",
                Modality::PointCloud,
                &sampled(100_000_000, 9_500_000_000),
            ),
            rig_stream_ts("imu", Modality::Imu, &sampled(10_000_000, 10_000_000_000)),
            rig_stream_ts(
                "gnss",
                Modality::Gnss,
                &sampled(200_000_000, 10_000_000_000),
            ),
        ],
    );
    let f = autonomy::RigSync::default().run(&dataset(vec![ep]));
    assert_eq!(f.len(), 1, "a real 500 ms drift must still be flagged");
    assert!(f[0].message.contains("lidar"));
}

// ---- regression: one root cause, one finding ----

#[test]
fn one_stuck_clock_on_a_shared_timeline_is_one_monotonicity_finding() {
    // Eight CAN channels off one bus share a timeline; a single repeated timestamp is one defect, not
    // eight Errors (which cost 8 x 15 points and floored the data score).
    let ts = [0i64, 10_000_000, 10_000_000, 20_000_000];
    let streams: Vec<_> = (0..8)
        .map(|i| stream(&format!("sig{i}"), "can", None, &ts))
        .collect();
    let f = temporal::Monotonicity.run(&dataset(vec![episode(0, streams)]));
    assert_eq!(f.len(), 1, "one shared-timeline defect, one finding: {f:?}");
    assert!(f[0]
        .message
        .contains("other stream(s) on the same timeline"));
}

#[test]
fn an_ambiguous_stream_key_is_reported_once_for_the_dataset() {
    // One naming mistake repeated across every episode is one mistake. Counts must not scale with
    // episode count (50 episodes once produced 100 warnings).
    let count_for = |episodes: u64| {
        let eps: Vec<_> = (0..episodes)
            .map(|i| {
                episode(
                    i,
                    vec![
                        stream("Gripper", "c", None, &[0, 1_000_000]),
                        stream("gripper", "c", None, &[0, 1_000_000]),
                    ],
                )
            })
            .collect();
        semantic::StreamKeyClarity
            .run(&dataset(eps))
            .iter()
            .filter(|f| f.code == "SEMANTIC.AMBIGUOUS_STREAM_KEY")
            .count()
    };
    assert_eq!(
        count_for(1),
        count_for(50),
        "findings must not scale with episodes"
    );
}

// ---- regression: sequence completeness counts real holes, not idle time ----

#[test]
fn an_event_driven_stream_with_every_event_present_is_not_called_incomplete() {
    // A change-triggered CAN channel: 40 intervals of 80 ms and 10 of 200 ms, every event present.
    // Its interval CV (0.46) slips under the uniformity guard, and dividing the span by the median
    // charged the idle stretches as ~23% dropped frames. 200 ms is no multiple of 80 ms, so nothing
    // was swallowed.
    let mut ts = vec![0i64];
    for i in 0..50 {
        let step = if i % 5 == 4 { 200_000_000 } else { 80_000_000 };
        ts.push(ts[ts.len() - 1] + step);
    }
    let ep = episode(
        0,
        vec![
            rig_stream_ts("can", Modality::CanSignal, &ts),
            rig_stream_ts("imu", Modality::Imu, &sampled(10_000_000, 5_000_000_000)),
            rig_stream_ts("gnss", Modality::Gnss, &sampled(200_000_000, 5_000_000_000)),
        ],
    );
    let f = autonomy::SequenceComplete::default().run(&dataset(vec![ep]));
    assert!(
        !f.iter().any(|f| f.message.contains("`can`")),
        "a complete event-driven stream is not incomplete: {f:?}"
    );
}

#[test]
fn a_steady_sensor_dropping_frames_is_still_flagged() {
    // 100 ms cadence with 5 frames missing out of 20: each hole is exactly two periods wide, so the
    // multiples estimator sees them.
    let full: Vec<i64> = (0..20).map(|i| i * 100_000_000).collect();
    let dropped: Vec<i64> = full
        .iter()
        .enumerate()
        .filter(|(i, _)| ![3usize, 7, 11, 15, 17].contains(i))
        .map(|(_, t)| *t)
        .collect();
    let ep = episode(
        0,
        vec![
            rig_stream_ts("imu", Modality::Imu, &dropped),
            rig_stream_ts("lidar", Modality::PointCloud, &full),
            rig_stream_ts("gnss", Modality::Gnss, &full),
        ],
    );
    let f = autonomy::SequenceComplete::default().run(&dataset(vec![ep]));
    assert_eq!(
        f.len(),
        1,
        "the dropping sensor must still be flagged: {f:?}"
    );
    assert!(f[0].message.contains("imu"));
}

// ---- regression: float-noise statistics ----

#[test]
fn a_constant_stream_whose_std_is_float_noise_is_degenerate_not_impossible() {
    // An exporter computing std as E[x²] - E[x]² on values near 0.7 loses ~1e-8 to cancellation. That
    // is a constant stream reported honestly, not a mathematically impossible standard deviation.
    for std in [0.0, 1e-12, 1e-8] {
        let d = dataset(vec![episode(
            0,
            vec![stream_with_stats("s", stats(0.7, 0.7, 0.7, std))],
        )]);
        let f = statistical::RangeSanity.run(&d);
        assert_eq!(
            f.len(),
            1,
            "std {std}: expected exactly one finding, got {f:?}"
        );
        assert_eq!(f[0].code, "STATISTICAL.DEGENERATE", "std {std}");
        assert_eq!(f[0].severity, Severity::Warning, "std {std}");
    }
}

#[test]
fn a_near_constant_channel_at_a_large_magnitude_is_not_impossible() {
    // min 300.0, max 300.0002 — a Popoviciu bound of 1e-4, against an f32-computed std of 3e-4. The
    // tolerance has to scale with the magnitude of the values, not the width of their range.
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats(
            "s",
            stats(300.0, 300.0002, 300.0001, 3e-4),
        )],
    )]);
    assert!(
        statistical::RangeSanity.run(&d).is_empty(),
        "honest float noise at magnitude 300 is not an impossible std"
    );
}

#[test]
fn a_genuinely_impossible_std_is_still_an_error() {
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats("s", stats(0.0, 1.0, 0.5, 5.0))],
    )]);
    let f = statistical::RangeSanity.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STATISTICAL.STD_IMPLAUSIBLE");
}

#[test]
fn a_saturated_later_episode_is_not_masked_by_a_clean_earlier_one() {
    // Saturation reports each stream once, but it must claim the stream when it finds something, not
    // when it first sees it — otherwise the finding depends on episode order.
    let sat = |at_max: u64| {
        let mut s = stream("gripper", "c", None, &[0, 1_000_000]);
        s.observed_saturation = Some(veridex_core::cdm::Saturation {
            min: 0.0,
            max: 1.0,
            at_min: 0,
            at_max,
            sample_count: 100,
            dim: 0,
        });
        s
    };
    let clean_first = dataset(vec![episode(0, vec![sat(1)]), episode(1, vec![sat(95)])]);
    let saturated_first = dataset(vec![episode(0, vec![sat(95)]), episode(1, vec![sat(1)])]);
    let count = |d| statistical::Saturation::default().run(d).len();
    assert_eq!(
        count(&clean_first),
        1,
        "the saturated episode must be reported"
    );
    assert_eq!(
        count(&clean_first),
        count(&saturated_first),
        "the finding must not depend on episode order"
    );
}

// ---------------------------------------------------------------------------------------------
// autonomy.sensor-frame-resolution — per-sensor calibration resolution (A2)
// ---------------------------------------------------------------------------------------------

/// The `rig_with_calibration` rig, with a coordinate frame attached to each named stream.
fn rig_with_frames(
    cal: Option<veridex_core::cdm::Calibration>,
    frames: &[(&str, &str)],
) -> Dataset {
    let mut d = rig_with_calibration(cal);
    for s in &mut d.episodes[0].streams {
        if let Some((_, frame)) = frames.iter().find(|(name, _)| *name == s.name) {
            s.frame_id = Some((*frame).to_string());
        }
    }
    d
}

#[test]
fn a_camera_no_sensor_can_reach_is_not_a_resolved_rig() {
    // Two sensor pods, each with its own camera, and only one of them wired to the body — the
    // ordinary shape of a rig whose second pod's extrinsics were never recorded. The LiDAR sits in
    // pod 1 and reaches pod 1's camera, so the per-sensor rule is satisfied for it and the rig
    // certifies as "every sensor's own frame resolves through the tree to a camera".
    //
    // Nothing can be projected into `cam_rear`. Not the LiDAR, not the GNSS, not the IMU: its
    // component holds one frame and nothing else joins it. Every image it recorded is unusable for
    // fusion, and the reachability question was asked from *any* camera, so one reachable camera
    // answered it for all of them.
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![
            xf("base_link", "lidar_top"),
            xf("base_link", "cam_front"),
            xf("base_link", "gnss"),
            xf("base_link", "imu_link"),
            // Pod 2's camera, in the tree and joined to nothing.
            xf("rear_pod", "cam_rear"),
        ],
        intrinsics: vec![intr("cam_front"), intr("cam_rear")],
    };
    let mut d = rig_with_frames(
        Some(cal),
        &[
            ("lidar", "lidar_top"),
            ("gnss", "gnss"),
            ("imu", "imu_link"),
            ("cam", "cam_front"),
        ],
    );
    // A second camera stream, stamping the stranded frame.
    let mut rear = rig_stream("cam_rear", Modality::Video, 1_000_000_000);
    rear.frame_id = Some("cam_rear".to_string());
    d.episodes[0].streams.push(rear);

    let engine = veridex_core::checks::default_engine().expect("the standard catalog");
    let hash = veridex_core::content_hash(&d);
    let verdict = engine.run(&d, hash, &veridex_core::RunConfig::default());
    let codes: Vec<&str> = verdict.findings.iter().map(|x| x.code.as_str()).collect();
    assert!(
        codes.contains(&"AUTONOMY.CAMERA_FRAME_UNRELATED"),
        "a camera nothing on the rig can reach must be reported: {codes:?}"
    );
    let f = verdict
        .findings
        .iter()
        .find(|x| x.code == "AUTONOMY.CAMERA_FRAME_UNRELATED")
        .expect("the finding");
    assert_eq!(f.severity, Severity::Error);
    // It names both sides, because "which camera" is the whole actionable content.
    assert!(f.message.contains("cam_rear"), "{}", f.message);
    assert!(f.message.contains("cam_front"), "{}", f.message);

    // And a rig whose cameras share one component says nothing: the rule must not fire on the
    // ordinary multi-camera vehicle, which is every real one.
    let joined = veridex_core::cdm::Calibration {
        transforms: vec![
            xf("base_link", "lidar_top"),
            xf("base_link", "cam_front"),
            xf("base_link", "gnss"),
            xf("base_link", "imu_link"),
            xf("base_link", "rear_pod"),
            xf("rear_pod", "cam_rear"),
        ],
        intrinsics: vec![intr("cam_front"), intr("cam_rear")],
    };
    let mut ok = rig_with_frames(
        Some(joined),
        &[
            ("lidar", "lidar_top"),
            ("gnss", "gnss"),
            ("imu", "imu_link"),
            ("cam", "cam_front"),
        ],
    );
    let mut rear_ok = rig_stream("cam_rear", Modality::Video, 1_000_000_000);
    rear_ok.frame_id = Some("cam_rear".to_string());
    ok.episodes[0].streams.push(rear_ok);
    assert!(
        autonomy::SensorFrameResolution
            .run(&ok)
            .iter()
            .all(|x| x.code != "AUTONOMY.CAMERA_FRAME_UNRELATED"),
        "a two-camera rig wired into one tree is the ordinary case"
    );
}

#[test]
fn cameras_the_tree_never_mentions_are_unknown_not_disconnected_from_each_other() {
    // A shuttle bag whose transform tree held one edge, `map -> base_link`: neither camera frame is
    // in it. Each is reported once as unknown. The camera-to-camera rule took the first camera as its
    // anchor anyway, found the anchor in no component, and then listed it among the cameras nothing
    // joins it to: "no chain joins camera_front, camera_rear to camera_front".
    for placed in [&[][..], &["camera_front"][..]] {
        let mut transforms = vec![xf("map", "base_link"), xf("base_link", "lidar_top")];
        for f in placed {
            transforms.push(xf("base_link", f));
        }
        let cal = veridex_core::cdm::Calibration {
            transforms,
            intrinsics: vec![],
        };
        let mut d = rig_with_frames(
            Some(cal),
            &[("lidar", "lidar_top"), ("cam", "camera_front")],
        );
        let mut rear = rig_stream("rear", Modality::Video, 1_000_000_000);
        rear.frame_id = Some("camera_rear".to_string());
        d.episodes[0].streams.push(rear);

        let f = autonomy::SensorFrameResolution.run(&d);
        assert!(
            f.iter()
                .all(|x| x.code != "AUTONOMY.CAMERA_FRAME_UNRELATED"),
            "placed {placed:?}: {f:#?}"
        );
        let unknown: Vec<&str> = f
            .iter()
            .filter(|x| x.code == "AUTONOMY.SENSOR_FRAME_UNKNOWN")
            .map(|x| x.message.as_str())
            .collect();
        assert!(
            unknown.iter().any(|m| m.contains("`camera_rear`")),
            "placed {placed:?}: {f:#?}"
        );
        assert_eq!(unknown.len(), 2 - placed.len(), "placed {placed:?}: {f:#?}");
    }
}

fn wired_rig() -> veridex_core::cdm::Calibration {
    veridex_core::cdm::Calibration {
        transforms: vec![
            xf("base_link", "lidar_top"),
            xf("base_link", "camera_front"),
            xf("base_link", "imu_link"),
            xf("base_link", "gnss_link"),
        ],
        intrinsics: vec![intr("cam")],
    }
}

#[test]
fn a_sensor_whose_frame_is_absent_from_the_tree_is_named() {
    // The tree is well-formed and fully connected — it was simply recorded for a different LiDAR
    // frame name. Nothing about the tree's shape reveals this.
    let d = rig_with_frames(
        Some(wired_rig()),
        &[
            ("lidar", "lidar_top_v2"),
            ("cam", "camera_front"),
            ("imu", "imu_link"),
            ("gnss", "gnss_link"),
        ],
    );
    let f = autonomy::SensorFrameResolution.run(&d);
    assert_eq!(f.len(), 1, "one finding, naming the one stranded sensor");
    assert_eq!(f[0].code, "AUTONOMY.SENSOR_FRAME_UNKNOWN");
    assert_eq!(f[0].severity, Severity::Error);
    assert!(f[0].message.contains("lidar_top_v2"), "{}", f[0].message);
    assert!(matches!(
        &f[0].location,
        veridex_core::check::Location::Stream { episode: 0, stream } if stream == "lidar"
    ));
}

#[test]
fn a_sensor_with_no_transform_path_to_the_camera_is_named() {
    // The LiDAR is in the tree, under a mount frame nothing joins to the camera's subtree.
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![
            xf("lidar_mount", "lidar_top"),
            xf("base_link", "camera_front"),
        ],
        intrinsics: vec![intr("cam")],
    };
    let d = rig_with_frames(
        Some(cal),
        &[
            ("lidar", "lidar_top"),
            ("cam", "camera_front"),
            ("imu", "base_link"),
            ("gnss", "base_link"),
        ],
    );
    let f = autonomy::SensorFrameResolution.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "AUTONOMY.SENSOR_FRAME_UNRELATED");
    assert!(f[0].message.contains("camera_front"), "{}", f[0].message);
}

#[test]
fn a_correctly_wired_rig_is_clean() {
    let d = rig_with_frames(
        Some(wired_rig()),
        &[
            ("lidar", "lidar_top"),
            ("cam", "camera_front"),
            ("imu", "imu_link"),
            ("gnss", "gnss_link"),
        ],
    );
    assert!(autonomy::SensorFrameResolution.run(&d).is_empty());
}

#[test]
fn a_sensor_that_declares_no_frame_is_named_not_passed_over() {
    // A rig that recorded a transform tree, beside sensors that never say which frame they are in —
    // what an unconfigured ROS driver publishing an empty `header.frame_id` produces. Skipping them
    // silently made this check find nothing, which made the `world-model-ready` criterion it backs
    // read as satisfied: a signed certificate attesting "every sensor's own frame resolves through
    // the tree to a camera" over a rig where not one sensor said where it was.
    let d = rig_with_frames(Some(wired_rig()), &[("cam", "camera_front")]);
    let f = autonomy::SensorFrameResolution.run(&d);
    let named: Vec<&str> = f
        .iter()
        .filter(|f| f.code == "AUTONOMY.SENSOR_FRAME_UNDECLARED")
        .map(|f| f.message.as_str())
        .collect();
    assert_eq!(
        named.len(),
        3,
        "lidar, imu, and gnss each declare no frame: {f:?}"
    );
    assert!(named.iter().any(|m| m.contains("`lidar`")), "{named:?}");
    // The camera did declare one, so it is not accused of anything.
    assert!(!named.iter().any(|m| m.contains("`cam`")), "{named:?}");
}

#[test]
fn a_rig_that_declares_no_frames_at_all_is_not_flagged_per_sensor() {
    // MF4 and CAN rigs record no coordinate frames *and* no transform tree. With no tree there is
    // no calibration to be missing from, so no sensor is accused — `autonomy.calibration-completeness`
    // reports the one real defect once. What this check owes the reader is the single dataset-scoped
    // note that it could not run, so a `world-model-ready` criterion is not met by its silence.
    let d = rig_with_frames(None, &[]);
    let f = autonomy::SensorFrameResolution.run(&d);
    assert_eq!(
        f.iter().map(|x| x.code.as_str()).collect::<Vec<_>>(),
        vec!["AUTONOMY.SENSOR_FRAME_UNCHECKED"],
        "one note about the check, and no accusation about any sensor"
    );
    assert_eq!(f[0].severity, Severity::Info);
    assert!(
        matches!(f[0].location, veridex_core::Location::Dataset),
        "dataset-scoped, so it cannot be charged once per sensor: {:?}",
        f[0].location
    );
}

#[test]
fn connectivity_abstains_when_no_camera_names_a_known_frame() {
    // Without a camera frame in the tree there is no reference to measure a path against, so no
    // stream is reported as *unrelated* to a camera. The undeclared-frame half still speaks.
    let d = rig_with_frames(Some(wired_rig()), &[("lidar", "lidar_top")]);
    let f = autonomy::SensorFrameResolution.run(&d);
    assert!(
        !f.iter()
            .any(|f| f.code == "AUTONOMY.SENSOR_FRAME_UNRELATED"),
        "{f:?}"
    );
}

#[test]
fn a_rig_with_no_transform_tree_is_left_to_the_calibration_check() {
    // "No tree at all" is one defect. `autonomy.calibration-completeness` reports it; charging it
    // again, once per sensor, would bury the single actionable line under five copies. That is the
    // rule, and it still holds — this check names no sensor here.
    //
    // What it may not do is stay *entirely* silent, because a readiness criterion is judged by its
    // own check's findings: `world-model-ready` signed "✓ every sensor's own frame resolves through
    // the tree to a camera" beside the failing calibration criterion, over a rig with no tree to
    // resolve through. One dataset-scoped note is not a second accusation.
    let d = rig_with_frames(None, &[("lidar", "lidar_top"), ("cam", "camera_front")]);
    let f = autonomy::SensorFrameResolution.run(&d);
    assert_eq!(
        f.iter().map(|x| x.code.as_str()).collect::<Vec<_>>(),
        vec!["AUTONOMY.SENSOR_FRAME_UNCHECKED"],
        "exactly one note, not one per sensor"
    );
    assert!(
        !f[0].message.contains("lidar") && !f[0].message.contains("cam"),
        "and it accuses no sensor: {}",
        f[0].message
    );
    assert!(autonomy::CalibrationCompleteness
        .run(&d)
        .iter()
        .any(|x| x.code == "AUTONOMY.CALIBRATION_INCOMPLETE"));
}

#[test]
fn the_disconnected_tree_is_reported_once_at_the_finest_granularity_available() {
    // When the sensors name their frames, the per-sensor check names the stranded one and the
    // episode-level component count stays quiet; when they do not, the episode-level report is the
    // only thing that can speak, so it does.
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![
            xf("lidar_mount", "lidar_top"),
            xf("base_link", "camera_front"),
        ],
        intrinsics: vec![intr("cam")],
    };

    let named = rig_with_frames(
        Some(cal.clone()),
        &[
            ("lidar", "lidar_top"),
            ("cam", "camera_front"),
            ("imu", "base_link"),
            ("gnss", "base_link"),
        ],
    );
    assert!(
        !autonomy::CalibrationCompleteness
            .run(&named)
            .iter()
            .any(|x| x.message.contains("disconnected")),
        "the per-sensor check has this one"
    );

    let unnamed = rig_with_calibration(Some(cal));
    assert!(
        autonomy::CalibrationCompleteness
            .run(&unnamed)
            .iter()
            .any(|x| x.message.contains("disconnected")),
        "with no sensor frames, the episode-level report is all there is"
    );
}

/// A disconnected tree: `{lidar_mount, lidar_top}` apart from `{base_link, camera_front, imu_link,
/// gnss_link}`.
fn split_rig() -> veridex_core::cdm::Calibration {
    veridex_core::cdm::Calibration {
        transforms: vec![
            xf("lidar_mount", "lidar_top"),
            xf("base_link", "camera_front"),
            xf("base_link", "imu_link"),
            xf("base_link", "gnss_link"),
        ],
        intrinsics: vec![intr("cam")],
    }
}

/// Whether either autonomy calibration check says anything at all about `d`.
fn any_calibration_finding(d: &Dataset) -> Vec<String> {
    let mut codes: Vec<String> = autonomy::CalibrationCompleteness
        .run(d)
        .iter()
        .map(|f| f.code.clone())
        .collect();
    codes.extend(
        autonomy::SensorFrameResolution
            .run(d)
            .iter()
            .map(|f| f.code.clone()),
    );
    codes
}

#[test]
fn a_disconnected_tree_is_never_reported_by_neither_check() {
    // The supersession hazard, as four concrete rig shapes. `calibration-completeness` may only stay
    // silent about a broken tree when `sensor-frame-resolution` can actually name the stranded
    // sensors. Every shape below defeats one of the successor's preconditions, so the episode-level
    // report has to survive — a break reported by NEITHER check is the worst possible outcome, worse
    // than reporting it twice.
    let shapes: &[(&str, &[(&str, &str)])] = &[
        // (a) the stranded sensor is the one that declares no frame.
        (
            "stranded sensor declares no frame",
            &[
                ("cam", "camera_front"),
                ("imu", "imu_link"),
                ("gnss", "gnss_link"),
            ],
        ),
        // (b) no camera frame, so the connectivity half has nothing to measure against.
        (
            "no camera frame to anchor connectivity",
            &[
                ("lidar", "lidar_top"),
                ("imu", "imu_link"),
                ("gnss", "gnss_link"),
            ],
        ),
        // (c) the camera names a frame the tree does not know.
        (
            "camera frame unknown to the tree",
            &[
                ("lidar", "lidar_top"),
                ("cam", "camera_unlisted"),
                ("imu", "imu_link"),
                ("gnss", "gnss_link"),
            ],
        ),
    ];
    for (name, frames) in shapes {
        let d = rig_with_frames(Some(split_rig()), frames);
        let codes = any_calibration_finding(&d);
        assert!(
            !codes.is_empty(),
            "{name}: the disconnected tree must be reported by someone, got nothing"
        );
    }
}

#[test]
fn a_rig_with_no_camera_at_all_still_reports_a_broken_tree() {
    // (d) A LiDAR-only rig has no reprojection target, so the per-sensor check cannot speak about
    // connectivity at all — the episode-level report is the only warning there is.
    let ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 1_000_000_000),
        ],
    );
    let mut d = dataset(vec![ep]);
    d.calibration = Some(split_rig());
    for s in &mut d.episodes[0].streams {
        s.frame_id = match s.name.as_str() {
            "lidar" => Some("lidar_top".into()),
            "imu" => Some("imu_link".into()),
            "gnss" => Some("gnss_link".into()),
            _ => None,
        };
    }
    assert!(
        autonomy::CalibrationCompleteness
            .run(&d)
            .iter()
            .any(|f| f.message.contains("disconnected")),
        "a camera-less rig's broken tree is still reported"
    );
}

#[test]
fn a_rig_of_ten_thousand_sensors_still_resolves_its_frames() {
    // Nothing caps how many channels a bag may declare, so the number of cameras and the number of
    // point-cloud sensors on one episode are both counts the input file chooses. The check tested
    // each spatial sensor's frame against a `Vec` of camera frames — their product — and built the
    // reachable set by walking the whole transform tree once per camera. A log of 5,000 image topics
    // beside 5,000 LiDAR topics is legal and made both quadratic.
    let mut gnss = rig_stream("gnss", Modality::Gnss, 1_000_000_000);
    gnss.frame_id = Some("gnss_link".to_string());
    let mut imu = rig_stream("imu", Modality::Imu, 1_000_000_000);
    imu.frame_id = Some("imu_link".to_string());
    let mut streams = vec![gnss, imu];
    let mut transforms = vec![
        xf("base_link", "lidar_mount"),
        xf("base_link", "gnss_link"),
        xf("base_link", "imu_link"),
    ];
    for i in 0..5_000u32 {
        let mut cam = rig_stream(&format!("cam{i}"), Modality::Video, 1_000_000_000);
        cam.frame_id = Some(format!("cam{i}_link"));
        streams.push(cam);
        transforms.push(xf("base_link", &format!("cam{i}_link")));
        // The LiDARs hang off a mount that *is* joined to `base_link`, so every one of them
        // resolves — the expensive path, where no early exit hides the cost.
        let mut lidar = rig_stream(&format!("lidar{i}"), Modality::PointCloud, 1_000_000_000);
        lidar.frame_id = Some("lidar_mount".to_string());
        streams.push(lidar);
    }
    let mut d = dataset(vec![episode(0, streams)]);
    d.calibration = Some(veridex_core::cdm::Calibration {
        transforms,
        intrinsics: vec![intr("cam0")],
    });

    let started = std::time::Instant::now();
    let f = autonomy::SensorFrameResolution.run(&d);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "neither the frame test nor the reachability walk may scale with the product of two counts \
         the file chooses"
    );
    assert!(
        f.is_empty(),
        "and the rig is correctly wired, so nothing is reported: {:?}",
        f.iter().take(3).collect::<Vec<_>>()
    );
}

#[test]
fn one_mis_stamped_sensor_is_one_finding_however_many_episodes_it_spans() {
    // The calibration is dataset-level and stream names repeat per episode, so a 50-episode drive log
    // with one mis-stamped LiDAR is one defect — not fifty error-severity copies of it.
    let episodes: Vec<_> = (0..50)
        .map(|i| {
            episode(
                i,
                vec![
                    rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
                    rig_stream("gnss", Modality::Gnss, 1_000_000_000),
                    rig_stream("imu", Modality::Imu, 1_000_000_000),
                    rig_stream("cam", Modality::Video, 1_000_000_000),
                ],
            )
        })
        .collect();
    let mut d = dataset(episodes);
    d.calibration = Some(wired_rig());
    for ep in &mut d.episodes {
        for s in &mut ep.streams {
            s.frame_id = match s.name.as_str() {
                "lidar" => Some("lidar_top_v2".into()), // the one defect
                "cam" => Some("camera_front".into()),
                "imu" => Some("imu_link".into()),
                "gnss" => Some("gnss_link".into()),
                _ => None,
            };
        }
    }
    let f = autonomy::SensorFrameResolution.run(&d);
    assert_eq!(f.len(), 1, "one defect, one finding: {:?}", f.len());
    assert_eq!(f[0].code, "AUTONOMY.SENSOR_FRAME_UNKNOWN");
}

#[test]
fn a_bus_signal_is_not_asked_to_reach_the_camera() {
    // A CAN signal is a scalar, never projected into an image, and an ego-pose frame is joined to the
    // body dynamically rather than by the static TF tree. Demanding a static chain from either would
    // flag honest rigs — a decoded DBC alone can contribute dozens of `CanSignal` streams.
    let ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("cam", Modality::Video, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 1_000_000_000),
            rig_stream("vehicle_speed", Modality::CanSignal, 1_000_000_000),
            rig_stream("odom", Modality::EgoPose, 1_000_000_000),
        ],
    );
    let mut d = dataset(vec![ep]);
    d.calibration = Some(wired_rig());
    for s in &mut d.episodes[0].streams {
        s.frame_id = match s.name.as_str() {
            "lidar" => Some("lidar_top".into()),
            "cam" => Some("camera_front".into()),
            "imu" => Some("imu_link".into()),
            "vehicle_speed" => Some("chassis".into()), // never in a TF tree
            "odom" => Some("odom".into()),             // joined dynamically, not statically
            _ => None,
        };
    }
    assert!(
        autonomy::SensorFrameResolution.run(&d).is_empty(),
        "a bus signal and an ego-pose frame are not reprojection targets"
    );
}

#[test]
fn an_enormous_episode_index_span_is_summarized_not_enumerated() {
    // Both bounds come from the file, so their span is attacker-controlled. Two episodes numbered
    // `0` and `u64::MAX` made this check walk `0..=u64::MAX` and collect the misses into a `Vec`:
    // not a slow check, a process that never returned and allocated until it was killed. Two lines
    // of a LeRobot `meta/episodes.jsonl` are enough to write it. The gap *count* is arithmetic on
    // the bounds and never needs the misses materialized.
    let d = dataset(vec![
        episode(0, vec![stream("a", "c", None, &[0, 1])]),
        episode(u64::MAX, vec![stream("a", "c", None, &[0, 1])]),
    ]);
    let started = std::time::Instant::now();
    let f = structural::EpisodeContinuity.run(&d);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "the check must not walk the span"
    );
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STRUCTURAL.EPISODE_INDEX_GAP");
    // u64::MAX - 0 - 1 = 18446744073709551614 missing, reported by count.
    assert!(
        f[0].message.contains("18446744073709551614 are missing"),
        "{}",
        f[0].message
    );
    // And it still names the first few, so the message stays actionable on an ordinary gap.
    assert!(f[0].message.contains("1, 2, 3"), "{}", f[0].message);
}

#[test]
fn an_ordinary_index_gap_is_still_reported_exactly() {
    let d = dataset(vec![
        episode(0, vec![stream("a", "c", None, &[0, 1])]),
        episode(1, vec![stream("a", "c", None, &[0, 1])]),
        episode(3, vec![stream("a", "c", None, &[0, 1])]),
    ]);
    let f = structural::EpisodeContinuity.run(&d);
    assert_eq!(f.len(), 1);
    assert!(
        f[0].message.contains("1 are missing: 2"),
        "{}",
        f[0].message
    );
    // Every missing index is already listed, so nothing is left over to count.
    assert!(!f[0].message.contains("more"), "{}", f[0].message);
}

#[test]
fn an_impossible_statistic_is_still_impossible_at_a_large_magnitude() {
    // The rounding slack scales with the magnitude of the values, which is right — and uncapped it
    // grew until it swallowed the quantity it was guarding. At values around 1e9 (nanosecond stamps
    // carried as a feature, GPS in millimetres, encoder counts) it was 1000 units, so a channel
    // 100 wide got a tolerance ten times its own range and both impossibility rules went inert.
    let d = dataset(vec![episode(
        0,
        vec![
            // std 900 against a Popoviciu bound of 50 — eighteen times impossible.
            stream_with_stats("std", stats(1e9, 1e9 + 100.0, 1e9 + 50.0, 900.0)),
            // a mean sitting 800 units outside its own [min, max].
            stream_with_stats("mean", stats(1e9, 1e9 + 100.0, 1e9 + 900.0, 10.0)),
        ],
    )]);
    let found = statistical::RangeSanity.run(&d);
    let codes: Vec<&str> = found.iter().map(|f| f.code.as_str()).collect();
    assert!(
        codes.contains(&"STATISTICAL.STD_IMPLAUSIBLE"),
        "an 18x-impossible std must be caught at any scale: {codes:?}"
    );
    assert!(
        codes.contains(&"STATISTICAL.MEAN_OUT_OF_RANGE"),
        "a mean outside its own range must be caught at any scale: {codes:?}"
    );
}

#[test]
fn a_non_finite_rail_is_not_reported_as_saturation() {
    // `NaN == NaN` is false, so a NaN-railed stream slipped past the "both rails are the same"
    // guard and was reported as "90% of values sit exactly at its minimum (NaN)" — a saturation
    // claim about a value that is not a value. Non-finites belong to the non-finite check.
    let d = dataset(vec![episode(
        0,
        vec![stream_with_saturation(
            "s",
            1000,
            900,
            0,
            f64::NAN,
            f64::NAN,
        )],
    )]);
    assert!(statistical::Saturation::default().run(&d).is_empty());
}

#[test]
fn an_astronomical_z_score_is_not_printed_in_full() {
    // A std of `f64::MIN_POSITIVE` clears the `std <= 0` guard and gives a z around 2.2e307, which
    // `{z:.1}` expanded to 310 digits — into the message, the JSON, the SARIF, and the certificate.
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats(
            "s",
            stats(0.0, 1.0, 0.5, f64::MIN_POSITIVE),
        )],
    )]);
    let f = statistical::ExtremeOutlier::default().run(&d);
    assert_eq!(f.len(), 1);
    assert!(
        f[0].message.len() < 200,
        "message is {} chars: {}",
        f[0].message.len(),
        f[0].message
    );
    assert!(f[0].message.contains("e307"), "{}", f[0].message);
}

#[test]
fn a_two_frame_stream_does_not_grant_a_ten_second_sync_allowance() {
    // The span-comparison checks widen their tolerance by the sampling period, because a stream
    // sampling every T cannot resolve the window better than T. With a single interval there is no
    // cadence to take a median of: a stream whose only two frames sit at 0 s and 10 s reported a
    // ten-second "period", and the allowance built from it (`tolerance + max(period)`) was wide
    // enough that no drift of any size could be reported — while a sensor that fired twice and died
    // is exactly what these checks exist to catch.
    let mut lidar = stream("lidar", "rig", None, &[0, 10_000_000_000]);
    lidar.modality = Modality::PointCloud;
    let ticks: Vec<i64> = (0..1000).map(|i| i * 1_000_000).collect();
    let mut imu = stream("imu", "rig", None, &ticks);
    imu.modality = Modality::Imu;
    let mut gnss = stream("gnss", "rig", None, &ticks);
    gnss.modality = Modality::Gnss;
    let d = dataset(vec![episode(0, vec![lidar, imu, gnss])]);

    let f = autonomy::RigSync::default().run(&d);
    assert_eq!(
        f.len(),
        1,
        "a sensor spanning 10 s against sensors spanning 1 s is a nine-second drift: {f:?}"
    );
    assert_eq!(f[0].code, "AUTONOMY.RIG_SYNC");
}

#[test]
fn a_non_finite_ego_pose_is_reported_rather_than_hiding_a_teleport() {
    // `dist` is NaN if any coordinate is, and `NaN > max_speed` is false — so the step was neither
    // flagged nor mentioned, and the NaN poisoned both pairs it touched. This trajectory hides a
    // genuine 10 km/s jump in its third pose.
    let mut d = dataset(vec![episode(0, vec![stream("a", "c", None, &[0, 1])])]);
    d.episodes[0].ego_poses = Some(vec![
        ego_pose(0, [0.0, 0.0, 0.0]),
        ego_pose(1_000_000_000, [f64::NAN, 0.0, 0.0]),
        ego_pose(2_000_000_000, [10_000.0, 0.0, 0.0]),
    ]);
    let f = autonomy::EgoPoseContinuity::default().run(&d);
    assert!(
        f.iter().any(|f| f.code == "AUTONOMY.EGO_POSE_NON_FINITE"),
        "the unmeasurable steps must be named, not passed over: {f:?}"
    );
}

fn ego_pose(ts: i64, translation: [f64; 3]) -> veridex_core::cdm::EgoPose {
    veridex_core::cdm::EgoPose {
        ts,
        pose: veridex_core::cdm::Pose {
            translation,
            rotation: [0.0, 0.0, 0.0, 1.0],
        },
    }
}

#[test]
fn a_family_that_could_not_measure_anything_says_so() {
    // The failure this guards: a container whose payload is fingerprinted without being interpreted
    // leaves every statistical check at its `let Some(..) else { continue }`, producing nothing — and a CAN log with a wheel speed pinned at its rail for 70% of the
    // recording reported `data 100`, with the certificate listing all five statistical checks under
    // `checks_run` and no categories skipped.
    let d = dataset(vec![episode(0, vec![stream("speed", "c", None, &[0, 1])])]);
    let f = statistical::ValueMeasurability.run(&d);
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "STATISTICAL.UNMEASURED_VALUES");
    assert_eq!(f[0].severity, Severity::Info);
    assert!(f[0].message.contains("speed"), "{}", f[0].message);

    // A stream whose values *were* summarized is not accused of anything...
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats("s", stats(0.0, 1.0, 0.5, 0.1))],
    )]);
    assert!(statistical::ValueMeasurability.run(&d).is_empty());
}

#[test]
fn recomputed_without_stored_is_reported_as_a_narrower_gap() {
    // HDF5 and Zarr recompute statistics but publish none of their own, so the two checks that
    // compare the source's summary against its data can never fire on them. The recomputed checks
    // still ran, so this is a different — and smaller — statement than "nothing was measured".
    let mut s = stream("s", "c", None, &[0, 1]);
    s.observed_stats = Some(veridex_core::cdm::StreamStats {
        min: 0.0,
        max: 1.0,
        mean: 0.5,
        std: 0.1,
    });
    let d = dataset(vec![episode(0, vec![s])]);
    let f = statistical::ValueMeasurability.run(&d);
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "STATISTICAL.NO_STORED_STATS");
}

#[test]
fn a_hashless_stream_disables_the_content_checks_and_the_report_says_which() {
    // A LeRobot video feature's pixels live outside the Parquet, so its frames carry no hash — and
    // `duplicate-episode` aborts the whole episode signature if any frame of any stream lacks one.
    // One video feature, the ordinary layout of a real dataset, made two byte-identical episodes
    // undetectable, and `stuck-stream` (which only looks at Video streams) never ran at all.
    let mut cam = stream("observation.images.top", "c", None, &[0, 1]);
    cam.modality = Modality::Video;
    for f in &mut cam.frames {
        f.value_ref.content_hash = None;
    }
    let d = dataset(vec![episode(0, vec![cam])]);

    // The content checks are silent, as designed — and that silence is now stated.
    assert!(structural::DuplicateEpisode.run(&d).is_empty());
    assert!(structural::StuckStream.run(&d).is_empty());
    // The one-episode dataset also draws the check's other disclosure, so select by code.
    let all = structural::ContentMeasurability.run(&d);
    let f = all
        .iter()
        .find(|f| f.code == "STRUCTURAL.UNFINGERPRINTED_CONTENT")
        .unwrap_or_else(|| panic!("{all:?}"));
    assert_eq!(f.severity, Severity::Info);
    assert!(
        f.message
            .contains("no episode carries a single fully fingerprinted stream"),
        "the dataset-wide consequence must be stated, not inferred: {}",
        f.message
    );

    // The shape a real LeRobot dataset actually has: a hashless video feature *beside* fingerprinted
    // Parquet streams. Requiring every stream to be hashed made one video feature disable exact
    // duplicate detection over the whole corpus — so two byte-identical episodes went unreported on
    // precisely the datasets the check exists for. Now the video is set aside and the rest compared.
    let hashed_frames = |name: &str| {
        let mut s = stream(name, "c", None, &[0, 1]);
        for (i, f) in s.frames.iter_mut().enumerate() {
            f.value_ref.content_hash = Some([i as u8; 32]);
        }
        s
    };
    let lerobot_episode = |index: u64| {
        let mut cam = stream("observation.images.top", "c", None, &[0, 1]);
        cam.modality = Modality::Video;
        for f in &mut cam.frames {
            f.value_ref.content_hash = None;
        }
        episode(index, vec![hashed_frames("observation.state"), cam])
    };
    let d = dataset(vec![lerobot_episode(0), lerobot_episode(1)]);
    let dups = structural::DuplicateEpisode.run(&d);
    assert_eq!(dups.len(), 1, "{dups:#?}");
    // The claim states what it could not see, rather than resting on evidence the reader has no way
    // to check.
    assert!(
        dups[0]
            .message
            .contains("1 stream(s) carry no content fingerprint"),
        "{}",
        dups[0].message
    );
    assert!(
        dups[0].message.contains("(observation.images.top)"),
        "{}",
        dups[0].message
    );
    // Two episodes that differ only in the hashed stream are still not duplicates.
    let mut different = lerobot_episode(1);
    different.streams[0].frames[1].value_ref.content_hash = Some([9u8; 32]);
    let d = dataset(vec![lerobot_episode(0), different]);
    assert!(structural::DuplicateEpisode.run(&d).is_empty());
    // The disclosure now says the check ran on partial evidence rather than not at all.
    let note = structural::ContentMeasurability
        .run(&d)
        .into_iter()
        .find(|f| f.code == "STRUCTURAL.UNFINGERPRINTED_CONTENT")
        .expect("the hashless video is still disclosed");
    assert!(
        note.message
            .contains("still ran, comparing the streams that are fingerprinted"),
        "{}",
        note.message
    );

    // A fully fingerprinted dataset is not accused of anything on this count. (It carries the
    // check's other disclosure, because one episode is too few to compare episodes — a different
    // fact about a different absence.)
    let hashed = |name: &str| {
        let mut s = stream(name, "c", None, &[0, 1]);
        for (i, f) in s.frames.iter_mut().enumerate() {
            f.value_ref.content_hash = Some([i as u8; 32]);
        }
        s
    };
    let d = dataset((0..4u64).map(|i| episode(i, vec![hashed("a")])).collect());
    assert!(structural::ContentMeasurability.run(&d).is_empty());
}

#[test]
fn a_jittery_but_complete_stream_is_not_accused_of_dropping_frames() {
    // A frame is counted as dropped when an interval sits near a *multiple* of the median cadence.
    // With the window at ±0.25 and the abstention gate at CV 0.5, ordinary jitter walked into that
    // window often enough to accumulate a 6-7% "drop rate" on a stream where nothing was dropped —
    // both inside the zone the gate declared honest. Deterministic pseudo-jitter here, so the test
    // measures the check rather than a random draw.
    let mut ts = Vec::new();
    let mut t: i64 = 0;
    let (mut a, mut b) = (12_345u64, 6_789u64);
    for _ in 0..401 {
        ts.push(t);
        // Two counters beating against each other: a stable, reproducible spread around 100 ms with
        // no drops of any kind.
        a = a
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        b = b.wrapping_mul(2862933555777941757).wrapping_add(3037000493);
        let jitter = ((a >> 33) % 90_000_000) as i64 - ((b >> 33) % 90_000_000) as i64;
        t += (100_000_000 + jitter / 2).max(1_000_000);
    }

    let mut lidar = stream("lidar", "rig", None, &ts);
    lidar.modality = Modality::PointCloud;
    let mut imu = stream("imu", "rig", None, &ts);
    imu.modality = Modality::Imu;
    let mut gnss = stream("gnss", "rig", None, &ts);
    gnss.modality = Modality::Gnss;
    let d = dataset(vec![episode(0, vec![lidar, imu, gnss])]);

    let f = autonomy::SequenceComplete::default().run(&d);
    assert!(
        f.is_empty(),
        "nothing was dropped, so nothing may be reported: {f:?}"
    );
}

#[test]
fn a_stream_that_really_dropped_frames_is_still_caught() {
    // The other side of the same tuning: narrowing the window must not blind the check. A steady
    // 100 ms cadence with every fifth frame removed is a 20% drop rate.
    let ts: Vec<i64> = (0..400)
        .filter(|i| i % 5 != 0)
        .map(|i| i as i64 * 100_000_000)
        .collect();
    let mut lidar = stream("lidar", "rig", None, &ts);
    lidar.modality = Modality::PointCloud;
    let steady: Vec<i64> = (0..400).map(|i| i as i64 * 100_000_000).collect();
    let mut imu = stream("imu", "rig", None, &steady);
    imu.modality = Modality::Imu;
    let mut gnss = stream("gnss", "rig", None, &steady);
    gnss.modality = Modality::Gnss;
    let d = dataset(vec![episode(0, vec![lidar, imu, gnss])]);

    let f = autonomy::SequenceComplete::default().run(&d);
    assert!(
        f.iter()
            .any(|f| f.code == "AUTONOMY.SEQUENCE_COMPLETE" && f.message.contains("lidar")),
        "a real 20% drop rate must still be reported: {f:?}"
    );
}

/// A constant element 0 must not hide a corrupt range on a higher dimension.
///
/// `evaluate` orders its rules "the numbers are corrupt" first and "the numbers are fine but
/// degenerate" last, because later rules restate the same defect. That reasoning holds within one
/// dimension's stats — but the scan ran element 0 first and kept the *first* firing rule across the
/// whole chain. A locked DoF or a gripper at rest is constant, which is the ordinary case in robot
/// data, so its `DEGENERATE` warning fired and the per-dimension arrays were never examined.
///
/// Because max severity drives the run's status, the dataset came back pass-with-warnings instead
/// of fail, and the score deducted a warning rather than an error.
#[test]
fn a_constant_first_dimension_does_not_suppress_an_inverted_range_above_it() {
    let mut s = stream_with_stats("action", stats(0.0, 0.0, 0.0, 0.0));
    s.dim_stats = Some(vec![
        veridex_core::cdm::DimStats {
            dim: 0,
            stats: stats(0.0, 0.0, 0.0, 0.0),
        },
        veridex_core::cdm::DimStats {
            dim: 3,
            stats: stats(5.0, -5.0, 0.0, 1.0),
        },
    ]);
    let d = dataset(vec![episode(0, vec![s])]);

    let f = statistical::RangeSanity.run(&d);
    assert_eq!(f.len(), 1);
    assert_eq!(
        f[0].code, "STATISTICAL.RANGE_INVERTED",
        "the inverted range on dim 3 outranks a constant element 0, got {}: {}",
        f[0].code, f[0].message
    );
    assert_eq!(f[0].severity, Severity::Error);
}

/// `extreme-outlier` promises to scan every dimension. It read only `observed_dim_stats` — Veridex's
/// own recompute — and fell back to element 0 when that was absent.
///
/// Under `--metadata-only` nothing is recomputed: only the source's stored `dim_stats` exist. So the
/// check the docs list as covering "every stored-statistics check" quietly examined one joint of
/// seven. `range-sanity` consults `dim_stats` already, so the two stored-stats checks disagreed on
/// what they read.
#[test]
fn extreme_outlier_scans_the_sources_stored_per_dimension_stats() {
    let mut s = stream_with_stats("action", stats(-1.0, 1.0, 0.0, 0.5));
    s.dim_stats = Some(vec![
        veridex_core::cdm::DimStats {
            dim: 0,
            stats: stats(-1.0, 1.0, 0.0, 0.5),
        },
        // A ~1000σ spike in the gripper, present only in the stored arrays.
        veridex_core::cdm::DimStats {
            dim: 6,
            stats: stats(0.0, 1000.0, 0.1, 1.0),
        },
    ]);
    let d = dataset(vec![episode(0, vec![s])]);

    let f = statistical::ExtremeOutlier::default().run(&d);
    assert_eq!(
        f.len(),
        1,
        "the spike lives in the stored per-dimension stats, which a metadata-only run is all that \
         exists: {f:?}"
    );
    assert_eq!(f[0].code, "STATISTICAL.OUTLIER");
    assert!(
        f[0].message.contains("dimension 6"),
        "the finding must name the outlying dimension: {}",
        f[0].message
    );
}

/// The same invariant where the primary sort key *ties*, which is the case that was untested.
///
/// `canonicalize_order`'s own comment says episodes and streams tie-break on full content "because
/// neither `index` nor `name` is guaranteed unique — duplicates of both are faults Veridex reports,
/// so the ordering cannot assume they are absent". Every existing order-independence test used
/// distinct indices and distinct names, so the primary key alone decided and the tie-break never
/// ran. A mutation audit deleted both tie-breaks and all 692 tests passed.
///
/// That matters because the encoder sorts independently, with the tie-breaks intact. So the hash
/// stays order-independent while the *checks* — which read the canonicalized sequence — see a
/// different order for the same bytes. Two datasets share a content hash and produce different
/// verdicts, which is precisely what would let a certificate attest a hash that also matches a
/// dataset that fails.
#[test]
fn canonical_order_is_total_when_the_primary_key_ties() {
    let build = |episodes: Vec<Episode>| {
        let mut d = dataset(episodes);
        d.canonicalize_order();
        d
    };
    let engine = veridex_core::checks::default_engine().unwrap();
    let run = |d: &Dataset| {
        let v = engine.run(d, veridex_core::content_hash(d), &Default::default());
        (
            v.result_content_hash.clone(),
            veridex_core::render_json(&v, None),
        )
    };

    // Two episodes sharing an index, and within one of them two streams sharing a name — both
    // faults Veridex reports, so both must still order totally.
    let dup_a = episode(
        0,
        vec![
            shaped("action", Some("float32"), Some(vec![6]), &[0]),
            shaped("action", Some("int32"), Some(vec![9]), &[0, 1]),
        ],
    );
    let dup_b = episode(
        0,
        vec![shaped("action", Some("float64"), Some(vec![7]), &[0])],
    );

    let forward = build(vec![dup_a.clone(), dup_b.clone()]);
    let reversed = build(vec![dup_b, dup_a]);

    assert_eq!(
        veridex_core::content_hash(&forward),
        veridex_core::content_hash(&reversed),
        "the encoder's order must not depend on input order when indices tie"
    );
    let (hash_f, json_f) = run(&forward);
    let (hash_r, json_r) = run(&reversed);
    assert_eq!(
        hash_f, hash_r,
        "the verdict hash must not depend on input order when indices tie"
    );
    assert_eq!(
        json_f, json_r,
        "the whole report must not depend on input order when indices tie"
    );
}

/// `STATISTICAL.NEGATIVE_STD` is declared by the check and was produced by no test.
///
/// The only fixture with a negative standard deviation also set a NaN, and the non-finite rule
/// returns first — so the rule could be deleted outright and the suite stayed green. A standard
/// deviation is a root of a sum of squares and cannot be negative; one that is means the stored
/// statistics were written by something that was not measuring the data.
#[test]
fn a_negative_standard_deviation_is_reported_on_its_own() {
    // Every number finite, so nothing earlier in the rule order can claim this first.
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats("action", stats(-1.0, 1.0, 0.0, -3.0))],
    )]);

    let f = statistical::RangeSanity.run(&d);
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "STATISTICAL.NEGATIVE_STD");
}

/// Per-episode statistics must each report, while dataset-level ones still collapse to one finding.
///
/// The five stored-statistics checks deduped on stream name across the whole dataset, on the stated
/// premise that "the adapter recomputes one summary per stream (dataset-level)". That is true for
/// LeRobot and false for HDF5 and Zarr, which build a fresh accumulator per episode group — so
/// those numbers are genuinely per-episode facts, and reporting only the first affected episode
/// dropped the rest, including episodes carrying worse defects than the one reported.
///
/// Keying the dedupe on the measured values rather than the name gets both behaviors from one rule.
#[test]
fn distinct_per_episode_statistics_each_report_while_identical_ones_collapse() {
    let sat = |at_max: u64| veridex_core::cdm::Saturation {
        sample_count: 100,
        at_min: 0,
        at_max,
        min: -1.0,
        max: 1.0,
        dim: 0,
    };
    let with_sat = |at_max: u64| {
        let mut s = stream("action", "c", None, &[0, 1]);
        s.observed_saturation = Some(sat(at_max));
        s
    };

    // Three episodes, each measured separately, each pinned at a different rate — the HDF5/Zarr
    // shape. All three are distinct defects at distinct locations.
    let per_episode = dataset(vec![
        episode(0, vec![with_sat(90)]),
        episode(1, vec![with_sat(95)]),
        episode(2, vec![with_sat(99)]),
    ]);
    let f = statistical::Saturation::default().run(&per_episode);
    assert_eq!(
        f.len(),
        3,
        "each episode's own measurement is its own defect to fix: {f:?}"
    );

    // The same stream, same dataset-level summary attached to every episode — the LeRobot shape.
    // One fact, so one finding, exactly as before.
    let dataset_level = dataset(vec![
        episode(0, vec![with_sat(90)]),
        episode(1, vec![with_sat(90)]),
        episode(2, vec![with_sat(90)]),
    ]);
    let f = statistical::Saturation::default().run(&dataset_level);
    assert_eq!(
        f.len(),
        1,
        "one dataset-level measurement is one finding, not one per episode: {f:?}"
    );
}

// ---- boundaries a mutation sweep found unpinned ----
//
// Each test below kills a relational mutant: flipping one `>=` to `>` (or `<=` to `<`) in a check
// left the whole suite green, which means the boundary itself — the run of exactly the threshold
// length, the z-score exactly at it, the interval of exactly zero — was never exercised. A threshold
// no test stands on is a threshold that can move by one without anyone noticing.

/// A run of exactly `STUCK_RUN` frames is a freeze. The constant is the *minimum* run that counts,
/// and one frame under it (tested above) is a hiccup; both sides of that line matter.
#[test]
fn a_stuck_run_of_exactly_the_threshold_is_flagged() {
    let exactly = structural::StuckStream::STUCK_RUN;
    let mut contents: Vec<u8> = vec![9; exactly];
    contents.extend([1, 2, 3]); // distinct frames after, so the run is exactly the threshold
    let cam = stream_with_content("camera", Modality::Video, &contents);
    let f = structural::StuckStream.run(&dataset(vec![episode(0, vec![cam])]));
    assert_eq!(f.len(), 1, "a run of exactly {exactly} is a freeze");
    assert!(f[0].message.contains(&exactly.to_string()));
}

/// A stream present in *every* episode is consistent, and must produce nothing. The check counts
/// episodes it appears in against the total, and "appears in all of them" is exactly the boundary.
#[test]
fn a_stream_in_every_episode_is_not_reported_as_missing() {
    let d = dataset(vec![
        episode(0, vec![stream("s", "c", None, &[0, 1])]),
        episode(1, vec![stream("s", "c", None, &[0, 1])]),
        episode(2, vec![stream("s", "c", None, &[0, 1])]),
    ]);
    assert!(
        structural::StreamPresence.run(&d).is_empty(),
        "a stream in all three episodes is missing from none of them"
    );
}

/// The z-score threshold is inclusive: a value sitting exactly on it is an outlier. Documented as
/// "z >= threshold", and a run of the catalog with the comparison loosened by one boundary reported
/// nothing different.
#[test]
fn a_z_score_exactly_at_the_threshold_is_an_outlier() {
    let check = statistical::ExtremeOutlier::default();
    let z = check.z_threshold;
    // mean 0, std 1 → the maximum's z is its own value.
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats("state", stats(-1.0, z, 0.0, 1.0))],
    )]);
    let f = check.run(&d);
    assert_eq!(f.len(), 1, "z exactly at the threshold is an outlier");
    assert_eq!(f[0].code, "STATISTICAL.OUTLIER");
    // And one hair under it is not.
    let under = dataset(vec![episode(
        0,
        vec![stream_with_stats("state", stats(-1.0, z - 0.001, 0.0, 1.0))],
    )]);
    assert!(check.run(&under).is_empty());
}

/// A repeated timestamp is an interval of exactly zero, which makes a coefficient of variation
/// meaningless — the stream is non-monotonic, which is `TEMPORAL.NON_MONOTONIC`'s finding, not
/// jitter's. Without the boundary the same frames report irregular *timing* on top of it, which
/// sends a reader after a clock problem that is really a duplicated frame.
#[test]
fn a_repeated_timestamp_makes_jitter_abstain_rather_than_report_irregular_timing() {
    // Six 100 ns intervals and two of zero: enough spread that jitter would fire if zeros counted.
    let ts = [0, 100, 200, 300, 400, 500, 600, 600, 600];
    let d = dataset(vec![episode(0, vec![stream("s", "c", None, &ts)])]);
    assert!(
        temporal::Jitter::default().run(&d).is_empty(),
        "a zero interval is a monotonicity defect, not a jitter measurement"
    );
    // The defect itself is still reported, by the check that owns it.
    assert!(!temporal::Monotonicity.run(&d).is_empty());
}

/// A declared rate of exactly zero is a corrupt declaration (`TEMPORAL.INVALID_RATE`'s finding), not
/// a baseline for other episodes to be compared against. Treated as one, every honest episode after
/// it is reported as disagreeing with a rate nobody declared.
#[test]
fn a_declared_rate_of_zero_is_not_a_baseline_for_the_other_episodes() {
    let d = dataset(vec![
        episode(0, vec![stream("s", "c", Some(0.0), &[0, 1])]),
        episode(1, vec![stream("s", "c", Some(10.0), &[0, 1])]),
        episode(2, vec![stream("s", "c", Some(10.0), &[0, 1])]),
    ]);
    assert!(
        temporal::RateConsistency.run(&d).is_empty(),
        "the two episodes that agree with each other must not be flagged against a zero"
    );
}

/// An episode with no measurable span contributes no duration at all, so it neither forms the
/// baseline nor is compared against it. Three empty episodes beside two real ones leave too few
/// durations for a baseline, and the real ones are not reported as the anomaly.
#[test]
fn an_episode_with_no_span_contributes_no_duration() {
    let zero = |index: u64| {
        let mut ep = episode(index, vec![stream("s", "c", None, &[0, 0])]);
        ep.start_ts = Some(0);
        ep.end_ts = Some(0);
        ep
    };
    let real = |index: u64| {
        let mut ep = episode(index, vec![stream("s", "c", None, &[0, 1])]);
        ep.start_ts = Some(0);
        ep.end_ts = Some(1_000_000_000);
        ep
    };
    let d = dataset(vec![zero(0), zero(1), zero(2), real(3), real(4)]);
    assert!(
        d.episodes[0].duration_ns().is_none(),
        "a zero span is not a duration of zero; it is no measurement"
    );
    assert!(
        temporal::EpisodeDuration::default().run(&d).is_empty(),
        "two durations are not a baseline, and the empty episodes are not one either"
    );
}

/// Two ego poses on the same timestamp are a monotonicity fault, not a teleport: the distance
/// between them divided by a zero interval is infinite speed, and an infinite speed clears any
/// tolerance. Without the guard a duplicated pose message — which a recorder replaying a queue
/// writes — reports the vehicle jumping at the speed of light.
#[test]
fn two_ego_poses_on_one_timestamp_are_not_an_infinite_speed() {
    let poses = vec![
        ego(0, 0.0, 0.0),
        ego(100_000_000, 0.1, 0.0),
        // The same instant, two metres apart: dt is exactly zero.
        ego(100_000_000, 2.1, 0.0),
        ego(200_000_000, 2.2, 0.0),
    ];
    let f = autonomy::EgoPoseContinuity::default().run(&dataset(vec![rig_episode_with_ego(poses)]));
    assert!(
        f.is_empty(),
        "a zero interval is not a measurement of speed: {f:#?}"
    );
}

/// A constant stream has a standard deviation of zero, and every z-score over it is infinite. That
/// is `STATISTICAL.DEGENERATE_STREAM`'s finding — a stuck sensor — and reporting it as an *outlier*
/// as well points the reader at the wrong defect, on a stream where nothing is an outlier at all.
#[test]
fn a_stream_with_no_spread_has_no_outliers() {
    let d = dataset(vec![episode(
        0,
        vec![stream_with_stats("state", stats(3.0, 3.0, 3.0, 0.0))],
    )]);
    assert!(
        statistical::ExtremeOutlier::default().run(&d).is_empty(),
        "with a zero standard deviation there is no z-scale to be extreme on"
    );

    // And the corrupt version of the same shape — a source that stored a spread of zero beside a
    // min and max that disagree with it — divides by that zero into an infinite z, which would make
    // every value an extreme outlier over statistics that contradict themselves.
    let inconsistent = dataset(vec![episode(
        0,
        vec![stream_with_stats("state", stats(0.0, 10.0, 5.0, 0.0))],
    )]);
    assert!(
        statistical::ExtremeOutlier::default()
            .run(&inconsistent)
            .is_empty(),
        "a zero spread under a non-zero range is corrupt, not an outlier"
    );
    // And the check that owns corrupt stored statistics says so, rather than everyone stepping
    // aside for someone else.
    let f = statistical::RangeSanity.run(&inconsistent);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STATISTICAL.STD_IMPLAUSIBLE");
    assert_eq!(f[0].severity, Severity::Error);
    assert!(f[0].message.contains("zero over range"), "{}", f[0].message);
}

/// The rule is the *lower* bound of the same inequality, and only its exact point is impossible: a
/// distribution can sit almost entirely at its mean, so a small std over a wide range is ordinary
/// data, not corruption. And a genuinely constant stream keeps its own finding.
#[test]
fn a_small_std_over_a_wide_range_is_ordinary_and_a_constant_stream_is_degenerate() {
    let tiny_spread = dataset(vec![episode(
        0,
        vec![stream_with_stats("state", stats(0.0, 10.0, 5.0, 0.02))],
    )]);
    assert!(
        statistical::RangeSanity.run(&tiny_spread).is_empty(),
        "a narrow distribution between two rare extremes is data, not a contradiction"
    );

    let constant = dataset(vec![episode(
        0,
        vec![stream_with_stats("state", stats(3.0, 3.0, 3.0, 0.0))],
    )]);
    let f = statistical::RangeSanity.run(&constant);
    assert_eq!(f.len(), 1);
    assert_eq!(
        f[0].code, "STATISTICAL.DEGENERATE",
        "a stuck sensor is degenerate, not impossible"
    );
}

/// When a stream is pinned equally at both rails, the finding names *one* of them, and which one is
/// not arbitrary: the maximum is reported on a tie, so the same data always produces the same
/// finding text — and the same content hash over the report that carries it.
#[test]
fn saturation_at_both_rails_equally_names_the_maximum() {
    // 60 of 100 at each rail (a signal that only ever sits at one end or the other), so both
    // fractions clear the threshold and the tie is what decides which is named.
    let d = dataset(vec![episode(
        0,
        vec![stream_with_saturation("gripper", 100, 60, 60, 0.0, 1.0)],
    )]);
    let f = statistical::Saturation::default().run(&d);
    assert_eq!(f.len(), 1);
    assert!(
        f[0].message.contains("maximum"),
        "a tie is broken toward the maximum, deterministically: {}",
        f[0].message
    );
}

/// An episode that declares a single instant — `start_ts == end_ts`, which is what a one-frame or
/// zero-length recording writes — still bounds its annotations. Read as "no span", an annotation
/// anywhere at all becomes unjudgeable, and the check that exists to catch a label attached to a
/// moment the episode never recorded goes quiet on the episode with the least room to be right.
#[test]
fn an_episode_declaring_one_instant_still_bounds_its_annotations() {
    let mut ep = episode(0, vec![stream("s", "c", None, &[])]);
    ep.start_ts = Some(1_000);
    ep.end_ts = Some(1_000);
    ep.labels = vec![Label {
        key: "language".into(),
        value: "pick up the block".into(),
        ts: Some(5_000),
    }];
    let f = semantic::AnnotationIntegrity.run(&dataset(vec![ep]));
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "SEMANTIC.ANNOTATION_UNALIGNED");

    // And one on the instant itself is aligned.
    let mut ok = episode(0, vec![stream("s", "c", None, &[])]);
    ok.start_ts = Some(1_000);
    ok.end_ts = Some(1_000);
    ok.labels = vec![Label {
        key: "language".into(),
        value: "pick up the block".into(),
        ts: Some(1_000),
    }];
    assert!(semantic::AnnotationIntegrity
        .run(&dataset(vec![ok]))
        .is_empty());
}

/// A declared rate sitting exactly on the gap factor still counts as agreeing with the observed
/// cadence, so the declared period is what gaps are measured against. On the other side of that
/// line the check falls back to the observed median, and the same recording reports gaps it does
/// not have.
#[test]
fn a_declared_rate_exactly_at_the_gap_factor_is_still_trusted() {
    // Observed median interval 100 ns; declared period 300 ns — exactly 3x, the default factor.
    let mut ts: Vec<i64> = (0..12).map(|i| i * 100).collect();
    // One interval of 500 ns: over 3x the observed median, under 3x the declared period.
    ts.push(ts.last().unwrap() + 500);
    let rate = 1_000_000_000.0 / 300.0;
    let d = dataset(vec![episode(0, vec![stream("s", "c", Some(rate), &ts)])]);
    assert!(
        temporal::Gaps::default().run(&d).is_empty(),
        "the declared cadence is trusted at exactly the factor, and 500 ns is inside 3x300"
    );
}

/// A declaration that is not a range describes nothing to conform to: a maximum below its own
/// minimum would put every value outside it, turning one corrupt line into a finding about the data.
#[test]
fn an_inverted_declared_range_is_not_a_breach_of_itself() {
    let mut stream = stream_with_stats("signal", stats(0.0, 10.0, 5.0, 2.0));
    stream.observed_stats = stream.stats;
    stream.stats = None;
    stream.declared_range = Some(veridex_core::cdm::DeclaredRange {
        min: 100.0,
        max: -100.0,
    });
    let d = dataset(vec![episode(0, vec![stream.clone()])]);
    assert!(
        statistical::DeclaredRangeConformance.run(&d).is_empty(),
        "an inverted declaration is corrupt, not a range the data failed"
    );

    // The same values against a real declaration they do exceed are reported.
    let mut sound = stream;
    sound.declared_range = Some(veridex_core::cdm::DeclaredRange { min: 0.0, max: 1.0 });
    let f = statistical::DeclaredRangeConformance.run(&dataset(vec![episode(0, vec![sound])]));
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].code, "STATISTICAL.OUT_OF_DECLARED_RANGE");
}

// ---- structural.step-alignment ----

/// A step-indexed stream of `n` steps: what an HDF5 `demo_0` array or a Zarr array becomes.
fn step_stream(name: &str, clock: &str, n: i64) -> Stream {
    let mut s = stream(name, clock, None, &(0..n).collect::<Vec<i64>>());
    s.clock_kind = ClockKind::StepIndex;
    s
}

#[test]
fn one_row_apart_is_the_terminal_observation_convention_two_is_a_mismatch() {
    // A dataset that stores one more observation than actions is following the terminal-observation
    // convention — the last observation has no action after it — so a difference of one is expected
    // and silent. Unpinned: the sweep's `<` → `<=` mutation left the suite green, and the rule would
    // then have flagged that convention as a corrupt episode on every dataset that uses it. Whole
    // rows, so the boundary is landed on exactly.
    let pair = |a: i64, b: i64| {
        dataset(vec![episode(
            0,
            vec![
                step_stream("action", "hdf5-step-index", a),
                step_stream("observation.state", "hdf5-step-index", b),
            ],
        )])
    };
    assert!(
        structural::StepAlignment.run(&pair(50, 51)).is_empty(),
        "one more observation than actions is the convention, not a fault"
    );
    assert_eq!(
        structural::StepAlignment.run(&pair(50, 52)).len(),
        1,
        "two apart is a mismatch"
    );
}

#[test]
fn step_indexed_streams_that_disagree_on_the_episodes_length_are_flagged() {
    // The gap this closes: the temporal family abstains on a step index (correctly — an index is
    // flawlessly monotonic), and nothing else compared the arrays. An episode holding 100 actions
    // beside 50 observations came back clean, with every pair past row 50 built from the wrong
    // observation.
    let d = dataset(vec![episode(
        0,
        vec![
            step_stream("action", "hdf5-step-index", 100),
            step_stream("observation.state", "hdf5-step-index", 50),
        ],
    )]);
    let f = structural::StepAlignment.run(&d);
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "STRUCTURAL.STEP_COUNT_MISMATCH");
    assert_eq!(f[0].severity, Severity::Error);
    assert!(
        f[0].message.contains("`action` holds 100")
            && f[0].message.contains("`observation.state` holds 50"),
        "{}",
        f[0].message
    );
}

#[test]
fn a_terminal_observation_one_row_longer_than_the_actions_is_not_a_defect() {
    // Several collectors store the observation a trajectory *ends* in, giving `observation` one row
    // more than `action`. That is a deliberate convention, and a check that fired on it would fail
    // sound robomimic data — the fastest way for a real user to conclude the tool is wrong.
    let d = dataset(vec![episode(
        0,
        vec![
            step_stream("action", "hdf5-step-index", 100),
            step_stream("observation.state", "hdf5-step-index", 101),
        ],
    )]);
    assert!(structural::StepAlignment.run(&d).is_empty());
}

#[test]
fn measured_time_and_separate_step_counters_are_left_to_the_checks_that_grade_them() {
    // Streams on *measured* time are the temporal family's business — a length difference there is
    // CLOCK_SKEW, and reporting it twice under two names helps nobody.
    let measured = dataset(vec![episode(
        0,
        vec![
            stream("action", "c", None, &[0, 1, 2, 3]),
            stream("observation.state", "c", None, &[0]),
        ],
    )]);
    assert!(structural::StepAlignment.run(&measured).is_empty());

    // Two *different* step counters are two independent indexings; comparing across them compares
    // nothing, so an RLDS episode beside an HDF5 one in the same CDM is not accused.
    let two_clocks = dataset(vec![episode(
        0,
        vec![
            step_stream("action", "hdf5-step-index", 100),
            step_stream("frames", "rlds-step-index", 10),
        ],
    )]);
    assert!(structural::StepAlignment.run(&two_clocks).is_empty());

    // An empty stream is `STRUCTURAL.EMPTY_STREAM`'s finding; counting it here would report the
    // same defect twice under a name that misdescribes it.
    let with_empty = dataset(vec![episode(
        0,
        vec![
            step_stream("action", "hdf5-step-index", 100),
            step_stream("observation.state", "hdf5-step-index", 0),
        ],
    )]);
    assert!(structural::StepAlignment.run(&with_empty).is_empty());
}

// ---- structural.frozen-episode ----

/// An `action` vector stream whose frames carry the given fingerprints, one per frame.
fn action_stream(name: &str, hashes: &[u8]) -> Stream {
    let mut s = stream(
        name,
        "c",
        Some(10.0),
        &(0..hashes.len() as i64).collect::<Vec<i64>>(),
    );
    s.modality = Modality::Action;
    s.shape = Some(vec![7]);
    for (frame, h) in s.frames.iter_mut().zip(hashes) {
        frame.value_ref.content_hash = Some([*h; 32]);
    }
    s
}

/// `n` episodes of `action`, with the ones named in `frozen` holding a single repeated frame.
fn dataset_with_frozen(n: u64, frozen: &[u64]) -> veridex_core::cdm::Dataset {
    dataset(
        (0..n)
            .map(|i| {
                let hashes: Vec<u8> = if frozen.contains(&i) {
                    vec![7; 20]
                } else {
                    (0..20)
                        .map(|k| (i as u8).wrapping_mul(31).wrapping_add(k))
                        .collect()
                };
                episode(i, vec![action_stream("action", &hashes)])
            })
            .collect(),
    )
}

#[test]
fn an_episode_where_nothing_moved_is_flagged() {
    // The gap this closes: `stuck-stream` looks only at video, and `DEGENERATE` reads statistics
    // that LeRobot computes dataset-wide — so one dead episode among five scored like five good
    // ones, and the policy learned that holding still is sometimes correct.
    let f = structural::FrozenEpisode.run(&dataset_with_frozen(5, &[3]));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "STRUCTURAL.FROZEN_EPISODE");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(
        matches!(&f[0].location, veridex_core::check::Location::Stream { episode: 3, stream } if stream == "action"),
        "{:?}",
        f[0].location
    );
    assert!(f[0].message.contains("4 of the 5"), "{}", f[0].message);
}

#[test]
fn frozen_in_exactly_half_the_episodes_is_the_dataset_not_a_fault() {
    // "A minority, strictly": a stream frozen in half its episodes or more is the dataset's shape.
    // Both halves of that sentence were unpinned — a mutation sweep flipping `>=` to `>` at the
    // minority rule, and `<` to `<=` at the episode floor, both left the suite green. So the rule
    // could have started reporting a dataset half of which is deliberately still, or stopped
    // judging a dataset at exactly the episode count it needs to judge one.
    //
    // Two of four is exactly half and is not reported; one of four is a minority and is.
    assert!(structural::FrozenEpisode
        .run(&dataset_with_frozen(4, &[0, 2]))
        .is_empty());
    assert_eq!(
        structural::FrozenEpisode
            .run(&dataset_with_frozen(4, &[2]))
            .len(),
        1
    );

    // And the floor: three episodes is the minimum that can be judged, two is not.
    assert_eq!(
        structural::FrozenEpisode
            .run(&dataset_with_frozen(3, &[1]))
            .len(),
        1
    );
    assert!(structural::FrozenEpisode
        .run(&dataset_with_frozen(2, &[1]))
        .is_empty());
}

#[test]
fn a_string_has_no_minimum_and_that_is_not_a_gap_in_the_run() {
    // Two silences the statistical family used to report as one. A numeric stream this run did not
    // summarize is *unmeasured*: read it again where the values are read. A text feature has no
    // minimum and imagery is pixels Veridex never decodes — those are *unmeasurable*, here and in
    // every other format, so the remedy that says "check them in a format whose values Veridex
    // reads" sends their reader after a summary that does not exist.
    //
    // Live misdirection, found by running the CLI on the RLDS demo: its `language_instruction` was
    // named as unread beside a remedy listing RLDS among the formats whose values Veridex reads.
    let mut text = stream("language_instruction", "c", None, &[0, 1]);
    text.dtype = Some("string".into());
    let mut image = stream("observation/image", "c", None, &[0, 1]);
    image.modality = Modality::Video;
    image.dtype = Some("uint8".into());
    let numeric = stream("observation/state", "c", None, &[0, 1]);

    let f =
        statistical::ValueMeasurability.run(&dataset(vec![episode(0, vec![text, image, numeric])]));
    let by_code = |code: &str| -> Option<String> {
        f.iter().find(|x| x.code == code).map(|x| x.message.clone())
    };

    let unmeasurable = by_code("STATISTICAL.UNMEASURABLE_VALUES").expect("{f:?}");
    assert!(
        unmeasurable.contains("language_instruction"),
        "{unmeasurable}"
    );
    assert!(
        !unmeasurable.contains("observation/state") && !unmeasurable.contains("observation/image"),
        "only a stream no source could summarize belongs here: {unmeasurable}"
    );

    // ...and the two whose values a different source *could* summarize stay unmeasured, with the
    // remedy that fits them.
    let unmeasured = by_code("STATISTICAL.UNMEASURED_VALUES").expect("{f:?}");
    assert!(unmeasured.contains("observation/state"), "{unmeasured}");
    assert!(unmeasured.contains("observation/image"), "{unmeasured}");
    assert!(
        !unmeasured.contains("language_instruction"),
        "the two causes must not be mixed: {unmeasured}"
    );
}

#[test]
fn a_stream_frozen_in_most_episodes_is_how_the_dataset_is_built() {
    // Frozen in three of five is not an anomaly in the dataset, it is the dataset. The same
    // reasoning as comparing an episode's duration against the dataset's own median.
    assert!(structural::FrozenEpisode
        .run(&dataset_with_frozen(5, &[0, 1, 3]))
        .is_empty());
    // And with nothing to compare against, nothing is claimed.
    assert!(structural::FrozenEpisode
        .run(&dataset_with_frozen(2, &[1]))
        .is_empty());
}

#[test]
fn a_single_column_flag_is_not_an_actuator_that_stopped() {
    // A `reward` or `done` column is legitimately constant through a demonstration that did not
    // succeed. Only a stream carrying more than one scalar per frame is an actuator or a sensor,
    // and the source's own declared shape is what says which this is — no guess at what the column
    // means.
    let d = dataset(
        (0..5u64)
            .map(|i| {
                let hashes: Vec<u8> = if i == 3 {
                    vec![7; 20]
                } else {
                    (0..20)
                        .map(|k| (i as u8).wrapping_mul(31).wrapping_add(k))
                        .collect()
                };
                let mut s = action_stream("next.reward", &hashes);
                s.modality = Modality::ScalarState;
                s.shape = Some(vec![1]);
                episode(i, vec![s])
            })
            .collect(),
    );
    assert!(structural::FrozenEpisode.run(&d).is_empty());
}

#[test]
fn one_named_dimension_is_a_flag_and_two_are_a_vector() {
    // With no declared shape, the dimension names say how wide a frame is: a `JointState` naming one
    // joint carries a single scalar, so a constant one is a flag at rest, not an actuator stopped.
    let run_with = |names: &[&str]| {
        let mut d = dataset_with_frozen(5, &[3]);
        for ep in &mut d.episodes {
            ep.streams[0].shape = None;
            ep.streams[0].dim_names = Some(names.iter().map(|n| n.to_string()).collect());
        }
        structural::FrozenEpisode.run(&d)
    };
    assert!(run_with(&["gripper"]).is_empty());
    assert_eq!(run_with(&["shoulder", "elbow"]).len(), 1);
}

#[test]
fn an_unfingerprinted_episode_is_not_evidence_either_way() {
    // A stream Veridex could not fingerprint proves nothing about whether it moved, and must not be
    // counted as an episode where it did — that would inflate the denominator the minority rule
    // divides by and let a real frozen episode through.
    let mut d = dataset_with_frozen(5, &[3]);
    for ep in d.episodes.iter_mut().filter(|e| e.index != 3) {
        ep.streams[0].frames[0].value_ref.content_hash = None;
    }
    // Four episodes are now unreadable, leaving one examined episode: too few to judge.
    assert!(structural::FrozenEpisode.run(&d).is_empty());
}

// ---- AUTONOMY.CALIBRATION_IMPLAUSIBLE ----

#[test]
fn a_camera_with_no_focal_length_is_not_a_calibrated_camera() {
    // What an uncalibrated ROS camera driver publishes: a `CameraInfo` of all zeros. It satisfies
    // every presence test — intrinsics are *there* — so the rig scored a clean pass and the
    // `world-model-ready` calibration criterion reported green, over a camera that can project
    // nothing. Present is not usable.
    let mut zeroed = intr("cam");
    zeroed.fx = 0.0;
    zeroed.fy = 0.0;
    zeroed.cx = 0.0;
    zeroed.cy = 0.0;
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![xf("base_link", "lidar"), xf("base_link", "cam")],
        intrinsics: vec![zeroed],
    };
    let f = autonomy::CalibrationCompleteness.run(&rig_with_calibration(Some(cal)));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.CALIBRATION_IMPLAUSIBLE");
    assert_eq!(
        f[0].severity,
        Severity::Error,
        "a focal length of zero is arithmetic with no answer, not a judgment call"
    );
    assert!(f[0].message.contains("focal length"), "{}", f[0].message);
}

#[test]
fn an_uninitialized_transform_is_not_a_pose() {
    // An all-zero quaternion is what an unset transform holds; it is not a rotation, so the
    // transform places nothing — while a presence check counts it as a calibrated edge.
    let mut dead = xf("base_link", "lidar");
    dead.pose.rotation = [0.0, 0.0, 0.0, 0.0];
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![dead, xf("base_link", "cam")],
        intrinsics: vec![intr("cam")],
    };
    let f = autonomy::CalibrationCompleteness.run(&rig_with_calibration(Some(cal)));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.CALIBRATION_IMPLAUSIBLE");
    assert!(f[0].message.contains("zero rotation"), "{}", f[0].message);
}

#[test]
fn only_impossible_calibration_is_flagged_never_merely_unusual() {
    // A long lens, an off-centre principal point, a strong distortion coefficient and a quaternion
    // off unit by the rounding an honest producer does are all legitimate. Judging plausibility
    // would need the image dimensions the CDM does not carry, so it is not attempted — a wrong
    // accusation about a working rig is worse than the silence it replaces. The quaternion here is
    // 0.2% off unit, well inside the 1% tolerance that separates rounding from a scale error.
    let mut unusual = intr("cam");
    unusual.fx = 12_000.0;
    unusual.fy = 0.5;
    unusual.cx = 0.0;
    unusual.cy = 4000.0;
    unusual.distortion = vec![-3.0, 9.5, 0.0, 0.0, 0.0];
    let mut off_norm = xf("base_link", "lidar");
    off_norm.pose.rotation = [0.0, 0.0, 0.0, 0.998];
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![off_norm, xf("base_link", "cam")],
        intrinsics: vec![unusual],
    };
    assert!(autonomy::CalibrationCompleteness
        .run(&rig_with_calibration(Some(cal)))
        .is_empty());
}

#[test]
fn a_quaternion_near_the_norm_tolerance_falls_on_the_right_side_of_it() {
    // The 1% tolerance separates the rounding an honest producer does from a scale error baked into
    // a transform. Either side of it, as close as a float can be put: 1.005 is rounding, 1.02 is a
    // 4% stretch composed into every placement.
    //
    // *Exactly* at it is not a case any fixture can build, and the comment at the site says why: for
    // a norm in [1, 2) the difference `norm - 1.0` is a multiple of 2⁻⁵², while the tolerance 1e-2
    // is not one, so no quaternion makes the comparison an equality and `>` and `>=` cannot differ.
    let judge = |w: f64| -> Vec<veridex_core::check::Finding> {
        let mut t = xf("base_link", "lidar");
        t.pose.rotation = [0.0, 0.0, 0.0, w];
        let cal = veridex_core::cdm::Calibration {
            transforms: vec![t, xf("base_link", "cam")],
            intrinsics: vec![intr("cam")],
        };
        autonomy::CalibrationCompleteness.run(&rig_with_calibration(Some(cal)))
    };
    assert!(
        judge(1.005).is_empty(),
        "half a percent off unit is the rounding an honest producer does"
    );
    let f = judge(1.02);
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.CALIBRATION_IMPLAUSIBLE");
}

#[test]
fn a_quaternion_that_is_not_unit_is_a_rotation_with_a_scale_in_it() {
    // What a producer that writes only the vector part of a quaternion leaves behind: a 90° yaw
    // recorded as [0.707, 0, 0, 0] instead of [0.707, 0, 0, 0.707]. Every presence check passes —
    // the edge is there, the numbers are finite, and it is nowhere near the all-zero uninitialized
    // value the norm floor catches. But a quaternion is a rotation only when it is a *unit*
    // quaternion, and the standard conversion to a matrix does not renormalize: norm 0.707 composes
    // a uniform scale of 0.5 into the transform, so every LiDAR point it places lands at half its
    // real distance from the rig, and the fused scene is quietly wrong rather than visibly broken.
    let mut half = xf("base_link", "lidar");
    half.pose.rotation = [0.707, 0.0, 0.0, 0.0];
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![half, xf("base_link", "cam")],
        intrinsics: vec![intr("cam")],
    };
    let f = autonomy::CalibrationCompleteness.run(&rig_with_calibration(Some(cal)));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.CALIBRATION_IMPLAUSIBLE");
    assert_eq!(
        f[0].severity,
        Severity::Error,
        "a quaternion that is not a rotation is arithmetic with no answer, not a judgment call"
    );
    // The reader needs both numbers: the norm to recognize which producer bug this is, and the
    // scale to know how far the placement is off.
    assert!(f[0].message.contains("norm 0.7070"), "{}", f[0].message);
    assert!(f[0].message.contains("0.4998"), "{}", f[0].message);
    // Named, so a reader knows which edge to re-publish.
    assert!(
        f[0].message.contains("`base_link` → `lidar`"),
        "{}",
        f[0].message
    );
}

#[test]
fn the_rotation_norm_boundary_holds_in_both_directions() {
    // The tolerance has to sit far from honest rounding and far from the defect, and a rule pinned
    // on only one side of its threshold passes just as well with the threshold moved. Both sides,
    // above and below 1, so the rule is not accidentally one-tailed: a quaternion read with a
    // too-large scale factor overshoots exactly as a truncated one undershoots.
    let flagged = |q: [f64; 4]| {
        let mut t = xf("base_link", "lidar");
        t.pose.rotation = q;
        let cal = veridex_core::cdm::Calibration {
            transforms: vec![t, xf("base_link", "cam")],
            intrinsics: vec![intr("cam")],
        };
        !autonomy::CalibrationCompleteness
            .run(&rig_with_calibration(Some(cal)))
            .is_empty()
    };
    // Inside 1%: rounding an honest producer does, on both sides. Silent.
    assert!(!flagged([0.0, 0.0, 0.0, 0.995]));
    assert!(!flagged([0.0, 0.0, 0.0, 1.005]));
    // Outside 1%: a scale in the transform, on both sides. Flagged.
    assert!(flagged([0.0, 0.0, 0.0, 0.98]));
    assert!(flagged([0.0, 0.0, 0.0, 1.02]));
}

#[test]
fn a_systematically_broken_calibration_is_a_bounded_report_not_one_finding_per_edge() {
    // The defects this rule finds are the systematic kind: a producer that drops the `w` component
    // drops it on every edge it writes. Nothing caps how many transforms a file may declare, so one
    // finding per bad edge is a report size the *input file* chooses — and every finding reaches
    // the terminal, the JSON, the SARIF and the signed certificate. Bounded to eight, with the
    // remainder counted rather than dropped: a bound that stops a check mid-judgement has to reach
    // the verdict, or a reader cannot tell a capped report from a complete one.
    let mut transforms: Vec<_> = (0..50)
        .map(|i| {
            let mut t = xf("base_link", &format!("lidar_{i}"));
            t.pose.rotation = [0.707, 0.0, 0.0, 0.0];
            t
        })
        .collect();
    transforms.push(xf("base_link", "cam"));
    let cal = veridex_core::cdm::Calibration {
        transforms,
        intrinsics: vec![intr("cam")],
    };
    let f = autonomy::CalibrationCompleteness.run(&rig_with_calibration(Some(cal)));
    let unusable: Vec<_> = f
        .iter()
        .filter(|x| x.code == "AUTONOMY.CALIBRATION_IMPLAUSIBLE")
        .collect();
    assert_eq!(unusable.len(), 9, "eight named, one summarizing the rest");
    let summary = unusable.last().unwrap();
    assert!(
        summary
            .message
            .contains("42 further calibration element(s)"),
        "the skipped elements must be counted, not silently dropped: {}",
        summary.message
    );
}

#[test]
fn a_principal_point_outside_the_image_is_a_calibration_for_a_different_camera() {
    // Intrinsics calibrated at 1920×1080 and applied to a stream recorded at 640×480: `cx` of 960
    // is the centre of the image it was computed for and off the right-hand edge of the one that
    // was recorded. Every presence check passes, the focal length is positive and finite, and the
    // undistortion silently rectifies about a point outside the sensor. The `CameraInfo` states the
    // image size in the same message as the matrix, so this is arithmetic, not a judgement.
    let mut mismatched = intr("cam");
    mismatched.cx = 960.0;
    mismatched.cy = 540.0;
    mismatched.width = Some(640);
    mismatched.height = Some(480);
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![xf("base_link", "lidar"), xf("base_link", "cam")],
        intrinsics: vec![mismatched],
    };
    let f = autonomy::CalibrationCompleteness.run(&rig_with_calibration(Some(cal)));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.CALIBRATION_IMPLAUSIBLE");
    assert_eq!(f[0].severity, Severity::Error);
    assert!(f[0].message.contains("640×480"), "{}", f[0].message);
    assert!(f[0].message.contains("principal point"), "{}", f[0].message);
}

#[test]
fn a_camera_that_never_said_how_big_its_image_is_is_not_judged_against_one() {
    // The rule reads only what the calibration itself declares. A source that carries no dimensions
    // (an MF4 rig, an HDF5 collector, a driver publishing `width: 0`) says nothing about where the
    // principal point should fall, and assuming an image would flag every honest calibration whose
    // source is quieter than ROS. Abstention, not a guess.
    let mut undeclared = intr("cam");
    undeclared.cx = 100_000.0;
    undeclared.cy = 100_000.0;
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![xf("base_link", "lidar"), xf("base_link", "cam")],
        intrinsics: vec![undeclared],
    };
    assert!(autonomy::CalibrationCompleteness
        .run(&rig_with_calibration(Some(cal)))
        .is_empty());
}

#[test]
fn the_image_boundary_is_the_last_pixel_not_the_width() {
    // A 640-wide image's rightmost pixel is 639, so a principal point at 639.9 is inside it and one
    // at 640.0 is not. Pinned in both directions: an off-centre principal point is legitimate and a
    // rule that flagged it would accuse a working wide-angle rig, while a rule that only fired well
    // past the edge would miss the transposed-matrix case by a pixel and pass just the same.
    let judged = |cx: f64, cy: f64| {
        let mut k = intr("cam");
        k.cx = cx;
        k.cy = cy;
        k.width = Some(640);
        k.height = Some(480);
        let cal = veridex_core::cdm::Calibration {
            transforms: vec![xf("base_link", "lidar"), xf("base_link", "cam")],
            intrinsics: vec![k],
        };
        !autonomy::CalibrationCompleteness
            .run(&rig_with_calibration(Some(cal)))
            .is_empty()
    };
    assert!(!judged(639.9, 479.9), "the far edge is still in the image");
    assert!(judged(640.0, 240.0), "one past the last column is outside");
    assert!(judged(320.0, 480.0), "one past the last row is outside");
}

#[test]
fn coefficients_that_do_not_fit_their_own_distortion_model_cannot_be_applied() {
    // What a calibration copied between two models leaves behind: five `plumb_bob` coefficients
    // still declared under `rational_polynomial`, which takes eight. The numbers are finite, the
    // focal length is positive, the principal point is inside the image — every presence test and
    // every other impossibility rule passes — and undistortion has no defined result, because three
    // of the eight terms the model needs were never written. The coefficients themselves are still
    // not interpreted; only how many of them there are, which is not a guess.
    let mut truncated = intr("cam");
    truncated.distortion_model = Some("rational_polynomial".into());
    truncated.distortion = vec![0.1, -0.2, 0.0, 0.0, 0.0];
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![xf("base_link", "lidar"), xf("base_link", "cam")],
        intrinsics: vec![truncated],
    };
    let f = autonomy::CalibrationCompleteness.run(&rig_with_calibration(Some(cal)));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.CALIBRATION_IMPLAUSIBLE");
    assert_eq!(f[0].severity, Severity::Error);
    assert!(
        f[0].message.contains("rational_polynomial"),
        "{}",
        f[0].message
    );
    assert!(
        f[0].message.contains("8 coefficient(s)"),
        "{}",
        f[0].message
    );
    assert!(f[0].message.contains("records 5"), "{}", f[0].message);
}

#[test]
fn a_distortion_model_is_an_open_namespace_and_an_unknown_one_is_not_a_disagreement() {
    // Three ways this rule must stay silent, and each is a working camera it would otherwise
    // accuse. A model name Veridex has not heard of says nothing about how many coefficients it
    // takes — the same reasoning `canonical_codec` follows, because a closed table judging an open
    // namespace flags honest data. An empty `d` is what `CameraInfo` specifies for a camera with no
    // distortion, so a rectified stream legitimately names a model and writes no coefficients. And
    // the right count under a known model is, of course, fine.
    let case = |model: Option<&str>, d: Vec<f64>| {
        let mut k = intr("cam");
        k.distortion_model = model.map(str::to_string);
        k.distortion = d;
        let cal = veridex_core::cdm::Calibration {
            transforms: vec![xf("base_link", "lidar"), xf("base_link", "cam")],
            intrinsics: vec![k],
        };
        autonomy::CalibrationCompleteness
            .run(&rig_with_calibration(Some(cal)))
            .is_empty()
    };
    assert!(case(Some("some_new_fisheye_model"), vec![0.1, 0.2, 0.3]));
    assert!(case(Some("plumb_bob"), vec![]));
    assert!(case(Some("plumb_bob"), vec![0.1, -0.2, 0.0, 0.0, 0.0]));
    assert!(case(Some("equidistant"), vec![0.1, 0.2, 0.3, 0.4]));
    assert!(case(None, vec![0.1, 0.2, 0.3]));
    // And the count is what is judged, not the name's spelling: the same list under a model that
    // takes a different number of terms is the defect.
    assert!(!case(Some("plumb_bob"), vec![0.1, 0.2, 0.3, 0.4]));
}

// ---- AUTONOMY.EGO_FRAME_UNKNOWN ----

/// The `rig_with_calibration` rig, with an ego trajectory recorded for `frame`.
fn rig_with_ego_frame(frame: Option<&str>) -> Dataset {
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![xf("base_link", "lidar"), xf("base_link", "cam")],
        intrinsics: vec![intr("cam")],
    };
    let mut d = rig_with_calibration(Some(cal));
    d.episodes[0].ego_frame = frame.map(str::to_string);
    d
}

#[test]
fn a_trajectory_for_a_frame_the_tree_never_names_tracks_a_different_vehicle() {
    // A rig publishing odometry for `base_footprint` while its transform tree roots at `base_link`.
    // Every other frame check passes: the tree is well-formed, every sensor declares a frame the
    // tree knows, and each reaches the camera. The ego-pose stream is deliberately outside the
    // per-sensor rule, because its *reference* frame (`odom`, `map`) is joined to the body
    // dynamically — but the body frame the trajectory is *of* is exactly the static question, and
    // nothing was asking it. Every sensor's extrinsics hang off that frame, so a trajectory
    // expressed for one outside the tree cannot place a single observation along the drive.
    let f = autonomy::SensorFrameResolution.run(&rig_with_ego_frame(Some("base_footprint")));
    let ego: Vec<_> = f
        .iter()
        .filter(|x| x.code == "AUTONOMY.EGO_FRAME_UNKNOWN")
        .collect();
    assert_eq!(ego.len(), 1, "{f:?}");
    assert_eq!(ego[0].severity, Severity::Error);
    assert!(
        ego[0].message.contains("base_footprint"),
        "{}",
        ego[0].message
    );
}

#[test]
fn a_trajectory_for_a_frame_the_tree_does_name_is_the_rig_it_claims_to_be() {
    // The body frame in the tree is the whole point of the rule, so it must stay silent there —
    // and silent too where the source names no body frame at all: a trajectory that does not say
    // what it is of is not a trajectory of the wrong thing.
    let ego_findings = |frame: Option<&str>| {
        autonomy::SensorFrameResolution
            .run(&rig_with_ego_frame(frame))
            .into_iter()
            .filter(|x| x.code == "AUTONOMY.EGO_FRAME_UNKNOWN")
            .count()
    };
    assert_eq!(ego_findings(Some("base_link")), 0);
    assert_eq!(ego_findings(None), 0);
}

// ---- AUTONOMY.SEQUENCE_DROPPED / _RENUMBERED ----

/// A rig whose LiDAR carries the given publisher-numbering summary.
fn rig_with_numbering(q: Option<veridex_core::cdm::SequenceNumbers>) -> Dataset {
    let mut ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 1_000_000_000),
        ],
    );
    ep.streams[0].observed_sequence = q;
    dataset(vec![ep])
}

#[test]
fn a_hole_in_the_publishers_numbering_is_a_count_not_an_estimate() {
    let f = autonomy::SequenceComplete::default().run(&rig_with_numbering(Some(
        veridex_core::cdm::SequenceNumbers {
            message_count: 900,
            missing: 100,
            non_increasing: 0,
        },
    )));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.SEQUENCE_DROPPED");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(
        f[0].message.contains("numbered 1000") && f[0].message.contains("holds 900"),
        "{}",
        f[0].message
    );
}

#[test]
fn the_measured_drop_rule_is_pinned_at_its_boundary() {
    // Exactly at the configured fraction is not a departure from it; one message past is. Pinned
    // because the threshold is what the check promises, and `>=` and `>` differ by one message.
    let at = |missing: u64, kept: u64| {
        autonomy::SequenceComplete::default()
            .run(&rig_with_numbering(Some(
                veridex_core::cdm::SequenceNumbers {
                    message_count: kept,
                    missing,
                    non_increasing: 0,
                },
            )))
            .len()
    };
    assert_eq!(at(50, 950), 0, "5% of 1000 is exactly the default");
    assert_eq!(at(51, 949), 1);
}

#[test]
fn a_counter_that_restarts_makes_every_hole_below_it_unreadable() {
    // A gap after a restart is the distance between two unrelated counts. Reporting a drop fraction
    // from it would be arithmetic on numbers that are not comparable, so the restart is reported
    // instead — and completeness for the stream is left explicitly unverified.
    let f = autonomy::SequenceComplete::default().run(&rig_with_numbering(Some(
        veridex_core::cdm::SequenceNumbers {
            message_count: 900,
            missing: 100,
            non_increasing: 1,
        },
    )));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.SEQUENCE_RENUMBERED");
    assert!(f[0].message.contains("1 time(s)"), "{}", f[0].message);
}

#[test]
fn a_publisher_that_lost_nothing_says_nothing() {
    assert!(autonomy::SequenceComplete::default()
        .run(&rig_with_numbering(Some(
            veridex_core::cdm::SequenceNumbers {
                message_count: 1000,
                missing: 0,
                non_increasing: 0,
            },
        )))
        .is_empty());
}

// ---- AUTONOMY.SENSOR_CLOCK_UNSET / _REGRESSION / _OFFSET / _UNREAD ----

/// A rig whose LiDAR carries the given capture-stamp summary. The two sensors beside it stamped
/// their data cleanly, which is what makes the finding about one stream rather than the rig.
fn rig_with_stamps(stamps: Option<veridex_core::cdm::HeaderStamps>) -> Dataset {
    let healthy = veridex_core::cdm::HeaderStamps {
        message_count: 100,
        unset: 0,
        min_offset_ns: 5_000_000,
        max_offset_ns: 6_000_000,
        regressions: 0,
    };
    let mut ep = episode(
        0,
        vec![
            rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
            rig_stream("gnss", Modality::Gnss, 1_000_000_000),
            rig_stream("imu", Modality::Imu, 1_000_000_000),
        ],
    );
    ep.streams[0].observed_header_stamps = stamps;
    ep.streams[1].observed_header_stamps = Some(healthy);
    ep.streams[2].observed_header_stamps = Some(healthy);
    dataset(vec![ep])
}

fn sensor_clock() -> autonomy::SensorClock {
    autonomy::SensorClock {
        max_offset_ns: 1_000_000_000,
    }
}

#[test]
fn a_sensor_that_never_stamped_its_data_has_no_clock_of_its_own() {
    // A bag carries two clocks and only one of them reaches a frame timestamp: the recorder's. When
    // the sensor's own `header.stamp` was never set, there is nothing for the recorder's clock to be
    // standing in for — so the rig's sync result is about the recording host's scheduler, and every
    // timing check still passes because they all read the same recorder's clock.
    let f = sensor_clock().run(&rig_with_stamps(Some(veridex_core::cdm::HeaderStamps {
        message_count: 600,
        unset: 600,
        min_offset_ns: 0,
        max_offset_ns: 0,
        regressions: 0,
    })));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.SENSOR_CLOCK_UNSET");
    assert_eq!(f[0].severity, Severity::Error);
    assert_eq!(
        f[0].location,
        veridex_core::check::Location::Stream {
            episode: 0,
            stream: "lidar".into()
        }
    );
    assert!(f[0].message.contains("600"), "{}", f[0].message);
}

#[test]
fn a_driver_that_stopped_stamping_partway_is_a_warning_not_a_dead_clock() {
    // Some messages stamped, not all. Distinguished from the never-stamped case the same way a
    // dropped sweep is distinguished from a dead LiDAR: the recording holds real capture times on
    // one side of it, so the segment may be usable once the affected span is cut.
    let f = sensor_clock().run(&rig_with_stamps(Some(veridex_core::cdm::HeaderStamps {
        message_count: 600,
        unset: 37,
        min_offset_ns: 5_000_000,
        max_offset_ns: 6_000_000,
        regressions: 0,
    })));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.SENSOR_CLOCK_UNSET");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(f[0].message.contains("37 of"), "{}", f[0].message);
}

#[test]
fn a_sensor_clock_that_steps_backwards_puts_two_capture_times_on_one_instant() {
    let f = sensor_clock().run(&rig_with_stamps(Some(veridex_core::cdm::HeaderStamps {
        message_count: 600,
        unset: 0,
        min_offset_ns: 5_000_000,
        max_offset_ns: 6_000_000,
        regressions: 1,
    })));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.SENSOR_CLOCK_REGRESSION");
    assert_eq!(f[0].severity, Severity::Error);
}

#[test]
fn a_sensor_clock_exactly_at_the_offset_tolerance_is_still_one_clock() {
    // "How far the sensor's clock may sit from the recorder's before the two stop being one clock."
    // *May* sit: exactly at the tolerance is still allowed, in both directions — a sensor whose
    // stamps run behind the recorder's clock and one whose stamps run ahead of it. A mutation sweep
    // found both comparisons untested, and both mutants accuse a rig that is inside its own
    // tolerance.
    let tol = sensor_clock().max_offset_ns;
    for (min_offset_ns, max_offset_ns, direction) in [
        (tol, tol + 500_000_000, "behind"),
        (-tol - 500_000_000, -tol, "ahead"),
    ] {
        let f = sensor_clock().run(&rig_with_stamps(Some(veridex_core::cdm::HeaderStamps {
            message_count: 600,
            unset: 0,
            min_offset_ns,
            max_offset_ns,
            regressions: 0,
        })));
        assert!(
            !f.iter().any(|f| f.code == "AUTONOMY.SENSOR_CLOCK_OFFSET"),
            "a clock exactly {direction} by the tolerance is within it: {f:?}"
        );
    }
    // One nanosecond past it, in either direction, and the two are different clocks.
    for (min_offset_ns, max_offset_ns) in
        [(tol + 1, tol + 500_000_000), (-tol - 500_000_000, -tol - 1)]
    {
        let f = sensor_clock().run(&rig_with_stamps(Some(veridex_core::cdm::HeaderStamps {
            message_count: 600,
            unset: 0,
            min_offset_ns,
            max_offset_ns,
            regressions: 0,
        })));
        assert!(
            f.iter().any(|f| f.code == "AUTONOMY.SENSOR_CLOCK_OFFSET"),
            "one nanosecond past the tolerance is a finding: {f:?}"
        );
    }
}

#[test]
fn a_constant_pipeline_latency_is_not_a_clock_disagreement() {
    // The offset rule reads both bounds, not the spread between them. 80 ms of camera latency, and
    // 300 ms of jitter on top of it, is one clock with a slow pipeline — the temporal family already
    // grades the jitter from the frame timestamps. Only the *closest* the two clocks came all
    // recording says they are different clocks.
    assert!(sensor_clock()
        .run(&rig_with_stamps(Some(veridex_core::cdm::HeaderStamps {
            message_count: 600,
            unset: 0,
            min_offset_ns: 80_000_000,
            max_offset_ns: 380_000_000,
            regressions: 0,
        })))
        .is_empty());
}

#[test]
fn a_sensor_host_that_never_disciplined_its_clock_is_caught_in_both_directions() {
    // An hour behind: every message arrived an hour after the sensor says it sampled.
    let behind = sensor_clock().run(&rig_with_stamps(Some(veridex_core::cdm::HeaderStamps {
        message_count: 600,
        unset: 0,
        min_offset_ns: 3_600_000_000_000,
        max_offset_ns: 3_600_100_000_000,
        regressions: 0,
    })));
    assert_eq!(behind.len(), 1, "{behind:?}");
    assert_eq!(behind[0].code, "AUTONOMY.SENSOR_CLOCK_OFFSET");
    assert_eq!(behind[0].severity, Severity::Warning);
    assert!(
        behind[0].message.contains("behind"),
        "{}",
        behind[0].message
    );

    // And ahead: a sensor clock running in front of the recorder's, which is not a latency at all.
    let ahead = sensor_clock().run(&rig_with_stamps(Some(veridex_core::cdm::HeaderStamps {
        message_count: 600,
        unset: 0,
        min_offset_ns: -3_600_100_000_000,
        max_offset_ns: -3_600_000_000_000,
        regressions: 0,
    })));
    assert_eq!(ahead.len(), 1, "{ahead:?}");
    assert_eq!(ahead[0].code, "AUTONOMY.SENSOR_CLOCK_OFFSET");
    assert!(
        ahead[0].message.contains("ahead of"),
        "{}",
        ahead[0].message
    );
}

#[test]
fn the_offset_rule_is_pinned_at_its_boundary() {
    // Exactly at the tolerance is not a departure from it; one nanosecond past is.
    let at = |off: i64| {
        sensor_clock()
            .run(&rig_with_stamps(Some(veridex_core::cdm::HeaderStamps {
                message_count: 10,
                unset: 0,
                min_offset_ns: off,
                max_offset_ns: off,
                regressions: 0,
            })))
            .len()
    };
    assert_eq!(at(1_000_000_000), 0);
    assert_eq!(at(1_000_000_001), 1);
    assert_eq!(at(-1_000_000_000), 0);
    assert_eq!(at(-1_000_000_001), 1);
}

#[test]
fn a_stream_whose_capture_time_was_never_read_is_not_a_stream_found_synchronized() {
    // A format that records one clock per file rather than one stamp per sample leaves `None`, and
    // reporting that as an unstamped sensor would be measuring the request rather than the data.
    // Silence is not the answer either: a clean sync result then means one clock agreeing with
    // itself, not two clocks agreeing with each other. So it abstains out loud — info, never error.
    let f = sensor_clock().run(&rig_with_stamps(None));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.SENSOR_CLOCK_UNREAD");
    assert_eq!(f[0].severity, Severity::Info);
    assert_eq!(f[0].location, veridex_core::check::Location::Dataset);
    assert!(f[0].message.contains("lidar"), "{}", f[0].message);
}

#[test]
fn a_rig_whose_sensors_all_stamped_their_data_says_nothing() {
    assert!(sensor_clock()
        .run(&rig_with_stamps(Some(veridex_core::cdm::HeaderStamps {
            message_count: 600,
            unset: 0,
            min_offset_ns: 5_000_000,
            max_offset_ns: 6_000_000,
            regressions: 0,
        })))
        .is_empty());
}

// ---- AUTONOMY.POINT_CLOUD_EMPTY / POINT_CLOUD_DROPPED ----

fn cloud_with_counts(counts: Option<veridex_core::cdm::PointCounts>) -> Dataset {
    let mut ep = episode(
        0,
        vec![rig_stream("lidar", Modality::PointCloud, 1_000_000_000)],
    );
    ep.streams[0].observed_point_counts = counts;
    dataset(vec![ep])
}

// ---- AUTONOMY.IMAGE_EMPTY / IMAGE_DROPPED / IMAGE_RESIZED ----

fn camera_with_dims(dims: Option<veridex_core::cdm::ImageDims>) -> Dataset {
    let mut ep = episode(
        0,
        vec![rig_stream("camera", Modality::Video, 1_000_000_000)],
    );
    ep.streams[0].observed_image_dims = dims;
    dataset(vec![ep])
}

#[test]
fn a_camera_that_recorded_no_pixels_is_not_a_working_camera() {
    // The dead-LiDAR fault on the modality a policy is usually trained on. A driver that lost its
    // sensor keeps publishing: the frames have the schema, the rate, the coordinate frame and the
    // monotonic timestamps of a working camera, so every other family passes on a stream carrying
    // no imagery at all. The size is in the message header, ahead of the pixel blob.
    let f = autonomy::ImageIntegrity.run(&camera_with_dims(Some(veridex_core::cdm::ImageDims {
        message_count: 900,
        empty: 900,
        min_width: 0,
        max_width: 0,
        min_height: 0,
        max_height: 0,
    })));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.IMAGE_EMPTY");
    assert_eq!(f[0].severity, Severity::Error);
    assert_eq!(
        f[0].location,
        veridex_core::check::Location::Stream {
            episode: 0,
            stream: "camera".into()
        }
    );
    assert!(f[0].message.contains("900"), "{}", f[0].message);
}

#[test]
fn a_camera_that_cut_out_mid_recording_is_a_warning_not_a_dead_camera() {
    // Some frames empty, not all: the camera dropped out partway. A reader acts on that differently
    // — the recording holds real imagery on either side and may be usable once the span is cut —
    // and it is invisible to every timing check, because the empty frames keep the rate intact.
    let f = autonomy::ImageIntegrity.run(&camera_with_dims(Some(veridex_core::cdm::ImageDims {
        message_count: 900,
        empty: 42,
        min_width: 1920,
        max_width: 1920,
        min_height: 1080,
        max_height: 1080,
    })));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.IMAGE_DROPPED");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(f[0].message.contains("42 empty"), "{}", f[0].message);
    assert!(f[0].message.contains("1920x1080"), "{}", f[0].message);
}

#[test]
fn a_camera_that_changed_resolution_part_way_through_says_so() {
    // Nothing else notices: every frame is well-formed at both sizes, the rate is unchanged and the
    // timeline is continuous. A policy with a fixed input shape trains on whichever size the loader
    // resamples to, and intrinsics calibrated at one resolution are wrong for the other.
    let f = autonomy::ImageIntegrity.run(&camera_with_dims(Some(veridex_core::cdm::ImageDims {
        message_count: 900,
        empty: 0,
        min_width: 1280,
        max_width: 1920,
        min_height: 720,
        max_height: 1080,
    })));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.IMAGE_RESIZED");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(f[0].message.contains("1280x720"), "{}", f[0].message);
    assert!(f[0].message.contains("1920x1080"), "{}", f[0].message);
}

#[test]
fn a_dead_camera_is_not_also_reported_as_one_that_changed_resolution() {
    // Every frame empty leaves no resolution to compare. Folding the zeros into the range would
    // report every dead camera as one that also resized, which is a second finding about a fault
    // that is not there.
    let f = autonomy::ImageIntegrity.run(&camera_with_dims(Some(veridex_core::cdm::ImageDims {
        message_count: 900,
        empty: 900,
        min_width: 0,
        max_width: 0,
        min_height: 0,
        max_height: 0,
    })));
    assert!(
        !f.iter().any(|f| f.code == "AUTONOMY.IMAGE_RESIZED"),
        "{f:?}"
    );
}

#[test]
fn a_camera_stream_nobody_measured_says_so_rather_than_passing() {
    // The silence this check would otherwise pass in: a camera whose frames carry no declared size
    // and whose container was never read is one the rules never asked their question about, and
    // that is indistinguishable in a report from one asked and found clean.
    let f = autonomy::ImageIntegrity.run(&camera_with_dims(None));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.IMAGE_UNMEASURED");
    assert_eq!(f[0].severity, Severity::Info);
    assert!(f[0].message.contains("camera"), "{}", f[0].message);
}

// ---- AUTONOMY.MESSAGE_BODY_UNDECODED ----

fn cloud_with_decodes(decodes: Option<veridex_core::cdm::BodyDecodes>) -> Dataset {
    let mut ep = episode(
        0,
        vec![rig_stream("lidar", Modality::PointCloud, 1_000_000_000)],
    );
    ep.streams[0].observed_body_decodes = decodes;
    dataset(vec![ep])
}

#[test]
fn a_lidar_that_recorded_no_points_is_not_a_working_lidar() {
    // A driver that lost its sensor keeps publishing. The messages have the schema, the rate, the
    // coordinate frame and the monotonic timestamps of a working LiDAR — so the structural family
    // sees frames, the temporal family sees a clean 10 Hz, the frame checks place the sensor in the
    // tree, and every one of them passes on a stream carrying no data at all. The point count is in
    // the message header, ahead of the bulk blob, so reading it decodes no points.
    let f =
        autonomy::PointCloudDensity.run(&cloud_with_counts(Some(veridex_core::cdm::PointCounts {
            message_count: 600,
            min: 0,
            max: 0,
            empty: 600,
        })));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.POINT_CLOUD_EMPTY");
    assert_eq!(f[0].severity, Severity::Error);
    assert_eq!(
        f[0].location,
        veridex_core::check::Location::Stream {
            episode: 0,
            stream: "lidar".into()
        }
    );
    assert!(f[0].message.contains("600"), "{}", f[0].message);
}

#[test]
fn a_sensor_that_cut_out_mid_recording_is_a_warning_not_a_dead_sensor() {
    // Some sweeps empty, not all: the sensor dropped out partway. Distinguished from the dead-sensor
    // case because a reader acts on them differently — this recording holds real data on either side
    // and may be usable once the affected span is cut. Invisible to every timing check, because the
    // empty messages keep the stream's rate and continuity intact.
    let f =
        autonomy::PointCloudDensity.run(&cloud_with_counts(Some(veridex_core::cdm::PointCounts {
            message_count: 600,
            min: 0,
            max: 24_000,
            empty: 37,
        })));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.POINT_CLOUD_DROPPED");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(f[0].message.contains("37 empty"), "{}", f[0].message);
    assert!(f[0].message.contains("24000 points"), "{}", f[0].message);
}

#[test]
fn a_stream_summarized_from_the_bodies_that_survived_says_so() {
    // The bug this exists for: every typed decoder in the ROS readers is strict, yielding a reading
    // only once the body proves it is the message it claims to be -- and every call site then wrote
    // `if let Some(v) = decode(..)` and threw the failures away. So a stream whose bodies were four
    // fifths cut short by the recording was summarized from the surviving fifth and graded on it.
    // Proven end to end in `tests/mcap_adapter.rs`; here the CDM says it directly.
    let f = autonomy::MessageBodyDecode.run(&cloud_with_decodes(Some(
        veridex_core::cdm::BodyDecodes {
            attempted: 600,
            failed: 480,
        },
    )));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.MESSAGE_BODY_UNDECODED");
    // A fault, not an abstention: the bytes were reached and they are not the message. Same fact as
    // `VIDEO.MEDIA_UNREADABLE`, one format down.
    assert_eq!(f[0].severity, Severity::Error);
    assert_eq!(
        f[0].location,
        veridex_core::check::Location::Stream {
            episode: 0,
            stream: "lidar".into()
        }
    );
    // Both numbers, because the ratio is what a reader acts on.
    assert!(f[0].message.contains("480"), "{}", f[0].message);
    assert!(f[0].message.contains("600"), "{}", f[0].message);
}

#[test]
fn a_stream_nothing_tried_to_decode_is_not_a_stream_that_decoded_cleanly() {
    // The two silences are opposite verdicts and must not share an answer. A stream whose schema no
    // typed decoder covers carries no summary at all, and the check says nothing -- the families
    // that wanted to read it disclose that instead. Recording it as "zero failures" would report a
    // question nobody asked as an answer of "all well".
    assert!(autonomy::MessageBodyDecode
        .run(&cloud_with_decodes(None))
        .is_empty());

    // And a stream every one of whose bodies decoded is simply fine, and says nothing either.
    assert!(autonomy::MessageBodyDecode
        .run(&cloud_with_decodes(Some(veridex_core::cdm::BodyDecodes {
            attempted: 600,
            failed: 0,
        })))
        .is_empty());
}

#[test]
fn a_stream_whose_every_body_failed_is_reported_not_passed_over() {
    // The worst case must not fall through into silence: a stream the reader tried to decode and
    // could not read a single message of is the strongest form of this fault, not the absence of
    // one. It is also the case the neighbouring abstentions would otherwise claim -- they say the
    // *source* carries no such data, and this source carries it; it did not survive the recording.
    let f = autonomy::MessageBodyDecode.run(&cloud_with_decodes(Some(
        veridex_core::cdm::BodyDecodes {
            attempted: 600,
            failed: 600,
        },
    )));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.MESSAGE_BODY_UNDECODED");
    assert_eq!(f[0].severity, Severity::Error);
}

#[test]
fn a_stream_whose_density_was_never_measured_is_not_a_stream_found_empty() {
    // A source that carries no per-message point count leaves `None`, and reporting that as an
    // empty LiDAR would be measuring the request rather than the data. But silence is not the
    // answer either: a stream nobody asked the question about is indistinguishable in the report
    // from one that was asked and came back clean, and that difference is the whole value of the
    // result. So it abstains *out loud* — info, never an error.
    let f = autonomy::PointCloudDensity.run(&cloud_with_counts(None));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.POINT_CLOUD_UNMEASURED");
    assert_eq!(f[0].severity, Severity::Info);
    assert!(f[0].message.contains("lidar"), "{}", f[0].message);

    // A stream whose every sweep held points is simply fine, and says nothing at all.
    assert!(autonomy::PointCloudDensity
        .run(&cloud_with_counts(Some(veridex_core::cdm::PointCounts {
            message_count: 600,
            min: 19_800,
            max: 24_000,
            empty: 0,
        })))
        .is_empty());
}

#[test]
fn a_metadata_only_run_is_not_a_rig_that_declares_no_tree_or_receiver() {
    // `autonomy.point-cloud-density` had this guard from the start and its three siblings did not,
    // so on a `--metadata-only` run of the demo rig the report said a receiver "carries no decoded
    // fix status", "carries no decoded coordinates", and — worst of the three, because it is a flat
    // untruth about the recording rather than a hedge — "the dataset declares no transform tree".
    // The same file, read fully, declares one and resolves every sensor through it. All three are
    // built from message bodies, and no adapter reads a transform tree or a fix from a manifest, so
    // under the flag they are absent by request on every dataset.
    use veridex_core::check::CheckContext;
    let metadata_only = CheckContext {
        frames_read: false,
        ..Default::default()
    };

    let no_tree = rig_with_calibration(None);
    assert!(autonomy::SensorFrameResolution
        .run_in(&no_tree, &metadata_only)
        .is_empty());
    // And it still speaks on a full run, or the guard would have removed the disclosure instead of
    // correcting its cause.
    assert!(!autonomy::SensorFrameResolution.run(&no_tree).is_empty());
}

#[test]
fn a_metadata_only_run_is_not_a_rig_whose_lidar_was_never_measured() {
    // The abstention's cause matters. Under `--metadata-only` no message body is opened, so *every*
    // point-cloud stream of *every* format carries no counts — and a finding saying so would blame
    // the data for a silence the request caused, beside a remedy telling the reader to go look in a
    // format that reads more. The run's own shape is already stated by `COVERAGE.METADATA_ONLY`, so
    // the check stands down entirely rather than reporting half a question.
    let d = cloud_with_counts(None);
    use veridex_core::check::CheckContext;
    let metadata_only = CheckContext {
        frames_read: false,
        ..Default::default()
    };
    assert!(autonomy::PointCloudDensity
        .run_in(&d, &metadata_only)
        .is_empty());
    let full = CheckContext {
        frames_read: true,
        ..Default::default()
    };
    assert_eq!(autonomy::PointCloudDensity.run_in(&d, &full).len(), 1);
}

// ---- AUTONOMY.CALIBRATION_AMBIGUOUS ----

#[test]
fn a_frame_with_two_parents_is_not_a_calibrated_rig() {
    // Two nodes each broadcast a transform for `lidar` — one from `base_link`, one from the
    // `velodyne_base` mount. The graph stays connected and every edge is individually valid, so
    // the completeness check counted one component and passed, and the per-sensor frame check found
    // the LiDAR reachable from the camera and passed. Both walk the graph undirected, which answers
    // whether the sensors *can* be related and nothing about whether the answer is unique. tf2
    // resolves the chain through whichever edge it latched, so the LiDAR sits at one of two poses
    // and the log does not say which.
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![
            xf("base_link", "lidar"),
            xf("velodyne_base", "lidar"),
            xf("base_link", "velodyne_base"),
            xf("base_link", "cam"),
        ],
        intrinsics: vec![intr("cam")],
    };
    let f = autonomy::CalibrationCompleteness.run(&rig_with_calibration(Some(cal)));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.CALIBRATION_AMBIGUOUS");
    assert_eq!(
        f[0].severity,
        Severity::Error,
        "which of two chains places the sensor is not a judgment call"
    );
    assert!(f[0].message.contains("`lidar`"), "{}", f[0].message);
    assert!(
        f[0].message.contains("base_link") && f[0].message.contains("velodyne_base"),
        "the finding must name both claimants, or there is nothing to reconcile: {}",
        f[0].message
    );
}

#[test]
fn a_long_drive_log_does_not_rewalk_its_transform_tree_per_episode() {
    // The same shape as the frame-resolution fix, one check over. The transform tree is
    // dataset-level and so is everything derived from it, but the tree was read inside the episode
    // loop: `break_is_localizable` rebuilt the set of every frame the tree names, and
    // `tf_component_count` rebuilt its whole adjacency and walked it, once per episode. Both counts
    // — episodes and transforms — come from the input file, so a 2,000-episode drive log with a
    // 20,000-frame tree paid their product for an answer identical on every episode.
    //
    // The episodes carry a spatial sensor that declares no frame, which is what forces the
    // disconnected-tree branch to be reached rather than deferred.
    let mut transforms: Vec<veridex_core::cdm::Transform> = (0..10_000u32)
        .map(|i| xf(&format!("root_a{i}"), &format!("leaf_a{i}")))
        .collect();
    // A second component, so the branch actually reports rather than returning early.
    transforms.extend((0..10_000u32).map(|i| xf(&format!("root_b{i}"), &format!("leaf_b{i}"))));
    let mut d = rig_with_calibration(Some(veridex_core::cdm::Calibration {
        transforms,
        intrinsics: vec![intr("cam")],
    }));
    let first = d.episodes[0].clone();
    for index in 1..2_000u64 {
        let mut ep = first.clone();
        ep.index = index;
        d.episodes.push(ep);
    }

    let started = std::time::Instant::now();
    let f = autonomy::CalibrationCompleteness.run(&d);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "the tree is read once for the dataset, not once per episode"
    );
    assert!(
        f.iter()
            .any(|x| x.code == "AUTONOMY.CALIBRATION_INCOMPLETE"
                && x.message.contains("disconnected")),
        "and the disconnected tree is still reported: {:?}",
        f.iter().take(3).collect::<Vec<_>>()
    );
}

#[test]
fn one_broken_calibration_is_one_finding_however_many_episodes_the_rig_recorded() {
    // The calibration is a dataset-level document, and both rules that judge it read `dataset` —
    // yet they were emitted inside the per-episode loop, so a 200-episode drive log reported the
    // same defect 200 times, buried the one actionable line, and inflated every rollup that counts
    // findings by episode. The sibling `autonomy.sensor-frame-resolution` claims each stream once
    // for exactly this reason.
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![
            xf("base_link", "lidar"),
            xf("velodyne_base", "lidar"),
            xf("base_link", "velodyne_base"),
            xf("base_link", "cam"),
        ],
        // An all-zero `CameraInfo` too, so both dataset-level codes are exercised at once.
        intrinsics: vec![veridex_core::cdm::CameraIntrinsics {
            fx: 0.0,
            fy: 0.0,
            ..intr("cam")
        }],
    };
    let mut d = rig_with_calibration(Some(cal));
    let first = d.episodes[0].clone();
    for index in 1..200u64 {
        let mut ep = first.clone();
        ep.index = index;
        d.episodes.push(ep);
    }
    let f = autonomy::CalibrationCompleteness.run(&d);
    let count = |code: &str| f.iter().filter(|x| x.code == code).count();
    assert_eq!(count("AUTONOMY.CALIBRATION_AMBIGUOUS"), 1, "{f:?}");
    assert_eq!(count("AUTONOMY.CALIBRATION_IMPLAUSIBLE"), 1, "{f:?}");
    assert!(
        f.iter()
            .filter(|x| x.code != "AUTONOMY.CALIBRATION_INCOMPLETE")
            .all(|x| x.location == veridex_core::check::Location::Dataset),
        "a dataset-level fact is located at the dataset: {f:?}"
    );
}

#[test]
fn a_transform_tree_that_closes_into_a_loop_has_no_root() {
    // `base_link` → `lidar` → `radar` → `base_link`. Every frame has exactly one parent, so the
    // multiple-parent rule says nothing, and the graph is one connected component. It is still not
    // a tree: there is no frame the rig is expressed in, and composing the transforms around the
    // loop does not return the identity it must.
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![
            xf("base_link", "lidar"),
            xf("lidar", "radar"),
            xf("radar", "base_link"),
            xf("base_link", "cam"),
        ],
        intrinsics: vec![intr("cam")],
    };
    let f = autonomy::CalibrationCompleteness.run(&rig_with_calibration(Some(cal)));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.CALIBRATION_AMBIGUOUS");
    assert!(f[0].message.contains("cycle"), "{}", f[0].message);
}

#[test]
fn a_file_naming_a_hundred_thousand_parents_for_one_frame_still_answers() {
    // Nothing caps how many transforms a log may carry, and the adapters key them by
    // `(parent, child)` — so every distinct parent a file names for one frame survives ingest. The
    // obvious pairwise form of the multiple-parent rule is quadratic in that number, which a
    // malformed rig chooses: 100k parents is 5e9 comparisons, a hang rather than a finding, reached
    // by exactly the malformed rigs the check exists for. The sweep answers the same question in
    // `O(k log k)` — and still answers it, rather than capping the input and going quiet.
    let mut transforms: Vec<veridex_core::cdm::Transform> = (0..100_000)
        .map(|i| xf(&format!("mount{i}"), "lidar"))
        .collect();
    transforms.push(xf("base_link", "cam"));
    let cal = veridex_core::cdm::Calibration {
        transforms,
        intrinsics: vec![intr("cam")],
    };
    let started = std::time::Instant::now();
    let f = autonomy::CalibrationCompleteness.run(&rig_with_calibration(Some(cal)));
    // The ceiling is 60 s, and the number is measured rather than picked. This input takes ~2.4 s
    // on the honest path alone and up to ~27 s while the rest of the workspace suite runs beside
    // it; the quadratic sweep it exists to catch takes ~108 s in a debug build. The bound has to
    // clear the second number and stay under the third. It used to be 10 s — below the loaded
    // honest time — so on a busy machine it failed, and said "quadratic" about code that is not.
    // A guard that cries wolf is one people learn to re-run instead of read.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(60),
        "the sweep must not be quadratic in the edge count a file chooses"
    );
    let ambiguous = f
        .iter()
        .find(|x| x.code == "AUTONOMY.CALIBRATION_AMBIGUOUS")
        .expect("it still reports the defect");
    // The count stays exact; only the enumeration is trimmed, so the message cannot grow with a
    // number the file chooses.
    assert!(
        ambiguous.message.len() < 500,
        "{} bytes",
        ambiguous.message.len()
    );
    assert!(
        ambiguous.message.contains("100000 different parents")
            && ambiguous.message.contains("more"),
        "{}",
        ambiguous.message
    );
}

#[test]
fn a_hundred_thousand_frame_loop_still_answers() {
    // A file chooses the loop's length as freely as it chooses the parent count: a chain of mount
    // frames closing on itself is a legal input. Asking whether every edge of the loop is valid at
    // once by comparing each pair would spend 5e9 comparisons here; the intervals share a common
    // point iff `max(start) <= min(end)`, which is one pass.
    let mut transforms: Vec<veridex_core::cdm::Transform> = (0..100_000u32)
        .map(|i| xf(&format!("m{i}"), &format!("m{}", (i + 1) % 100_000)))
        .collect();
    transforms.push(xf("base_link", "cam"));
    let cal = veridex_core::cdm::Calibration {
        transforms,
        intrinsics: vec![intr("cam")],
    };
    let started = std::time::Instant::now();
    let f = autonomy::CalibrationCompleteness.run(&rig_with_calibration(Some(cal)));
    // 60 s, for the reason spelled out on the sibling sweep above: the honest path runs in seconds
    // and the quadratic one in minutes, and the ceiling must sit between them with room for a
    // loaded machine — not at 10 s, which sat below the loaded honest time.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(60),
        "the loop's own length must not be a cost the file controls"
    );
    let cycle = f
        .iter()
        .find(|x| x.code == "AUTONOMY.CALIBRATION_AMBIGUOUS")
        .expect("the loop is still reported");
    // Naming all 100k frames would put a megabyte into one message, and every renderer downstream —
    // terminal, JSON, SARIF, the signed certificate — would carry it.
    assert!(
        cycle.message.len() < 500,
        "the rendering is bounded: {} bytes",
        cycle.message.len()
    );
    assert!(
        cycle.message.contains("100000 frames in the loop)"),
        "and says what it elided: {}",
        cycle.message
    );
}

#[test]
fn two_windows_that_touch_at_one_instant_do_overlap() {
    // A range ending at `t` and one starting at `t` are both valid at `t`, so the frame does have
    // two parents — at exactly one instant, but the transform there has two answers all the same.
    // Off-by-one at the boundary is how a sweep silently becomes a rule that misses its own case.
    let mut early = xf("base_link", "lidar");
    early.valid_to = Some(1_000);
    let mut late = xf("velodyne_base", "lidar");
    late.valid_from = Some(1_000);
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![early, late, xf("base_link", "cam")],
        intrinsics: vec![intr("cam")],
    };
    let f = autonomy::CalibrationCompleteness.run(&rig_with_calibration(Some(cal)));
    assert!(
        f.iter().any(|x| x.code == "AUTONOMY.CALIBRATION_AMBIGUOUS"),
        "{f:?}"
    );
}

#[test]
fn a_loop_that_never_closes_at_one_instant_is_not_a_loop() {
    // `base_link` → `lidar` → `radar` → `base_link`, but the closing edge is only valid *after* the
    // others stop. At no instant does the rig have a rootless tree, so there is nothing to report —
    // the same reasoning that keeps a re-parenting from being called an ambiguity. Without the
    // simultaneity condition this is a false accusation about a rig that recorded its
    // reconfiguration honestly.
    let mut closing = xf("radar", "base_link");
    closing.valid_from = Some(2_001);
    let mut a = xf("base_link", "lidar");
    a.valid_to = Some(2_000);
    let mut b = xf("lidar", "radar");
    b.valid_to = Some(2_000);
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![a, b, closing, xf("base_link", "cam")],
        intrinsics: vec![intr("cam")],
    };
    assert!(autonomy::CalibrationCompleteness
        .run(&rig_with_calibration(Some(cal)))
        .is_empty());
}

#[test]
fn a_loop_that_closes_for_one_instant_is_a_loop() {
    // The boundary of the rule above: the closing edge opens at exactly the instant the others
    // stop. All three are valid at that instant, so the tree really is rootless there — briefly,
    // and a transform composed around it is still not the identity. `max(start) <= min(end)` has to
    // hold at equality, or the rule silently misses every loop that meets rather than overlaps.
    let mut closing = xf("radar", "base_link");
    closing.valid_from = Some(2_000);
    let mut a = xf("base_link", "lidar");
    a.valid_to = Some(2_000);
    let mut b = xf("lidar", "radar");
    b.valid_to = Some(2_000);
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![a, b, closing, xf("base_link", "cam")],
        intrinsics: vec![intr("cam")],
    };
    let f = autonomy::CalibrationCompleteness.run(&rig_with_calibration(Some(cal)));
    assert!(
        f.iter().any(|x| x.code == "AUTONOMY.CALIBRATION_AMBIGUOUS"),
        "{f:?}"
    );
}

#[test]
fn a_recalibration_is_not_an_ambiguous_tree() {
    // The rig is re-parented partway through the log: `lidar` hangs off `base_link` for the first
    // half and off `velodyne_base` for the second. At no instant does it have two parents, so
    // nothing is ambiguous — flagging it would accuse a rig that recorded its recalibration
    // honestly, which is exactly what the validity ranges exist to express.
    let mut early = xf("base_link", "lidar");
    early.valid_to = Some(1_000);
    let mut late = xf("velodyne_base", "lidar");
    late.valid_from = Some(1_001);
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![
            early,
            late,
            xf("base_link", "velodyne_base"),
            xf("base_link", "cam"),
        ],
        intrinsics: vec![intr("cam")],
    };
    assert!(
        autonomy::CalibrationCompleteness
            .run(&rig_with_calibration(Some(cal)))
            .is_empty(),
        "a re-parenting across disjoint validity windows is a recalibration, not a loop"
    );
}

/// A rig whose cameras declare frames: `cams` names each camera stream's `frame_id`, so the same
/// camera can be published twice the way a bag republishes `image_raw` beside `compressed`.
fn rig_with_cameras(cams: &[(&str, &str)], cal: veridex_core::cdm::Calibration) -> Dataset {
    let mut streams = vec![
        rig_stream("lidar", Modality::PointCloud, 1_000_000_000),
        rig_stream("gnss", Modality::Gnss, 1_000_000_000),
        rig_stream("imu", Modality::Imu, 1_000_000_000),
    ];
    for (name, frame) in cams {
        let mut s = rig_stream(name, Modality::Video, 1_000_000_000);
        s.frame_id = Some((*frame).to_string());
        streams.push(s);
    }
    let mut d = dataset(vec![episode(0, streams)]);
    d.calibration = Some(cal);
    d
}

#[test]
fn one_camera_info_does_not_calibrate_six_cameras() {
    // A surround rig with one driver configured and five not. The intrinsics list is non-empty, so
    // the presence rule was satisfied and the `world-model-ready` calibration criterion reported
    // green over five cameras nothing can project into. Present for one camera is not present for
    // the rig.
    let cams: Vec<(String, String)> = (0..6)
        .map(|i| (format!("cam{i}"), format!("cam{i}_link")))
        .collect();
    let cams: Vec<(&str, &str)> = cams.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let mut transforms = vec![xf("base_link", "lidar")];
    for (_, frame) in &cams {
        transforms.push(xf("base_link", frame));
    }
    let cal = veridex_core::cdm::Calibration {
        transforms,
        intrinsics: vec![intr("cam0")],
    };
    let f = autonomy::CalibrationCompleteness.run(&rig_with_cameras(&cams, cal));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.CALIBRATION_INCOMPLETE");
    assert!(
        f[0].message.contains("6 camera(s)") && f[0].message.contains("1 set(s)"),
        "the finding must say how far short the rig is: {}",
        f[0].message
    );
}

#[test]
fn a_camera_published_twice_is_still_one_camera() {
    // A bag routinely carries `image_raw` beside a `compressed` republication of the same camera.
    // Counting topics would report this rig as short of intrinsics for publishing its camera twice
    // — a wrong accusation about a fully calibrated rig. A camera is a device, and the coordinate
    // frame is what identifies it.
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![xf("base_link", "lidar"), xf("base_link", "cam_link")],
        intrinsics: vec![intr("cam")],
    };
    assert!(autonomy::CalibrationCompleteness
        .run(&rig_with_cameras(
            &[
                ("cam/image_raw", "cam_link"),
                ("cam/compressed", "cam_link")
            ],
            cal
        ))
        .is_empty());
}

#[test]
fn a_camera_with_no_frame_is_not_counted_as_uncalibrated() {
    // With one camera declaring no frame the rig's camera count is a guess, and guessing high is
    // exactly the wrong accusation. The undeclared frame is already reported on its own, by
    // `AUTONOMY.SENSOR_FRAME_UNDECLARED`.
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![xf("base_link", "lidar"), xf("base_link", "cam_link")],
        intrinsics: vec![intr("cam_a")],
    };
    let mut d = rig_with_cameras(&[("cam_a", "cam_link"), ("cam_b", "cam_link_b")], cal);
    for s in d.episodes[0].streams.iter_mut() {
        if s.name == "cam_b" {
            s.frame_id = None;
        }
    }
    assert!(!autonomy::CalibrationCompleteness
        .run(&d)
        .iter()
        .any(|f| f.message.contains("camera(s) but only")));
}

#[test]
fn a_well_formed_tree_carries_no_ambiguity_finding() {
    // The control: one root, one parent per frame, no loop. A republished identical edge is what
    // `/tf` emits every tick and what the adapters collapse by `(parent, child)`; it must not read
    // as a second parent.
    let cal = veridex_core::cdm::Calibration {
        transforms: vec![
            xf("base_link", "lidar"),
            xf("base_link", "lidar"),
            xf("base_link", "cam"),
            xf("lidar", "radar"),
        ],
        intrinsics: vec![intr("cam")],
    };
    assert!(autonomy::CalibrationCompleteness
        .run(&rig_with_calibration(Some(cal)))
        .is_empty());
}

#[test]
fn an_attested_element_is_not_also_reported_missing() {
    // The same report said both. The trust score counts an attested element as covered — that is
    // what an attestation is for, and `PROVENANCE.ATTESTED` names the key that signed it — while
    // `provenance.completeness` ran against the raw dataset and reported it missing, with a remedy
    // ("attest this element") the reader had already followed.
    use veridex_core::check::{Check, CheckContext};
    let d = dataset(vec![episode(0, vec![])]);
    let context = CheckContext {
        frames_read: true,
        attested_keys: vec!["clock".to_string(), "license".to_string()],
        sampled: false,
    };
    let codes: Vec<String> = provenance::ProvenanceCompleteness
        .run_in(&d, &context)
        .into_iter()
        .map(|f| f.code)
        .collect();
    assert!(
        !codes.iter().any(|c| c == "PROVENANCE.MISSING_CLOCK"),
        "an attested clock is not missing: {codes:?}"
    );
    assert!(
        !codes.iter().any(|c| c == "PROVENANCE.MISSING_LICENSE"),
        "{codes:?}"
    );
    // Everything nobody attested is still reported, so the silence is scoped to what was claimed.
    assert!(
        codes.iter().any(|c| c == "PROVENANCE.MISSING_SENSOR"),
        "{codes:?}"
    );
    assert!(
        codes.iter().any(|c| c == "PROVENANCE.MISSING_UPSTREAM"),
        "{codes:?}"
    );

    // With nothing attested, every element is reported as before.
    let codes: Vec<String> = provenance::ProvenanceCompleteness
        .run_in(&d, &CheckContext::default())
        .into_iter()
        .map(|f| f.code)
        .collect();
    assert!(
        codes.iter().any(|c| c == "PROVENANCE.MISSING_CLOCK"),
        "{codes:?}"
    );
}

#[test]
fn a_gnss_coordinate_outside_the_possible_range_is_flagged() {
    // A satellite fix is the one rig measurement whose validity has an absolute physical answer: a
    // latitude outside ±90° is not a place. When one appears the receiver, the unit conversion or
    // the field order is wrong — and every use of the trajectory is wrong with it, silently,
    // because the numbers still look like coordinates.
    let span = |min: f64, max: f64| stats(min, max, (min + max) / 2.0, 0.0);
    let gnss = |lat: (f64, f64), lon: (f64, f64)| {
        let mut s = rig_stream("/gps/fix", Modality::Gnss, 1_000_000_000);
        s.dim_names = Some(vec![
            "latitude".into(),
            "longitude".into(),
            "altitude".into(),
        ]);
        s.observed_dim_stats = Some(vec![
            veridex_core::cdm::DimStats {
                dim: 0,
                stats: span(lat.0, lat.1),
            },
            veridex_core::cdm::DimStats {
                dim: 1,
                stats: span(lon.0, lon.1),
            },
        ]);
        s
    };
    let run = |s| {
        autonomy::GnssPlausibility
            .run(&dataset(vec![episode(0, vec![s])]))
            .into_iter()
            .map(|f| (f.code, f.message))
            .collect::<Vec<_>>()
    };

    // Radians mistaken for degrees, or a scaled integer read raw: latitude past the pole.
    let out = run(gnss((37.4, 214.0), (-122.1, -122.0)));
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0].0, "AUTONOMY.GNSS_IMPLAUSIBLE");
    assert!(out[0].1.contains("latitude of 214"), "{}", out[0].1);

    // And the other bound, on the other field.
    let out = run(gnss((37.4, 37.5), (-200.0, -122.0)));
    assert_eq!(out.len(), 1, "{out:?}");
    assert!(out[0].1.contains("longitude of -200"), "{}", out[0].1);

    // An ordinary fix says nothing.
    assert!(run(gnss((37.4, 37.5), (-122.2, -122.1))).is_empty());
}

#[test]
fn the_poles_and_the_antimeridian_are_places() {
    // The bound is inclusive, and nothing pinned it: a mutation sweep flipping `<` to `<=` at both
    // GNSS comparisons left the whole suite green, so the rule could have been silently narrowed to
    // reject exactly ±90° and ±180° — a drive over the pole or across the antimeridian, which are
    // real places a receiver reports. Pinned on both sides of both bounds: the extreme itself is
    // fine, and one ulp past it is not.
    let span = |min: f64, max: f64| stats(min, max, (min + max) / 2.0, 0.0);
    let gnss = |lat: (f64, f64), lon: (f64, f64)| {
        let mut s = rig_stream("/gps/fix", Modality::Gnss, 1_000_000_000);
        s.dim_names = Some(vec!["latitude".into(), "longitude".into()]);
        s.observed_dim_stats = Some(vec![
            veridex_core::cdm::DimStats {
                dim: 0,
                stats: span(lat.0, lat.1),
            },
            veridex_core::cdm::DimStats {
                dim: 1,
                stats: span(lon.0, lon.1),
            },
        ]);
        autonomy::GnssPlausibility
            .run(&dataset(vec![episode(0, vec![s])]))
            .iter()
            .filter(|f| f.code == "AUTONOMY.GNSS_IMPLAUSIBLE")
            .count()
    };

    // Exactly at the bounds: the South Pole, the North Pole, and both ends of the antimeridian.
    assert_eq!(gnss((-90.0, 90.0), (-180.0, 180.0)), 0);
    // One representable step past any of them is not a place.
    assert_eq!(
        gnss((f64::from_bits((-90.0f64).to_bits() + 1), 0.0), (0.0, 0.0)),
        1
    );
    assert_eq!(
        gnss((0.0, f64::from_bits(90.0f64.to_bits() + 1)), (0.0, 0.0)),
        1
    );
    assert_eq!(
        gnss((0.0, 0.0), (f64::from_bits((-180.0f64).to_bits() + 1), 0.0)),
        1
    );
    assert_eq!(
        gnss((0.0, 0.0), (0.0, f64::from_bits(180.0f64.to_bits() + 1))),
        1
    );
}

#[test]
fn a_receiver_that_never_acquired_a_fix_is_flagged_but_a_real_place_is_not() {
    // Null Island is a real point in the Gulf of Guinea, so this is judged by exact equality across
    // every frame: a receiver that never got a fix reports precisely zero, and a vehicle that
    // genuinely drove there would not hold six decimal places of zero for a whole recording.
    let span = |min: f64, max: f64| stats(min, max, (min + max) / 2.0, 0.0);
    let with = |lat: (f64, f64), lon: (f64, f64)| {
        let mut s = rig_stream("/gps/fix", Modality::Gnss, 1_000_000_000);
        s.dim_names = Some(vec!["latitude".into(), "longitude".into()]);
        s.observed_dim_stats = Some(vec![
            veridex_core::cdm::DimStats {
                dim: 0,
                stats: span(lat.0, lat.1),
            },
            veridex_core::cdm::DimStats {
                dim: 1,
                stats: span(lon.0, lon.1),
            },
        ]);
        autonomy::GnssPlausibility
            .run(&dataset(vec![episode(0, vec![s])]))
            .into_iter()
            .map(|f| f.code)
            .collect::<Vec<_>>()
    };

    assert_eq!(
        with((0.0, 0.0), (0.0, 0.0)),
        vec!["AUTONOMY.GNSS_UNSET".to_string()]
    );
    // A drive that actually passes through 0,0 moves, so it is not every frame.
    assert!(with((-0.001, 0.001), (-0.001, 0.001)).is_empty());
    // And one coordinate pinned at zero while the other moves is not the unset case.
    assert!(with((0.0, 0.0), (-122.2, -122.1)).is_empty());
}

#[test]
fn a_gnss_stream_nobody_measured_is_not_reported_plausible() {
    // A check that cannot see the values must not report them sound — and must not stay quiet about
    // it either. The absence used to be left to `STATISTICAL.UNMEASURED_VALUES`, which does report
    // it, but that finding belongs to `statistical.value-measurability`: a different check id, so
    // `world-model-ready` still counted *this* check as passed and attested "every satellite fix is
    // a possible place" over coordinates nobody decoded. A criterion is judged by its own check's
    // findings, so the disclosure has to come from here.
    let s = rig_stream("/gps/fix", Modality::Gnss, 1_000_000_000);
    let f = autonomy::GnssPlausibility.run(&dataset(vec![episode(0, vec![s])]));
    assert_eq!(
        f.iter().map(|x| x.code.as_str()).collect::<Vec<_>>(),
        vec!["AUTONOMY.GNSS_UNMEASURED"],
        "the abstention, and no verdict about the coordinates"
    );
    assert_eq!(f[0].severity, Severity::Info, "not a fault in the data");
    assert!(
        f[0].message.contains("/gps/fix"),
        "and it names the stream: {}",
        f[0].message
    );
}

/// A receiver that reported no fix is not a receiver that reported a plausible one.
///
/// The values half of a `NavSatFix` is what every other GNSS rule reads, and a no-fix message
/// contributes none — so the outage leaves no trace anywhere else: the message still arrived, so the
/// frame count, the cadence and the span are a healthy receiver's, and the fixes that did land are
/// ordinary coordinates that `autonomy.gnss-plausibility` passes. Only the count says otherwise.
#[test]
fn a_receiver_that_reported_no_fix_for_most_of_a_drive_is_flagged() {
    let ts: Vec<i64> = (0..100).map(|i| i * 100_000_000).collect();
    let with = |unfixed: u64| {
        let mut s = rig_stream_ts("gnss", Modality::Gnss, &ts);
        s.observed_fix_availability = Some(veridex_core::cdm::FixAvailability {
            message_count: 100,
            unfixed,
        });
        dataset(vec![episode(0, vec![s])])
    };

    let f = autonomy::GnssFixAvailability::default().run(&with(80));
    assert_eq!(f.len(), 1, "80 of 100 unfixed is past the default half");
    assert_eq!(f[0].code, "AUTONOMY.GNSS_NO_FIX");
    assert_eq!(f[0].severity, Severity::Error);
    assert!(f[0].message.contains("80 of 100"), "{}", f[0].message);
    assert!(f[0].message.contains("80%"), "{}", f[0].message);

    // A receiver that never lost the sky says nothing.
    assert!(autonomy::GnssFixAvailability::default()
        .run(&with(0))
        .is_empty());

    // A stream that carried no `NavSatFix` at all is still not accused of losing its fix — the
    // absence of the summary is not an absence of fixes — but it is disclosed rather than passed
    // over, because this check's silence is the exact shape of the fault it exists to catch: an
    // outage leaves the frame count, the cadence and the span intact.
    let no_summary = dataset(vec![episode(
        0,
        vec![rig_stream_ts("gnss", Modality::Gnss, &ts)],
    )]);
    let f = autonomy::GnssFixAvailability::default().run(&no_summary);
    assert_eq!(
        f.iter().map(|x| x.code.as_str()).collect::<Vec<_>>(),
        vec!["AUTONOMY.GNSS_STATUS_UNREAD"],
        "the abstention, never AUTONOMY.GNSS_NO_FIX"
    );
    assert_eq!(f[0].severity, Severity::Info, "not a fault in the data");
}

/// The unfixed-fraction threshold is a boundary its wording promises.
///
/// `world-model-ready` attests "no satellite receiver reporting no fix for more than 5% of its
/// messages", and the rule is `fraction > max_unfixed_fraction` — so exactly the threshold passes,
/// which is what "more than" means. Reachable exactly, because the fraction is a ratio of whole
/// messages. Pinned in both directions: the largest share that passes and the smallest that does
/// not, so flipping the comparison fails here rather than silently turning an honest tunnel into a
/// finding.
#[test]
fn the_unfixed_fraction_threshold_is_a_boundary_the_wording_promises() {
    let ts: Vec<i64> = (0..100).map(|i| i * 100_000_000).collect();
    let judged = |limit: f64, unfixed: u64| {
        let mut s = rig_stream_ts("gnss", Modality::Gnss, &ts);
        s.observed_fix_availability = Some(veridex_core::cdm::FixAvailability {
            message_count: 100,
            unfixed,
        });
        autonomy::GnssFixAvailability {
            max_unfixed_fraction: limit,
        }
        .run(&dataset(vec![episode(0, vec![s])]))
        .len()
    };

    // The catalog default, one half.
    assert_eq!(judged(0.5, 50), 0, "exactly 50% is not more than 50%");
    assert_eq!(judged(0.5, 51), 1, "51% is");

    // The threshold `world-model-ready` tightens to, and the number its criterion prints.
    assert_eq!(judged(0.05, 5), 0, "exactly 5% is not more than 5%");
    assert_eq!(judged(0.05, 6), 1, "6% is");
}

// ---------------------------------------------------------------------------
// Finding messages must be bounded by the catalog, never by the file
// ---------------------------------------------------------------------------
//
// Nothing caps how many streams a file declares or how many labels it carries, so any list joined
// verbatim into a finding message is sized by the input. A finding message is not a debug print: it
// reaches the terminal, the JSON report, the SARIF and the HTML, so an unbounded one is a legal file
// turning a report into hundreds of megabytes. Every other family already names a few and counts the
// rest; these two were joining the whole list.

/// Streams that all normalize to the same key, so they form one ambiguous group.
fn ambiguous_stream_group(n: usize) -> Vec<veridex_core::cdm::Stream> {
    // Case permutations of one base name: `observation_camera`, `Observation_camera`,
    // `oBservation_camera`, … — distinct names, one normalized form, and all exactly the same length,
    // so the byte counts below measure the code rather than the fixture. The check emits one finding
    // per member of the group, each of which was listing every *other* member: quadratic in bytes.
    assert!(n <= 1 << 17, "18 letters gives 2^18 case permutations");
    (0..n)
        .map(|i| {
            let mut bit = 0;
            let name: String = "observation_camera"
                .chars()
                .map(|c| {
                    if !c.is_ascii_alphabetic() {
                        return c;
                    }
                    let upper = i >> bit & 1 == 1;
                    bit += 1;
                    if upper {
                        c.to_ascii_uppercase()
                    } else {
                        c
                    }
                })
                .collect();
            stream(&name, "c", None, &[0, 1])
        })
        .collect()
}

#[test]
fn an_ambiguous_stream_group_does_not_name_every_member_in_every_message() {
    let n = 2_000;
    let d = dataset(vec![episode(0, ambiguous_stream_group(n))]);
    let f = semantic::StreamKeyClarity.run(&d);
    assert_eq!(f.len(), n, "one finding per member of the group");

    let longest = f.iter().map(|x| x.message.len()).max().unwrap();
    assert!(
        longest < 400,
        "a message must be bounded by the catalog, not by the file: longest is {longest} bytes \
         across {n} streams"
    );
    // Linear, not quadratic. Each message names at most four of the group, so the whole report is
    // bounded by a per-finding constant — with the unpatched check this was 497 MB.
    let total: usize = f.iter().map(|x| x.message.len()).sum();
    assert!(
        total < 400 * n,
        "and the report as a whole must stay linear in the stream count, not quadratic: \
         {total} bytes across {n} streams"
    );
    // Still says what it found: the count of the others, and at least one of their names.
    assert!(
        f[0].message.contains("more") || f[0].message.matches('`').count() >= 4,
        "the message must still name some of the group: {}",
        f[0].message
    );
}

#[test]
fn conflicting_annotations_at_one_timestamp_do_not_all_reach_the_message() {
    let n = 2_000;
    let labels: Vec<veridex_core::cdm::Label> = (0..n)
        .map(|i| lang(&format!("instruction number {i}"), Some(5)))
        .collect();
    let d = dataset(vec![episode_with_labels(0, labels)]);
    let f = semantic::AnnotationIntegrity.run(&d);
    let conflict: Vec<_> = f
        .iter()
        .filter(|x| x.code == "SEMANTIC.ANNOTATION_CONFLICT")
        .collect();
    assert_eq!(conflict.len(), 1, "one conflict finding for the timestamp");
    assert!(
        conflict[0].message.len() < 400,
        "a message must be bounded by the catalog, not by the file: {} bytes for {n} annotations",
        conflict[0].message.len()
    );
    // The count is the part that must survive: 2000 conflicting instructions is the headline.
    assert!(
        conflict[0].message.contains(&n.to_string()),
        "the full count must still be stated: {}",
        conflict[0].message
    );
}

// ---------------------------------------------------------------------------
// Abstention codes are declared, and the declaration cannot drift
// ---------------------------------------------------------------------------

#[test]
fn every_abstention_code_in_the_catalog_is_declared_as_one() {
    // `Check::abstention_codes` is what lets a summarizer tell "I could not measure this" apart from
    // "I measured this and it is wrong". A new abstention code that nobody declares is a disclosure
    // nothing can recognize, which is the same silence the abstention finding was introduced to
    // break — so this holds the declaration to the catalog in both directions.
    //
    // The vocabulary is the naming convention the catalog already uses for these codes. It is a
    // heuristic for *finding* them, not the definition: the declaration is authoritative, and a code
    // that reads like an abstention but is not gets an entry in the exceptions below with a reason.
    const VOCABULARY: &[&str] = &[
        "UNMEASURED",
        "UNMEASURABLE",
        "UNCOMPARED",
        "UNCHECKED",
        "UNREAD",
        "UNFINGERPRINTED",
        "UNDECLARED",
        // "the value was read and this check cannot classify it", which is an abstention for the
        // same reason the rest are: the question was never answered.
        "UNRECOGNIZED",
        // "the rig said nothing this run could read" — the same silence as the rest.
        "UNREPORTED",
        // A code whose *local part begins* `NO_` says the question had nothing to be asked about:
        // `SEMANTIC.NO_TASKS`, `SEMANTIC.NO_ANNOTATIONS`, `STATISTICAL.NO_STORED_STATS`. The dot
        // matters — a bare `NO_` would also match `AUTONOMY.GNSS_NO_FIX`, which is the opposite
        // thing: a receiver that was read and reported no fix, which is a measurement.
        ".NO_",
    ];
    // Codes a signal below flags that report a *fault*, not an abstention. Each needs a reason.
    const NOT_ABSTENTIONS: &[&str] = &[
        // The media is present and does not parse. That is a defect in the file, not a gap in what
        // Veridex looked at — the check reached the bytes and they were wrong.
        "VIDEO.MEDIA_UNREADABLE",
        // The three below are matched by the documentation signal only, because their rows explain
        // what a *reader* loses, not what the check could not do. All three are measurements that
        // came back wrong.
        //
        // The calibration is present and arithmetically unusable — a focal length of zero is a
        // defect in the document, not an absence of one.
        "AUTONOMY.CALIBRATION_IMPLAUSIBLE",
        // The tree exists and the sensor is in it; no chain reaches the camera. That is a measured
        // property of the tree, not a gap in what was read.
        "AUTONOMY.SENSOR_FRAME_UNRELATED",
        // The stored statistics were read and disagree with the recomputed ones. A disagreement is
        // the strongest measurement this family makes.
        "STATISTICAL.STATS_STALE",
        // The message bodies are present and do not parse — the same fact as
        // `VIDEO.MEDIA_UNREADABLE` one format down. The check reached the bytes and they are not
        // the message.
        "AUTONOMY.MESSAGE_BODY_UNDECODED",
        // Reads like an abstention by name, and is a fault: a spatial sensor on a rig with a
        // transform tree that declares no coordinate frame is a *recording* missing something it
        // should state — an unconfigured driver publishing an empty `header.frame_id`. Veridex
        // looked and the data did not say, which is the opposite of Veridex not looking. Its
        // sibling `STRUCTURAL.FRAME_COUNT_UNDECLARED` genuinely is an abstention: there, the
        // *format* states no total and no recording of it could.
        "AUTONOMY.SENSOR_FRAME_UNDECLARED",
    ];
    // How an abstention row reads in `docs/checks.md`. A second, independent signal to the naming
    // vocabulary, because the two miss different things: `STATISTICAL.NO_STORED_STATS` means
    // "two rules had nothing to compare against" and carries none of the words above, so the name
    // signal alone passed over it for as long as it existed. The documentation is where the meaning
    // of a code actually lives, which is why it is worth reading here.
    const DOC_PHRASES: &[&str] = &[
        "had nothing to",
        "nothing to measure",
        "nothing to compare",
        "could not be resolved",
    ];
    let doc = std::fs::read_to_string(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("docs/checks.md"),
    )
    .expect("docs/checks.md is readable");
    // The row for `code`, if the page has one. Codes are documented one per table row.
    let documented_as_abstention = |code: &str| -> bool {
        doc.lines()
            .find(|line| line.starts_with('|') && line.contains(&format!("`{code}`")))
            .is_some_and(|row| DOC_PHRASES.iter().any(|p| row.contains(p)))
    };

    let engine = veridex_core::checks::default_engine().unwrap();
    let mut undeclared: Vec<String> = Vec::new();
    let mut misdeclared: Vec<String> = Vec::new();

    for check in engine.catalog() {
        let declared = check.abstention_codes;
        for code in declared {
            assert!(
                check.finding_codes.contains(code),
                "{} declares abstention `{code}` that is not one of its finding codes",
                check.id
            );
        }
        for code in check.finding_codes {
            let looks_like =
                VOCABULARY.iter().any(|v| code.contains(v)) || documented_as_abstention(code);
            let is_declared = declared.contains(code);
            if looks_like && !is_declared && !NOT_ABSTENTIONS.contains(code) {
                undeclared.push(format!("{} / {code}", check.id));
            }
            if !looks_like && is_declared {
                misdeclared.push(format!("{} / {code}", check.id));
            }
        }
    }

    // The converse of the exception list, which is the direction that catches a contradiction
    // between the code and the reason recorded beside it: an entry here claims a code is *not* an
    // abstention, so nothing may declare it as one. `VIDEO.MEDIA_UNREADABLE` was listed here as a
    // fault and declared as an abstention at the same time, and without this the guard was happy —
    // the entry only exempted it from the check above. The label would then have offered "could not
    // measure" for a video container that was read and would not parse, at error severity.
    for code in NOT_ABSTENTIONS {
        for check in engine.catalog() {
            assert!(
                !check.abstention_codes.contains(code),
                "`{code}` is recorded as a fault rather than an abstention, but {} declares it as \
                 one — the code and the reason disagree",
                check.id
            );
        }
    }

    assert!(
        undeclared.is_empty(),
        "these read as abstentions — by name or by how docs/checks.md describes them — and are not \
         declared. Add them to the check's `abstention_codes`, or to NOT_ABSTENTIONS with a \
         reason: {undeclared:?}"
    );
    // A code declared as an abstention that does not read like one is fine in principle, but it
    // means the vocabulary above no longer finds every abstention, so the guard has gone soft.
    assert!(
        misdeclared.is_empty(),
        "declared as abstentions but outside the naming vocabulary, so this guard can no longer \
         find their siblings — extend VOCABULARY: {misdeclared:?}"
    );
    // And the guard must actually be guarding something.
    let total: usize = engine
        .catalog()
        .iter()
        .map(|c| c.abstention_codes.len())
        .sum();
    assert!(
        total >= 8,
        "the catalog's abstentions should all be declared; found {total}"
    );
}

// ---------------------------------------------------------------------------
// No finding may report a number that is not a number
// ---------------------------------------------------------------------------

/// Whether `message` renders a non-finite float.
///
/// Rust formats those as `inf`, `-inf` and `NaN`, and neither a whole-word nor a plain-substring
/// test finds them reliably. A token comparison misses `{ratio:.1}x` with an infinite ratio, which
/// renders as `infx longer than` and reads as the single word `infx` — the real defect this test was
/// written for. A substring test flags `provenance`, which contains `nan`.
///
/// The rule that separates them: a formatted number never begins in the middle of a word. So an
/// occurrence counts only when what precedes it is not a letter.
fn reports_a_non_number(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    ["nan", "inf"].iter().any(|needle| {
        lower
            .match_indices(needle)
            .any(|(at, _)| at == 0 || !bytes[at - 1].is_ascii_alphabetic())
    })
}

/// A rig sensor whose frames land on `ts`, for the degenerate-timing cases.
fn rig_stream_at(name: &str, modality: Modality, ts: &[i64]) -> Stream {
    let mut s = stream(name, "rig", None, ts);
    s.modality = modality;
    s.frame_id = Some(format!("{name}_frame"));
    s
}

/// Codes whose whole subject is a value that is not a number, so their message says so on purpose.
/// Every other code naming one is reporting arithmetic that escaped a guard.
const NON_FINITE_IS_THE_SUBJECT: &[&str] = &[
    "STATISTICAL.NON_FINITE",
    "STATISTICAL.NON_FINITE_OBSERVED",
    "AUTONOMY.EGO_POSE_NON_FINITE",
    "AUTONOMY.CALIBRATION_IMPLAUSIBLE",
];

#[test]
fn a_degenerate_stream_never_puts_nan_or_infinity_in_a_finding() {
    // Half the checks divide by something the data supplies — a median inter-frame interval, a mean,
    // an episode duration, a standard deviation — and each is guarded by a `<= 0.0` test that sends
    // the degenerate case down an abstain path instead. Those guards are load-bearing for the
    // *report*, not just for arithmetic: past them, a f64 division yields `inf` or `NaN`, and the
    // finding says the streams "drift by NaN ms" or that "inf%" of values are pinned. A reader
    // cannot act on that, and it is signed into the run's verdict like any other sentence.
    //
    // A threshold mutation sweep found all five of those guards unpinned: flipping `<= 0.0` to
    // `< 0.0` — so that exactly zero flows through — left the whole suite green. Every degenerate
    // shape below is one a legal file produces.
    let zero_interval: Vec<i64> = vec![0; 12]; // every frame at the same instant
    let one_frame: Vec<i64> = vec![5_000_000];
    let two_same: Vec<i64> = vec![7, 7];

    let mut flat = stream("flat", "c", Some(100.0), &zero_interval);
    flat.stats = Some(veridex_core::cdm::StreamStats {
        min: 0.0,
        max: 0.0,
        mean: 0.0,
        std: 0.0,
    });
    flat.observed_stats = Some(veridex_core::cdm::StreamStats {
        min: 0.0,
        max: 0.0,
        mean: 0.0,
        std: 0.0,
    });

    let cases: Vec<(&str, Dataset)> = vec![
        (
            "every frame at one instant",
            dataset(vec![episode(
                0,
                vec![stream("s", "c", None, &zero_interval)],
            )]),
        ),
        (
            "a zero-rate declaration beside a zero span",
            dataset(vec![episode(0, vec![flat.clone()])]),
        ),
        (
            "single-frame streams sharing a clock",
            dataset(vec![episode(
                0,
                vec![
                    stream("a", "c", None, &one_frame),
                    stream("b", "c", None, &one_frame),
                ],
            )]),
        ),
        (
            // A *majority* of zero-duration episodes, so the median is zero, beside two that are
            // not — which is what makes the division reachable. With every duration equal to the
            // median nothing is an outlier and nothing divides; with a zero median and a non-zero
            // episode, `d / median` is the ratio the message reports.
            //
            // `duration_ns()` reads the declared bounds, so an episode has to *state* its duration.
            "a zero median duration beside episodes that are not zero",
            dataset(
                (0..5)
                    .map(|i| {
                        let mut ep = episode(i, vec![stream("s", "c", None, &two_same)]);
                        ep.start_ts = Some(0);
                        ep.end_ts = Some(if i < 3 { 0 } else { 5_000_000 });
                        ep
                    })
                    .collect(),
            ),
        ),
        (
            // The autonomy family has its own divide-by-a-median, and it only runs on a rig: three
            // rig sensors of two modalities. Every one of them sampling at one instant is what a
            // recorder writing a stuck timestamp produces.
            "a rig whose sensors all stopped the clock",
            dataset(vec![episode(
                0,
                vec![
                    rig_stream_at("lidar", Modality::PointCloud, &zero_interval),
                    rig_stream_at("imu", Modality::Imu, &zero_interval),
                    rig_stream_at("gnss", Modality::Gnss, &zero_interval),
                ],
            )]),
        ),
    ];

    let engine = veridex_core::checks::default_engine().unwrap();
    for (what, d) in cases {
        let hash = veridex_core::content_hash(&d);
        let verdict = engine.run(&d, hash, &veridex_core::RunConfig::default());
        for f in &verdict.findings {
            // The `message` alone: `risk` and `remedy` are authored prose and several legitimately
            // use the word — "whether these streams hold a saturated actuator, a NaN, a stuck
            // sensor" is advice, not a measurement. Formatted numbers only reach the message.
            if NON_FINITE_IS_THE_SUBJECT.contains(&f.code.as_str()) {
                continue;
            }
            assert!(
                !reports_a_non_number(&f.message),
                "`{what}` produced `{}` reporting a non-number: {}",
                f.code,
                f.message
            );
        }
        // And nothing crashed on the way: a check that panicked would be recorded rather than
        // reported, which is the other way this silence could look like a pass.
        assert!(
            verdict.errored_checks.is_empty(),
            "`{what}` crashed a check: {:?}",
            verdict.errored_checks
        );
    }
}

// ---------------------------------------------------------------------------
// Every deferral is honored by the check it names
// ---------------------------------------------------------------------------

#[test]
fn a_case_one_check_defers_is_reported_by_the_check_it_defers_to() {
    // The catalog is full of deliberate hand-offs — "a fully constant stream is
    // `STATISTICAL.DEGENERATE`'s concern and is left to it", "a non-positive interval is
    // Monotonicity's concern", "an empty episode is `DegenerateEpisode`'s concern". Each is the right
    // call: one defect reported once, by the check whose question it is.
    //
    // What makes them worth guarding is that a deferral is a *claim about another check*, and nothing
    // rechecks it. `structural.frozen-episode` exists because a teleoperation session where the robot
    // never moved fell exactly between two checks that each deferred to the other, and this session
    // found two more where an autonomy criterion stayed green because the check that would have
    // spoken was a different check id. A hand-off nobody catches is silence with a comment on it.
    //
    // So: build the deferred case, run the whole engine, and require the named code to appear.
    let engine = veridex_core::checks::default_engine().unwrap();
    let report = |d: &Dataset| -> Vec<String> {
        let hash = veridex_core::content_hash(d);
        engine
            .run(d, hash, &veridex_core::RunConfig::default())
            .findings
            .iter()
            .map(|f| f.code.clone())
            .collect()
    };

    // `statistical.saturation` leaves a fully constant stream to `STATISTICAL.DEGENERATE`.
    let mut constant = stream("constant", "c", None, &[0, 1_000_000, 2_000_000, 3_000_000]);
    let flat = veridex_core::cdm::StreamStats {
        min: 4.0,
        max: 4.0,
        mean: 4.0,
        std: 0.0,
    };
    constant.stats = Some(flat);
    constant.observed_stats = Some(flat);
    let codes = report(&dataset(vec![episode(0, vec![constant])]));
    assert!(
        codes.iter().any(|c| c == "STATISTICAL.DEGENERATE"),
        "a fully constant stream is deferred to STATISTICAL.DEGENERATE, which must report it: \
         {codes:?}"
    );

    // `temporal.jitter` leaves a non-positive interval to `temporal.monotonicity`.
    let backwards = stream(
        "back",
        "c",
        None,
        &[0, 3_000_000, 2_000_000, 5_000_000, 9_000_000],
    );
    let codes = report(&dataset(vec![episode(0, vec![backwards])]));
    assert!(
        codes.iter().any(|c| c == "TEMPORAL.NON_MONOTONIC"),
        "a backwards interval is deferred to monotonicity, which must report it: {codes:?}"
    );

    // `structural.stream-presence` leaves an episode with no streams to `structural.degenerate-episode`.
    let codes = report(&dataset(vec![
        episode(0, vec![stream("s", "c", None, &[0, 1_000_000])]),
        episode(1, vec![]),
    ]));
    assert!(
        codes.iter().any(|c| c == "STRUCTURAL.EMPTY_EPISODE"),
        "an episode with no streams is deferred to the degenerate-episode check: {codes:?}"
    );

    // A control, so each assertion above is known to be driven by its fixture rather than by
    // something the engine says about any dataset: healthy data produces none of these codes.
    let mut healthy = stream("ok", "c", None, &[0, 1_000_000, 2_000_000, 3_000_000]);
    healthy.stats = Some(veridex_core::cdm::StreamStats {
        min: 0.0,
        max: 9.0,
        mean: 4.0,
        std: 2.0,
    });
    healthy.observed_stats = healthy.stats;
    let codes = report(&dataset(vec![episode(0, vec![healthy])]));
    for bad in [
        "STATISTICAL.DEGENERATE",
        "TEMPORAL.NON_MONOTONIC",
        "STRUCTURAL.EMPTY_EPISODE",
    ] {
        assert!(
            !codes.iter().any(|c| c == bad),
            "the control must not produce `{bad}`, or the assertions above prove nothing: {codes:?}"
        );
    }

    // `statistical.saturation` leaves non-finite stored bounds to `STATISTICAL.NON_FINITE`, which
    // reads the *stored* statistics — the CDM deserializes, so a JSON CDM can carry them.
    let mut nonfinite = stream("nf", "c", None, &[0, 1_000_000, 2_000_000]);
    nonfinite.stats = Some(veridex_core::cdm::StreamStats {
        min: f64::NAN,
        max: 1.0,
        mean: 0.5,
        std: 0.1,
    });
    let codes = report(&dataset(vec![episode(0, vec![nonfinite])]));
    assert!(
        codes.iter().any(|c| c.contains("NON_FINITE")),
        "a non-finite stored bound is deferred to the non-finite rules: {codes:?}"
    );
}

/// A dataset recording each of `licenses` as a `license` provenance element — the first at dataset
/// scope, any further ones at episode scope, which is the shape a pooled dataset has.
fn dataset_licensed(licenses: &[&str]) -> Dataset {
    let mut d = dataset(
        (0..licenses.len() as u64)
            .map(|i| episode(i, vec![stream("s", "c", None, &[0, 1])]))
            .collect(),
    );
    d.provenance = licenses
        .iter()
        .enumerate()
        .map(|(i, l)| Provenance {
            scope: if i == 0 {
                ProvenanceScope::Dataset
            } else {
                ProvenanceScope::Episode(i as u64)
            },
            elements: vec![el("license", Some(l), ProvenanceClass::Known)],
        })
        .collect();
    d
}

fn license_codes(licenses: &[&str]) -> Vec<String> {
    use veridex_core::check::Check;
    let d = dataset_licensed(licenses);
    let mut codes: Vec<String> = provenance::LicenseCompatibility
        .run(&d)
        .into_iter()
        .map(|f| f.code)
        .collect();
    codes.sort();
    codes
}

#[test]
fn a_permissive_license_is_silent() {
    // The common case must stay quiet, or the finding means nothing. One permissive license, one
    // dataset, nothing to say — and `provenance.completeness` has already counted it as covered.
    for l in [
        "apache-2.0",
        "MIT",
        "bsd-3-clause",
        "cc0-1.0",
        "cc-by-4.0",
        "odc-by-1.0",
    ] {
        assert!(
            license_codes(&[l]).is_empty(),
            "`{l}` is permissive and must produce no finding"
        );
    }
}

#[test]
fn a_noncommercial_license_is_reported_where_nothing_reported_it_before() {
    // The defect this check exists for: `provenance.completeness` asks only whether a license is
    // recorded, so this dataset and an `apache-2.0` one produced identical reports and identical
    // provenance coverage — while a policy trained on this one may not be used commercially.
    for l in ["cc-by-nc-4.0", "CC-BY-NC-SA-4.0", "noncommercial"] {
        assert_eq!(
            license_codes(&[l]),
            ["PROVENANCE.LICENSE_NONCOMMERCIAL"],
            "`{l}`"
        );
    }
}

#[test]
fn a_no_derivatives_license_is_reported() {
    // Training data is a derived work, so this one cannot enter a pooled corpus at all.
    assert_eq!(
        license_codes(&["cc-by-nd-4.0"]),
        ["PROVENANCE.LICENSE_NO_DERIVATIVES"]
    );
}

#[test]
fn a_share_alike_license_is_reported_as_an_inherited_obligation() {
    for l in ["cc-by-sa-4.0", "gpl-3.0", "odbl-1.0", "mpl-2.0"] {
        assert_eq!(
            license_codes(&[l]),
            ["PROVENANCE.LICENSE_SHARE_ALIKE"],
            "`{l}`"
        );
    }
}

#[test]
fn a_license_this_check_cannot_read_is_not_assumed_permissive() {
    // The one mistake this check must never make. A string outside the vocabulary is reported
    // unevaluated, because its silence would otherwise be indistinguishable from a pass.
    let codes = license_codes(&["proprietary-internal-v3"]);
    assert_eq!(codes, ["PROVENANCE.LICENSE_UNRECOGNIZED"]);
}

#[test]
fn no_license_at_all_is_left_to_the_completeness_check() {
    // Silent rather than abstaining: `PROVENANCE.MISSING_LICENSE` already reports the absence, at
    // warning severity, so the report cannot be read as "the licensing is fine".
    assert!(license_codes(&[]).is_empty());
    let d = dataset_licensed(&[]);
    assert!(provenance_findings_after_full_read(&d)
        .iter()
        .any(|f| f.code == "PROVENANCE.MISSING_LICENSE"));
}

#[test]
fn a_noncommercial_source_pooled_with_a_permissive_one_is_a_conflict() {
    // The requirement this closes: a pool is a derived work of every source in it, so one
    // non-commercial source governs all of it — and the users of the permissive source beside it
    // will not expect that.
    let codes = license_codes(&["apache-2.0", "cc-by-nc-4.0"]);
    assert_eq!(
        codes,
        [
            "PROVENANCE.LICENSE_CONFLICT",
            "PROVENANCE.LICENSE_NONCOMMERCIAL"
        ]
    );
}

#[test]
fn two_share_alike_families_cannot_both_be_satisfied() {
    // The derived work would have to carry two different licenses at once.
    let codes = license_codes(&["gpl-3.0", "cc-by-sa-4.0"]);
    assert!(
        codes.contains(&"PROVENANCE.LICENSE_CONFLICT".to_string()),
        "{codes:?}"
    );
}

#[test]
fn two_permissive_licenses_are_not_a_conflict() {
    // Both can be satisfied at once, so pooling them is not a finding. A check that flagged every
    // multi-licensed dataset would be noise on the ordinary case.
    assert!(license_codes(&["apache-2.0", "mit"]).is_empty());
}

#[test]
fn a_conflict_is_judged_across_every_provenance_scope() {
    // A dataset whose episodes came from different sources records one license per episode, and
    // nothing at dataset scope. The conflict is in the lineage, not in the dataset-level record.
    use veridex_core::check::Check;
    let mut d = dataset_licensed(&["apache-2.0", "cc-by-nc-4.0"]);
    d.provenance[0].scope = ProvenanceScope::Episode(0);
    let codes: Vec<String> = provenance::LicenseCompatibility
        .run(&d)
        .into_iter()
        .map(|f| f.code)
        .collect();
    assert!(
        codes.contains(&"PROVENANCE.LICENSE_CONFLICT".to_string()),
        "{codes:?}"
    );
}

// ---------------------------------------------------------------------------
// `provenance.personal-data` — what a dataset records about people.
// ---------------------------------------------------------------------------

/// The codes `provenance.personal-data` produces on a dataset whose `source_file` provenance
/// element holds `value`. A `source_file` because that is where this arrives in practice: a
/// recorder writes the path it read, and the path is under somebody's home directory.
fn personal_codes(value: &str) -> Vec<String> {
    use veridex_core::check::Check;
    let mut d = dataset(vec![episode(0, vec![stream("s", "c", None, &[0, 1])])]);
    d.provenance = vec![Provenance {
        scope: ProvenanceScope::Dataset,
        elements: vec![el("source_file", Some(value), ProvenanceClass::Known)],
    }];
    provenance::PersonalData
        .run(&d)
        .into_iter()
        .map(|f| f.code)
        .collect()
}

#[test]
fn a_recorder_path_under_a_home_directory_is_reported() {
    // The commonest personal datum in a robot dataset and the one nobody means to publish: the
    // path names the person who ran the recorder.
    for path in [
        "/home/aileen/ros2_ws/rosbag2_2026_01_04/",
        "/Users/aileen/data/drive_0001.bag",
        r"C:\Users\aileen\recordings\run4.mcap",
    ] {
        assert_eq!(
            personal_codes(path),
            ["PROVENANCE.PERSONAL_DATA"],
            "`{path}`"
        );
    }
}

#[test]
fn an_email_address_and_a_telephone_number_are_reported() {
    assert_eq!(
        personal_codes("recorded by a.okonkwo@lab.example.edu"),
        ["PROVENANCE.PERSONAL_DATA"]
    );
    assert_eq!(
        personal_codes("contact +44 7700 900123"),
        ["PROVENANCE.PERSONAL_DATA"]
    );
}

#[test]
fn the_finding_never_quotes_the_value_it_warns_about() {
    // The whole design: a finding travels wherever the report does, so one that printed the
    // address would publish exactly what it was warning about. The field and the kind, never the
    // value.
    use veridex_core::check::Check;
    let mut d = dataset(vec![episode(0, vec![stream("s", "c", None, &[0, 1])])]);
    d.provenance = vec![Provenance {
        scope: ProvenanceScope::Dataset,
        elements: vec![el(
            "source_file",
            Some("/home/aileen/bags/a.okonkwo@lab.example.edu"),
            ProvenanceClass::Known,
        )],
    }];
    for f in provenance::PersonalData.run(&d) {
        let text = format!("{} {} {}", f.message, f.risk, f.remedy);
        assert!(
            !text.contains("aileen") && !text.contains("a.okonkwo"),
            "the value leaked into the finding: {text}"
        );
        assert!(f.message.contains("source_file"), "{}", f.message);
    }
}

#[test]
fn the_shapes_this_check_matches_are_bounded_at_both_ends() {
    // The patterns are deliberately narrow, and "narrow" is a pair of boundaries each: a host
    // suffix of one character is not a top-level domain, one of twenty-four is (`.cancerresearch`
    // is the longest in the root zone, at fourteen; the ceiling is slack, not a guess), and a run of
    // digits is a telephone number only inside the length the numbering plan allows. Both ends of
    // both, because a check that fires on honest data teaches its reader to ignore it and one that
    // misses the real thing is worse than absent.
    assert!(
        personal_codes("mail a@b.co").contains(&"PROVENANCE.PERSONAL_DATA".to_string()),
        "two characters is a top-level domain"
    );
    assert!(
        personal_codes("mail a@b.c").is_empty(),
        "one is not — and `a@b.c` is the shape a sensor id takes"
    );
    let long = "x".repeat(24);
    assert!(personal_codes(&format!("mail a@b.{long}"))
        .contains(&"PROVENANCE.PERSONAL_DATA".to_string()));
    assert!(
        personal_codes(&format!("mail a@b.{}", "x".repeat(25))).is_empty(),
        "past the ceiling it is not a host name"
    );

    // E.164 allows up to fifteen digits and nothing short of nine is a dialable number.
    assert!(
        personal_codes("+1 234 56 78").is_empty(),
        "eight digits is not a telephone number"
    );
    assert!(
        personal_codes("+1 234 567 89").contains(&"PROVENANCE.PERSONAL_DATA".to_string()),
        "nine is"
    );
    assert!(
        personal_codes("+123 456 789 012 345").contains(&"PROVENANCE.PERSONAL_DATA".to_string()),
        "and so is fifteen"
    );
    assert!(
        personal_codes("+1234 456 789 012 345").is_empty(),
        "sixteen is not: at that length it is a serial number or an id"
    );
    // Grouping, not length alone: a run of digits with nothing but spaces around it is a count.
    assert!(
        personal_codes("odometer 827312071234 at shutdown").is_empty(),
        "twelve digits in a sentence is a reading, not a number"
    );
    assert!(
        personal_codes("call 0044 7700 900123 for the operator")
            .contains(&"PROVENANCE.PERSONAL_DATA".to_string()),
        "the same count of digits, grouped the way a person writes a number, is one"
    );
}

#[test]
fn the_ordinary_strings_a_dataset_is_full_of_are_silent() {
    // A check that fires on honest data teaches its reader to ignore it. Every one of these is a
    // shape a real dataset carries in the fields this check reads.
    for value in [
        "apache-2.0",
        "/data/shared/lerobot/pusht",
        "/home/shared/datasets/run1",
        "episode_000123.parquet",
        "1735689600123456789",
        "123456789",
        "realsense_d435i serial 827312071234",
        "pick up the red block and place it in the bowl",
        "git+https://github.com/example/recorder@3f9c1ab",
        "v1.2.3-rc4 build 20260104",
        "0.001 0.000 -0.002 1.000",
    ] {
        assert!(
            personal_codes(value).is_empty(),
            "`{value}` is not personal data"
        );
    }
}

#[test]
fn a_value_repeated_across_every_episode_is_one_finding() {
    // Otherwise a thousand-episode dataset gets a thousand copies of one fact, and the real
    // findings are buried under them.
    use veridex_core::check::Check;
    let mut d = dataset(
        (0..40)
            .map(|i| {
                let mut e = episode(i, vec![stream("s", "c", None, &[0, 1])]);
                e.task = Some("teleoperated by r.vasquez@example.org".to_string());
                e
            })
            .collect(),
    );
    d.provenance = vec![];
    let codes: Vec<String> = provenance::PersonalData
        .run(&d)
        .into_iter()
        .map(|f| f.code)
        .collect();
    assert_eq!(codes, ["PROVENANCE.PERSONAL_DATA"], "{codes:?}");
}

#[test]
fn imagery_with_no_consent_record_is_reported_without_claiming_a_person_is_in_it() {
    use veridex_core::check::Check;
    let mut cam = stream(
        "observation.images.wrist",
        "c",
        Some(30.0),
        &[0, 33_000_000],
    );
    cam.modality = Modality::Video;
    let d = dataset(vec![episode(0, vec![cam])]);
    let findings = provenance::PersonalData.run(&d);
    let f = findings
        .iter()
        .find(|f| f.code == "PROVENANCE.IMAGERY_WITHOUT_CONSENT")
        .expect("a camera stream and no consent status");
    assert_eq!(f.severity, Severity::Info);
    assert!(
        f.message.contains("observation.images.wrist"),
        "{}",
        f.message
    );
    // It must not read as a claim about pixels, because Veridex decodes none.
    let risk = f.risk.clone();
    assert!(
        risk.contains("never decodes a pixel"),
        "the finding must say what it cannot know: {risk}"
    );
}

#[test]
fn a_recorded_consent_status_answers_the_question() {
    use veridex_core::check::Check;
    let mut cam = stream(
        "observation.images.wrist",
        "c",
        Some(30.0),
        &[0, 33_000_000],
    );
    cam.modality = Modality::Video;
    let mut d = dataset(vec![episode(0, vec![cam])]);
    d.provenance = vec![Provenance {
        scope: ProvenanceScope::Dataset,
        elements: vec![el(
            "consent",
            Some("written consent on file, operators only"),
            ProvenanceClass::Known,
        )],
    }];
    assert!(
        provenance::PersonalData
            .run(&d)
            .iter()
            .all(|f| f.code != "PROVENANCE.IMAGERY_WITHOUT_CONSENT"),
        "a dataset that carries its own answer is not asked the question"
    );
}

#[test]
fn a_dataset_with_no_cameras_is_not_asked_about_imagery() {
    use veridex_core::check::Check;
    let d = dataset(vec![episode(0, vec![stream("s", "c", None, &[0, 1])])]);
    assert!(provenance::PersonalData.run(&d).is_empty());
}

// ---------------------------------------------------------------------------
// `autonomy.reported-health` — what the rig said about its own components.
// ---------------------------------------------------------------------------

/// A dataset with one diagnostics stream on which `components` reported themselves.
fn dataset_reporting(components: Vec<veridex_core::cdm::ComponentHealth>) -> Dataset {
    let mut s = stream("/diagnostics", "rig", Some(10.0), &[0, 100_000_000]);
    s.modality = Modality::Diagnostics;
    s.observed_diagnostics = Some(components);
    dataset(vec![episode(0, vec![s])])
}

fn health(
    name: &str,
    messages: u64,
    error: u64,
    warn: u64,
    stale: u64,
) -> veridex_core::cdm::ComponentHealth {
    veridex_core::cdm::ComponentHealth {
        name: name.into(),
        hardware_id: Some("HDL-64E".into()),
        messages,
        error,
        warn,
        stale,
        detail: Some("laser returns stopped".into()),
    }
}

fn health_findings(d: &Dataset) -> Vec<veridex_core::check::Finding> {
    use veridex_core::check::Check;
    autonomy::ReportedHealth {
        max_error_fraction: 0.1,
    }
    .run(d)
}

#[test]
fn a_component_that_reported_itself_broken_is_the_finding_nothing_else_makes() {
    // The defect: the recording holds the driver's own statement that the sensor was not working,
    // on a topic beside the data, and every other family passes because the component kept
    // publishing well-formed messages on cadence.
    let f = health_findings(&dataset_reporting(vec![health(
        "velodyne: Hardware",
        10,
        9,
        0,
        0,
    )]));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.HARDWARE_ERROR");
    // The component, the device, the count and the rig's own words.
    assert!(
        f[0].message.contains("velodyne: Hardware"),
        "{}",
        f[0].message
    );
    assert!(f[0].message.contains("HDL-64E"), "{}", f[0].message);
    assert!(f[0].message.contains("9 of its 10"), "{}", f[0].message);
    assert!(
        f[0].message.contains("laser returns stopped"),
        "the finding quotes the driver rather than paraphrasing it: {}",
        f[0].message
    );
}

#[test]
fn one_error_while_a_driver_starts_up_is_not_a_fault() {
    // The false positive that would get this check switched off: a driver that reports `ERROR` on
    // its first tick and `OK` for the rest of the drive describes a boot, not a broken sensor.
    let f = health_findings(&dataset_reporting(vec![health(
        "velodyne: Hardware",
        100,
        1,
        0,
        0,
    )]));
    assert!(f.is_empty(), "{f:?}");
}

#[test]
fn a_component_the_rig_stopped_hearing_from_is_reported_separately() {
    // `STALE` is the aggregator saying the component stopped reporting, which says nothing about
    // the data it produced — a different fact from a component reporting a fault, and a warning
    // rather than an error for exactly that reason.
    let f = health_findings(&dataset_reporting(vec![health(
        "velodyne: Hardware",
        10,
        0,
        0,
        6,
    )]));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.HARDWARE_STALE");
    assert_eq!(f[0].severity, Severity::Warning);
}

#[test]
fn a_sustained_warning_is_context_rather_than_a_verdict() {
    let f = health_findings(&dataset_reporting(vec![health(
        "velodyne: Packets",
        10,
        0,
        9,
        0,
    )]));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.HARDWARE_WARNING");
    assert_eq!(f[0].severity, Severity::Info);
}

#[test]
fn a_rig_whose_components_all_reported_themselves_well_produces_nothing() {
    let f = health_findings(&dataset_reporting(vec![
        health("camera_front: Capture", 100, 0, 0, 0),
        health("velodyne: Hardware", 100, 0, 0, 0),
    ]));
    assert!(f.is_empty(), "{f:?}");
}

#[test]
fn a_diagnostics_stream_nobody_could_read_is_disclosed_and_a_dataset_without_one_is_not() {
    use veridex_core::check::{Check, CheckContext};
    // A diagnostics topic whose bodies did not decode: the rig's account of itself went unread,
    // which is not the same as a rig that reported itself sound.
    let mut s = stream("/diagnostics", "rig", Some(10.0), &[0, 100_000_000]);
    s.modality = Modality::Diagnostics;
    let unread = dataset(vec![episode(0, vec![s])]);
    let f = health_findings(&unread);
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].code, "AUTONOMY.HARDWARE_UNREPORTED");

    // A dataset that publishes no diagnostics at all is missing nothing: that silence is the
    // absence of a question, not an unanswered one — and most datasets are in it.
    let none = dataset(vec![episode(
        0,
        vec![stream(
            "/lidar/points",
            "rig",
            Some(10.0),
            &[0, 100_000_000],
        )],
    )]);
    assert!(health_findings(&none).is_empty());

    // And the abstention stands down under a metadata-only run, which read no body of any format.
    let withheld = autonomy::ReportedHealth {
        max_error_fraction: 0.1,
    }
    .run_in(
        &unread,
        &CheckContext {
            frames_read: false,
            attested_keys: Vec::new(),
            sampled: false,
        },
    );
    assert!(withheld.is_empty(), "{withheld:?}");
}

#[test]
fn every_finding_code_is_named_by_some_test() {
    // The guard one level finer than the catalog's doc guard, and the one this suite's own argument
    // demands. `docs/checks.md` must name every code, so a code cannot ship undocumented; nothing
    // said a code had to be *exercised*. A check is reached as soon as any one of its codes fires,
    // so a new code could ship inside a well-tested check with no test naming it anywhere — which
    // is the state in which "the suite is green" says nothing at all about it.
    //
    // Deliberately a search of the test sources rather than a runtime census: several codes are
    // reachable only from a hand-built CDM, several only through one adapter's fixture, and a few
    // only from a narrowed run — so where a code is proven varies, and requiring it to be proven in
    // one particular place would push tests into the wrong file. What this fails on is a code no
    // test mentions at all.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut sources = String::new();
    let mut files = 0usize;
    let mut stack = vec![root.join("crates")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_dir() {
                // `target/` holds build output, including copies of these very sources.
                if name != "target" {
                    stack.push(path);
                }
            } else if (name.ends_with(".rs") || name.ends_with(".py"))
                && path.components().any(|c| c.as_os_str() == "tests")
            {
                if let Ok(text) = std::fs::read_to_string(&path) {
                    sources.push_str(&text);
                    files += 1;
                }
            }
        }
    }
    assert!(
        files > 20,
        "the test sources were not found ({files} file(s) read), so this guard would pass \
         vacuously"
    );

    let engine = veridex_core::checks::default_engine().expect("standard checks have unique ids");
    let unexercised: Vec<&str> = engine
        .catalog()
        .iter()
        .flat_map(|c| c.finding_codes.iter().copied())
        .filter(|code| !sources.contains(*code))
        .collect();
    assert!(
        unexercised.is_empty(),
        "no test names {unexercised:?}. A code with no test is a code the suite says nothing \
         about: write the case that produces it — a unit test on a hand-built CDM where that is \
         all it can arise from, an adapter fixture where it is reachable end to end."
    );
}

// Boundary pins for `autonomy.reported-health`, written after a mutation sweep: flipping its two
// comparisons from `>` to `>=` changed nothing any test could see, which means the thresholds the
// check promises were not the thresholds under test.

#[test]
fn a_component_exactly_at_the_error_threshold_is_not_reported() {
    // The check promises "more than `hardware_error_fraction`", and a driver that reports one error
    // in ten with the default of 0.1 is exactly at it, not past it. One step further fires.
    let at = health_findings(&dataset_reporting(vec![health(
        "velodyne: Hardware",
        10,
        1,
        0,
        0,
    )]));
    assert!(
        at.is_empty(),
        "exactly at the threshold is not past it: {at:?}"
    );
    let past = health_findings(&dataset_reporting(vec![health(
        "velodyne: Hardware",
        10,
        2,
        0,
        0,
    )]));
    assert_eq!(past.len(), 1, "{past:?}");
    assert_eq!(past[0].code, "AUTONOMY.HARDWARE_ERROR");
}

#[test]
fn a_component_warning_on_exactly_half_its_statuses_is_not_reported() {
    // `AUTONOMY.HARDWARE_WARNING` is for a component warning on *most* of its statuses. Half is not
    // most, and one more than half is.
    let half = health_findings(&dataset_reporting(vec![health(
        "velodyne: Packets",
        10,
        0,
        5,
        0,
    )]));
    assert!(half.is_empty(), "{half:?}");
    let most = health_findings(&dataset_reporting(vec![health(
        "velodyne: Packets",
        10,
        0,
        6,
        0,
    )]));
    assert_eq!(most.len(), 1, "{most:?}");
    assert_eq!(most[0].code, "AUTONOMY.HARDWARE_WARNING");
}

#[test]
fn one_share_alike_license_beside_permissive_ones_names_its_own_reason() {
    // Two share-alike families cannot both be satisfied; *one* beside permissive licenses is a
    // different sentence — the derived work has to carry that license, which the permissive sources
    // do not state. The codes are the same, so only the reason distinguishes them, and a mutation
    // sweep found nothing pinning it.
    let one = license_codes(&["apache-2.0", "gpl-3.0"]);
    assert!(
        one.contains(&"PROVENANCE.LICENSE_CONFLICT".to_string()),
        "{one:?}"
    );
    use veridex_core::check::Check;
    let message = |licenses: &[&str]| -> String {
        provenance::LicenseCompatibility
            .run(&dataset_licensed(licenses))
            .into_iter()
            .find(|f| f.code == "PROVENANCE.LICENSE_CONFLICT")
            .map(|f| f.message)
            .unwrap_or_default()
    };
    let single = message(&["apache-2.0", "gpl-3.0"]);
    assert!(
        single.contains("requires the derived work to carry its own license"),
        "{single}"
    );
    let two = message(&["gpl-3.0", "cc-by-sa-4.0"]);
    assert!(two.contains("and it cannot carry both"), "{two}");
}

/// A receiver whose windows say the vehicle covered `gnss_m` metres in each 10 s, beside an ego
/// trajectory driving `odom_mps` down +x for 30 s, sampled every 100 ms.
fn gnss_beside_odometry(gnss_m: &[f64], odom_mps: Option<f64>) -> Dataset {
    use veridex_core::cdm::{EgoPose, Pose, TravelWindow};
    let mut receiver = stream("/gps/fix", "wall", None, &[0, 30_000_000_000]);
    receiver.modality = Modality::Gnss;
    receiver.observed_gnss_travel = Some(
        gnss_m
            .iter()
            .enumerate()
            .map(|(i, m)| TravelWindow {
                start_ts: i as i64 * 10_000_000_000,
                end_ts: i as i64 * 10_000_000_000 + 9_900_000_000,
                displacement_m: *m,
                fixes: 100,
            })
            .collect(),
    );
    let mut ep = episode(0, vec![receiver]);
    ep.ego_poses = odom_mps.map(|v| {
        (0..=300)
            .map(|k| {
                let ts = k * 100_000_000;
                EgoPose {
                    ts,
                    pose: Pose {
                        translation: [v * ts as f64 / 1e9, 0.0, 0.0],
                        rotation: [0.0, 0.0, 0.0, 1.0],
                    },
                }
            })
            .collect()
    });
    dataset(vec![ep])
}

#[test]
fn a_mis_scaled_odometry_disagrees_with_the_receiver_and_a_matching_one_does_not() {
    // The receiver says 10 m/s: 99 m in each 9.9 s window.
    let receiver = [99.0, 99.0, 99.0];
    let agree = autonomy::GnssOdometryAgreement.run(&gnss_beside_odometry(&receiver, Some(10.0)));
    assert!(agree.is_empty(), "{agree:#?}");

    // A wheel radius configured at double its size: the odometry says 20 m/s, smoothly, at every
    // step — which every single-source check passes.
    let f = autonomy::GnssOdometryAgreement.run(&gnss_beside_odometry(&receiver, Some(20.0)));
    assert_eq!(f.len(), 1, "{f:#?}");
    assert_eq!(f[0].code, "AUTONOMY.GNSS_ODOMETRY_DISAGREE");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(
        f[0].message.contains("in 3 of 3 compared window(s)")
            && f[0]
                .message
                .contains("GNSS 99.0 m (10.0 m/s), odometry 198.0 m (20.0 m/s)"),
        "{}",
        f[0].message
    );
}

#[test]
fn gnss_odometry_disagreement_is_judged_against_the_larger_of_its_two_tolerances() {
    // Odometry at 10 m/s covers 99 m per window. A quarter of the larger distance is the bound once
    // it exceeds 5 m: 99 against 132 differs by 33 = a quarter of 132, exactly allowed; 133 is not.
    let run = |gnss: f64| {
        autonomy::GnssOdometryAgreement
            .run(&gnss_beside_odometry(&[gnss], Some(10.0)))
            .len()
    };
    assert_eq!(run(132.0), 0, "exactly a quarter of the larger is allowed");
    assert_eq!(run(133.0), 1, "past it is not");
    // At walking pace the 5 m floor is the bound: odometry 0.5 m/s covers 4.95 m, and a receiver
    // reporting 9.95 m differs by exactly 5 m.
    let slow = |gnss: f64| {
        autonomy::GnssOdometryAgreement
            .run(&gnss_beside_odometry(&[gnss], Some(0.5)))
            .len()
    };
    assert_eq!(slow(9.95), 0, "exactly 5 m is noise");
    assert_eq!(slow(10.5), 1, "past 5 m and past a quarter is not");
}

#[test]
fn a_receiver_with_nothing_to_compare_against_is_an_abstention_not_agreement() {
    // No ego trajectory at all.
    let f = autonomy::GnssOdometryAgreement.run(&gnss_beside_odometry(&[99.0], None));
    assert_eq!(f.len(), 1, "{f:#?}");
    assert_eq!(f[0].code, "AUTONOMY.GNSS_ODOMETRY_UNCOMPARED");
    assert_eq!(f[0].severity, Severity::Info);
    assert!(f[0].message.contains("the episode has no ego trajectory"));

    // A receiver nothing decoded: no travel summary at all.
    let mut d = gnss_beside_odometry(&[], Some(10.0));
    d.episodes[0].streams[0].observed_gnss_travel = None;
    let f = autonomy::GnssOdometryAgreement.run(&d);
    assert_eq!(f.len(), 1, "{f:#?}");
    assert!(f[0].message.contains("no usable fix was decoded from it"));

    // Fixes that span under a second say too little about motion to compare.
    let mut d = gnss_beside_odometry(&[5.0], Some(10.0));
    d.episodes[0].streams[0]
        .observed_gnss_travel
        .as_mut()
        .unwrap()[0]
        .end_ts = 999_999_999;
    let f = autonomy::GnssOdometryAgreement.run(&d);
    assert_eq!(f.len(), 1, "{f:#?}");
    assert!(f[0].message.contains("no stretch of fixes spans a second"));

    // A window the trajectory does not reach: the odometry stops at 30 s, the window starts at 40.
    let mut d = gnss_beside_odometry(&[99.0], Some(10.0));
    let w = &mut d.episodes[0].streams[0]
        .observed_gnss_travel
        .as_mut()
        .unwrap()[0];
    w.start_ts = 40_000_000_000;
    w.end_ts = 49_900_000_000;
    let f = autonomy::GnssOdometryAgreement.run(&d);
    assert_eq!(f.len(), 1, "{f:#?}");
    assert!(f[0]
        .message
        .contains("the ego trajectory does not cover both ends of any window"));
}

/// An IMU whose windows say the vehicle turned `imu_rad` in each 10 s, beside an ego trajectory
/// yawing at `odom_radps` for 30 s, sampled every 100 ms.
fn imu_beside_odometry(imu_rad: &[f64], odom_radps: Option<f64>) -> Dataset {
    use veridex_core::cdm::{EgoPose, Pose, RotationWindow};
    let mut imu = stream("/imu/data", "wall", None, &[0, 30_000_000_000]);
    imu.modality = Modality::Imu;
    imu.observed_imu_rotation = Some(
        imu_rad
            .iter()
            .enumerate()
            .map(|(i, r)| RotationWindow {
                start_ts: i as i64 * 10_000_000_000,
                end_ts: i as i64 * 10_000_000_000 + 9_900_000_000,
                rotation_rad: *r,
                samples: 100,
            })
            .collect(),
    );
    let mut ep = episode(0, vec![imu]);
    ep.ego_poses = odom_radps.map(|w| {
        (0..=300)
            .map(|k| {
                let ts = k * 100_000_000;
                let half = w * ts as f64 / 1e9 / 2.0;
                EgoPose {
                    ts,
                    pose: Pose {
                        translation: [0.0, 0.0, 0.0],
                        rotation: [0.0, 0.0, half.sin(), half.cos()],
                    },
                }
            })
            .collect()
    });
    dataset(vec![ep])
}

#[test]
fn a_stuck_gyro_disagrees_with_a_turning_odometry_and_a_matching_one_does_not() {
    // The odometry yaws at 0.2 rad/s: 1.98 rad in each 9.9 s window.
    let agree = autonomy::ImuOdometryAgreement.run(&imu_beside_odometry(&[1.98, 1.98], Some(0.2)));
    assert!(agree.is_empty(), "{agree:#?}");

    // A gyro stuck at zero says the vehicle never turned — smooth, finite, in range.
    let f = autonomy::ImuOdometryAgreement.run(&imu_beside_odometry(&[0.0, 0.0], Some(0.2)));
    assert_eq!(f.len(), 1, "{f:#?}");
    assert_eq!(f[0].code, "AUTONOMY.IMU_ODOMETRY_DISAGREE");
    assert_eq!(f[0].severity, Severity::Warning);
    assert!(
        f[0].message.contains("in 2 of 2 compared window(s)")
            && f[0].message.contains("IMU 0.0°, odometry 113.4°"),
        "{}",
        f[0].message
    );
}

#[test]
fn imu_odometry_disagreement_is_judged_against_the_larger_of_its_two_tolerances() {
    // A straight drive: the 0.3 rad floor is the bound.
    let straight = |imu: f64| {
        autonomy::ImuOdometryAgreement
            .run(&imu_beside_odometry(&[imu], Some(0.0)))
            .len()
    };
    assert_eq!(straight(0.3), 0, "exactly 0.3 rad is gyro bias");
    assert_eq!(straight(0.31), 1, "past it is not");
    // A sustained turn: a quarter of the larger rotation is the bound. Odometry 2.0 rad/s turns
    // 19.8 rad; an IMU at 26.4 differs by 6.6, exactly a quarter of 26.4.
    let turning = |imu: f64| {
        autonomy::ImuOdometryAgreement
            .run(&imu_beside_odometry(&[imu], Some(2.0)))
            .len()
    };
    assert_eq!(turning(26.39), 0, "inside a quarter of the larger");
    assert_eq!(turning(26.5), 1, "past it is not");
}

#[test]
fn an_imu_with_nothing_to_compare_against_is_an_abstention_not_agreement() {
    let f = autonomy::ImuOdometryAgreement.run(&imu_beside_odometry(&[0.5], None));
    assert_eq!(f.len(), 1, "{f:#?}");
    assert_eq!(f[0].code, "AUTONOMY.IMU_ODOMETRY_UNCOMPARED");
    assert_eq!(f[0].severity, Severity::Info);
    assert!(f[0].message.contains("the episode has no ego trajectory"));

    let mut d = imu_beside_odometry(&[], Some(0.0));
    d.episodes[0].streams[0].observed_imu_rotation = None;
    let f = autonomy::ImuOdometryAgreement.run(&d);
    assert!(
        f[0].message
            .contains("no angular velocity was decoded from it"),
        "{f:#?}"
    );

    let mut d = imu_beside_odometry(&[0.1], Some(0.0));
    d.episodes[0].streams[0]
        .observed_imu_rotation
        .as_mut()
        .unwrap()[0]
        .end_ts = 499_999_999;
    let f = autonomy::ImuOdometryAgreement.run(&d);
    assert!(
        f[0].message
            .contains("no stretch of samples spans half a second"),
        "{f:#?}"
    );

    let mut d = imu_beside_odometry(&[0.1], Some(0.0));
    let w = &mut d.episodes[0].streams[0]
        .observed_imu_rotation
        .as_mut()
        .unwrap()[0];
    w.start_ts = 40_000_000_000;
    w.end_ts = 49_900_000_000;
    let f = autonomy::ImuOdometryAgreement.run(&d);
    assert!(
        f[0].message
            .contains("the ego trajectory does not cover any window"),
        "{f:#?}"
    );
}

#[test]
fn poses_logged_at_one_instant_are_not_summed_as_a_turn_the_recorder_never_ordered() {
    // The trajectory turns 1.98 rad per window, as the IMU says — but logged as a converter writes
    // a batch: every five poses share the log time of the last, and inside a batch they sit in an
    // order the recorder never chose (here, reversed). Summed pose to pose in that order the
    // heading walks back and forth, which nearly tripled the turn and reported two sources that
    // agree as disagreeing. Their order is not recorded, so the window is not comparable.
    let mut d = imu_beside_odometry(&[1.98, 1.98], Some(0.2));
    let poses = d.episodes[0].ego_poses.as_mut().unwrap();
    for batch in poses.chunks_mut(5) {
        let logged = batch.last().unwrap().ts;
        batch.reverse();
        for p in batch.iter_mut() {
            p.ts = logged;
        }
    }
    let f = autonomy::ImuOdometryAgreement.run(&d);
    assert_eq!(f.len(), 1, "{f:#?}");
    assert_eq!(f[0].code, "AUTONOMY.IMU_ODOMETRY_UNCOMPARED");
    assert!(
        f[0].message
            .contains("in 2 window(s) the ego trajectory logs different poses at the same instant"),
        "{}",
        f[0].message
    );

    // A pose written twice at one instant is the same heading, not two in an unknown order: the
    // comparison still runs, and still agrees.
    let mut d = imu_beside_odometry(&[1.98, 1.98], Some(0.2));
    let poses = d.episodes[0].ego_poses.as_mut().unwrap();
    let again = poses[10];
    poses.insert(10, again);
    let f = autonomy::ImuOdometryAgreement.run(&d);
    assert!(f.is_empty(), "{f:#?}");
}

#[test]
fn a_recorder_pause_does_not_make_every_stream_jitter() {
    const MS: i64 = 1_000_000;
    let steady = |period: i64, offset: i64| -> Vec<i64> {
        (0..12_000 / period)
            .map(|k| k * period * MS + offset * MS)
            .filter(|t| !(*t > 3_000 * MS && *t < 8_000 * MS))
            .collect()
    };
    let jitters = |streams: Vec<veridex_core::cdm::Stream>| -> Vec<String> {
        temporal::Jitter::default()
            .run(&dataset(vec![episode(0, streams)]))
            .into_iter()
            .filter(|f| f.code == "TEMPORAL.JITTER")
            .map(|f| f.message)
            .collect()
    };
    // Two steady streams that both stop from 3 s to 8 s: the recorder paused, and neither stream's
    // own timing is irregular. Counting the pause gave each a cv above 5.
    let a = steady(20, 0);
    let b = steady(50, 5);
    let f = jitters(vec![stream("a", "c", None, &a), stream("b", "c", None, &b)]);
    assert!(f.is_empty(), "{f:#?}");

    // The same hole in one stream alone is that stream's, and still counts.
    let whole: Vec<i64> = (0..240).map(|k| k * 50 * MS + 5 * MS).collect();
    let f = jitters(vec![
        stream("a", "c", None, &a),
        stream("b", "c", None, &whole),
    ]);
    assert_eq!(f.len(), 1, "{f:#?}");
    assert!(f[0].contains("stream `a`"), "{f:#?}");

    // A stream that is irregular between the pauses is still reported.
    let ragged: Vec<i64> = a
        .iter()
        .enumerate()
        .map(|(k, t)| t + if k % 2 == 0 { 0 } else { 15 * MS })
        .collect();
    let f = jitters(vec![
        stream("a", "c", None, &ragged),
        stream("b", "c", None, &b),
    ]);
    assert_eq!(f.len(), 1, "{f:#?}");

    // An interval up to three times the stream's median is the stream's own timing, even where
    // nothing else logged through it: `a` steps 20, 20, 60 ms, and `b` is silent through each 60.
    let mut turns = vec![0i64];
    for k in 0..300 {
        let step = if k % 3 == 2 { 60 } else { 20 };
        turns.push(turns.last().unwrap() + step * MS);
    }
    let long: Vec<(i64, i64)> = turns
        .windows(2)
        .filter(|w| w[1] - w[0] == 60 * MS)
        .map(|w| (w[0], w[1]))
        .collect();
    let other: Vec<i64> = (0..2_000)
        .map(|k| k * 5 * MS + 2 * MS)
        .filter(|t| !long.iter().any(|(a, b)| t > a && t < b))
        .collect();
    let f = jitters(vec![
        stream("a", "c", None, &turns),
        stream("b", "c", None, &other),
    ]);
    assert!(f.iter().any(|m| m.contains("stream `a`")), "{f:#?}");

    // A timeline whose first or last frame is the edge of the silence was recording on that side
    // of it, so it witnesses the pause: `b` starts at the last frame before the hole and ends at the
    // first frame after another one.
    let edge = |b: Vec<i64>| {
        let f = temporal::Gaps::default().run(&dataset(vec![episode(
            0,
            vec![stream("a", "c", None, &a), stream("b", "c", None, &b)],
        )]));
        f.iter().any(|x| x.code == "TEMPORAL.RECORDING_PAUSED")
    };
    let last_before = *a.iter().filter(|t| **t <= 3_000 * MS).max().unwrap();
    let first_after = *a.iter().filter(|t| **t >= 8_000 * MS).min().unwrap();
    let starts_at_edge: Vec<i64> = std::iter::once(last_before)
        .chain((0..100).map(|k| first_after + 5 * MS + k * 50 * MS))
        .collect();
    assert!(
        edge(starts_at_edge),
        "a timeline starting at the silence's start witnesses it"
    );
    let ends_at_edge: Vec<i64> = (0..60)
        .map(|k| k * 50 * MS + 5 * MS)
        .filter(|t| *t < 3_000 * MS)
        .chain(std::iter::once(first_after))
        .collect();
    assert!(
        edge(ends_at_edge),
        "a timeline ending at the silence's end witnesses it"
    );

    // Fewer than `MIN_INTERVALS` intervals left once the pause is out is too few to judge: seven
    // ragged intervals on either side of a pause report nothing, and eight do.
    for (n, judged) in [(7usize, false), (8, true)] {
        let mut short = vec![0i64];
        for k in 0..n {
            let step = if k % 2 == 0 { 10 } else { 40 };
            short.push(short.last().unwrap() + step * MS);
        }
        let resume = short.last().unwrap() + 5_000 * MS;
        short.push(resume);
        let other: Vec<i64> = (0..2_000)
            .map(|k| k * 5 * MS + 2 * MS)
            .filter(|t| *t <= short[n] + 5 * MS || *t >= resume - 5 * MS)
            .filter(|t| *t <= resume + 100 * MS)
            .collect();
        let f = jitters(vec![
            stream("a", "c", None, &short),
            stream("b", "c", None, &other),
        ]);
        assert_eq!(
            f.iter().any(|m| m.contains("stream `a`")),
            judged,
            "{n}: {f:#?}"
        );
    }
}
