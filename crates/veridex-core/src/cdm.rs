//! The Canonical Dataset Model (CDM).
//!
//! The CDM is Veridex's single internal representation: every format adapter populates it and
//! every check reads only from it (design D2). It canonicalizes to a stable byte form so that the
//! same dataset bytes and the same Veridex version always produce the same content hash
//! (design D5).
//!
//! MVP subset, per `bootstrap-veridex-mvp/design.md`:
//!
//! - [`Dataset`] `{ id, metadata, provenance, episodes[] }`
//! - [`Episode`]  `{ index, start_ts, end_ts, streams[], task, labels[] }`
//! - [`Stream`]   `{ name, modality, declared_rate, clock_id, frames[] }`
//! - [`Frame`]    `{ ts, value_ref }`
//! - [`Provenance`] `{ scope, elements[] known|asserted|unknown }`

use serde::{Deserialize, Serialize};

/// Nanoseconds since an unspecified but per-clock-consistent epoch.
///
/// Timestamps are integers (not floats) so that canonicalization and content hashing are exact and
/// portable across platforms.
pub type TimestampNs = i64;

/// Metadata key under which an adapter records the source-declared episode count (e.g. LeRobot's
/// `meta/info.json` `total_episodes`), so a check can compare it against the episodes actually
/// ingested. Kept as metadata rather than a typed field to stay adapter-agnostic.
pub const META_DECLARED_EPISODES: &str = "declared_total_episodes";

/// Metadata key under which an adapter records the source-declared frame count (e.g. LeRobot's
/// `meta/info.json` `total_frames`), so a check can compare it against the frames actually ingested.
pub const META_DECLARED_FRAMES: &str = "declared_total_frames";

/// Metadata key under which an adapter records that the recording's timeline is **simulated time**
/// rather than a clock on a rig — set to `simulated` when a ROS recording carries a
/// `rosgraph_msgs/Clock` channel, which is what a node running with `use_sim_time` publishes and
/// what every other node in that graph then times itself by.
///
/// Read from the recording's own topic inventory rather than inferred from the data, and only in the
/// positive direction: a recording *with* a clock channel was made on simulated time, while one
/// without it says nothing about where its time came from, so it records nothing here.
pub const META_ROS_TIME_SOURCE: &str = "ros_time_source";

/// The value [`META_ROS_TIME_SOURCE`] takes for a recording made on simulated time.
pub const ROS_TIME_SOURCE_SIMULATED: &str = "simulated";

/// A dataset: the top of the CDM tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Dataset {
    /// Stable identifier for the logical dataset (e.g. a Hub repo id or a local path stem).
    pub id: String,
    /// Free-form key/value metadata carried from the source. Order-insensitive: canonicalized by
    /// sorting keys.
    pub metadata: Vec<(String, String)>,
    /// Dataset-level provenance. Episode/stream-scoped provenance may also appear via [`Provenance::scope`].
    pub provenance: Vec<Provenance>,
    /// The episodes. Canonicalized in ascending [`Episode::index`] order.
    pub episodes: Vec<Episode>,
    /// Sensor-rig calibration — the coordinate-frame transform (TF) tree and per-camera intrinsics,
    /// each time-scoped — when the source records one (an autonomy rig log). `None` for a manipulation
    /// dataset, which has no rig calibration; the autonomy spatial checks resolve the transform valid
    /// at each timestamp from this (design A2). Extension for `autonomy-sensor-data` A0.
    #[serde(default)]
    pub calibration: Option<Calibration>,
}

/// One episode (a contiguous recorded trajectory).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Episode {
    /// The episode's index within the dataset. Unique; used as the canonical sort key.
    pub index: u64,
    /// Episode start timestamp, if known.
    pub start_ts: Option<TimestampNs>,
    /// Episode end timestamp, if known.
    pub end_ts: Option<TimestampNs>,
    /// The streams recorded during this episode. Canonicalized by [`Stream::name`].
    pub streams: Vec<Stream>,
    /// The task/instruction associated with the episode, if any.
    pub task: Option<String>,
    /// Labels/annotations attached to the episode.
    pub labels: Vec<Label>,
    /// The ego-vehicle trajectory over this episode — a sequence of timestamped 6-DoF poses on the
    /// episode's clock — when the source records one (an autonomy rig log). `None` for a manipulation
    /// dataset. The `AUTONOMY.EGO_POSE_CONTINUITY` check (A2) reads this. Extension for
    /// `autonomy-sensor-data` A0.
    #[serde(default)]
    pub ego_poses: Option<Vec<EgoPose>>,
    /// The coordinate frame the ego trajectory tracks — a `nav_msgs/msg/Odometry`'s
    /// `child_frame_id`, the vehicle body (`base_link`, `base_footprint`). `None` when the source
    /// records no ego trajectory or does not name the frame it tracks.
    ///
    /// Distinct from the ego-pose stream's own [`Stream::frame_id`], which is the *reference* frame
    /// the poses are expressed in (`odom`, `map`) and is joined to the body dynamically rather than
    /// by the static transform tree. This one is the static question: the body frame is what every
    /// sensor's extrinsics hang off, so a trajectory tracking a frame the tree does not contain
    /// places the vehicle somewhere no sensor observation can be related to.
    ///
    /// One per episode, because [`Episode::ego_poses`] is one sequence per episode: a log with two
    /// odometry sources is merged into a single trajectory, and the first frame decoded names it.
    #[serde(default)]
    pub ego_frame: Option<FrameId>,
    /// Frame count the **source manifest** declares for this episode (e.g. LeRobot
    /// `meta/episodes.jsonl` `length`), if any. This is an assertion *about* the content, not the
    /// content itself: a structural check compares it against the frames actually ingested to catch
    /// the corrupted-cumulative-length class from lerobot#4143. Bound into the CDM content hash
    /// (`canonical.rs`) since CANONICAL_VERSION v4 — `structural.episode-boundary` fails an episode
    /// whose frames disagree with it, and a field a check can fail on has to be in the hash, or a
    /// passing and a failing dataset share one and the clean one's certificate verifies the corrupt
    /// one. Do not "restore" the earlier exclusion.
    #[serde(default)]
    pub declared_frame_count: Option<u64>,
}

impl Dataset {
    /// Reorder the dataset into canonical order in place: episodes ascending by [`Episode::index`],
    /// and each episode's streams ascending by [`Stream::name`] — the same order the content hash
    /// canonicalizes to. This makes the *verdict and reports* order-independent to match the
    /// order-independent [`content_hash`](crate::canonical::content_hash): two datasets that hash
    /// identically but were built with their episodes/streams in a different `Vec` order then also
    /// produce byte-identical findings and `result_content_hash`. Only the top-level `Vec`s are
    /// reordered (cheap struct moves); frames are never touched. Idempotent.
    pub fn canonicalize_order(&mut self) {
        // Every collection the encoder canonicalizes must be sorted here with the *same* key.
        // Anything the hash treats as a set but a check reads as a sequence — or reads by "first
        // match" — otherwise lets two datasets share a content hash and produce different verdicts,
        // which would let a certificate attest a hash that also matches a dataset that fails.
        self.metadata
            .sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for record in &mut self.provenance {
            record.elements.sort_by(|a, b| {
                crate::canonical::element_sort_key(a).cmp(&crate::canonical::element_sort_key(b))
            });
        }
        self.provenance.sort_by(|a, b| {
            crate::canonical::prov_sort_key(a).cmp(&crate::canonical::prov_sort_key(b))
        });
        // Episodes and streams tie-break on full content, because neither `index` nor `name` is
        // guaranteed unique — duplicates of both are faults Veridex reports, so the ordering cannot
        // assume they are absent.
        self.episodes.sort_by(|a, b| {
            a.index.cmp(&b.index).then_with(|| {
                crate::canonical::episode_digest(a).cmp(&crate::canonical::episode_digest(b))
            })
        });
        for ep in &mut self.episodes {
            ep.streams.sort_by(|a, b| {
                a.name.cmp(&b.name).then_with(|| {
                    crate::canonical::stream_digest(a).cmp(&crate::canonical::stream_digest(b))
                })
            });
            ep.labels.sort_by(|a, b| {
                crate::canonical::label_sort_key(a).cmp(&crate::canonical::label_sort_key(b))
            });
            if let Some(poses) = &mut ep.ego_poses {
                poses.sort_by(|a, b| {
                    a.ts.cmp(&b.ts).then_with(|| {
                        crate::canonical::ego_pose_bits(a).cmp(&crate::canonical::ego_pose_bits(b))
                    })
                });
            }
        }
        // Calibration is a set to the encoder, so it must be a sorted sequence here too: a reader
        // that resolves "the transform valid at time t" by first match would otherwise depend on the
        // order the rig happened to record them in.
        if let Some(cal) = &mut self.calibration {
            cal.transforms.sort_by(|a, b| {
                crate::canonical::transform_sort_key(a)
                    .cmp(&crate::canonical::transform_sort_key(b))
            });
            cal.intrinsics.sort_by(|a, b| {
                crate::canonical::intrinsics_sort_key(a)
                    .cmp(&crate::canonical::intrinsics_sort_key(b))
            });
        }
    }
}

impl Episode {
    /// The episode's overall wall-clock duration in nanoseconds, if measurable. Prefers the declared
    /// `[start_ts, end_ts]`; otherwise falls back to the longest single-stream frame span — a
    /// clock-safe proxy, since one stream's frames share a clock so the subtraction never mixes
    /// clocks. `None` when neither is available or positive.
    ///
    /// An episode whose streams are all on a step-index clock has **no** measurable duration, and
    /// that includes its declared bounds: those are step indices too. Subtracting them yields a step
    /// count, which the report would print as nanoseconds and the outlier check would compare as a
    /// duration — a 500-step episode among 20-step ones was reported as "lasts 0.0 ms, 26.3x longer
    /// than the dataset median of 0.0 ms".
    pub fn duration_ns(&self) -> Option<TimestampNs> {
        if !self.streams.is_empty() && !self.streams.iter().any(|s| s.has_measured_time()) {
            return None;
        }
        if let (Some(start), Some(end)) = (self.start_ts, self.end_ts) {
            if end > start {
                // Saturating: corrupt boundaries spanning the full i64 range must not overflow
                // (which would panic in debug builds) — Veridex's job is to survive bad data.
                return Some(end.saturating_sub(start));
            }
        }
        self.streams
            .iter()
            // Only a stream whose timestamps are measured time can stand in for a duration. A step
            // index yields a span in "steps" that would be printed as nanoseconds — an episode of
            // 500 steps reported as lasting 0.0 ms, and compared as a duration against its peers.
            .filter(|s| s.has_measured_time())
            .filter_map(|s| {
                let mut it = s.frames.iter().map(|f| f.ts);
                let first = it.next()?;
                let (mut lo, mut hi) = (first, first);
                for ts in it {
                    lo = lo.min(ts);
                    hi = hi.max(ts);
                }
                Some(hi.saturating_sub(lo))
            })
            .filter(|d| *d > 0)
            .max()
    }
}

/// The value range a source declares for a stream, in the stream's physical units.
///
/// A declaration, not a measurement: nothing here says any value was read. `min` and `max` are the
/// source's own bounds, recorded verbatim — Veridex neither widens them nor decides they are wrong.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DeclaredRange {
    /// The lowest value the source says the stream takes.
    pub min: f64,
    /// The highest value the source says the stream takes.
    pub max: f64,
}

/// A modality of recorded data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Modality {
    /// Camera / image streams.
    Video,
    /// Scalar proprioceptive state (joint positions, gripper, etc.).
    ScalarState,
    /// Commanded actions.
    Action,
    /// Audio.
    Audio,
    /// Tactile or force/torque sensing.
    TactileForceTorque,
    /// LiDAR / radar point-cloud streams (autonomy rig). The per-point field layout is declared in
    /// [`Stream::point_fields`].
    PointCloud,
    /// Inertial measurement unit (linear acceleration + angular velocity).
    Imu,
    /// GNSS global-position fix.
    Gnss,
    /// A decoded CAN-bus signal (a named channel from a DBC).
    CanSignal,
    /// Ego-vehicle pose / odometry.
    EgoPose,
    /// A channel that announces the rig's *geometry* rather than measuring the world: a
    /// `sensor_msgs/msg/CameraInfo`, a `tf2_msgs/msg/TFMessage`.
    ///
    /// Distinct from [`Modality::ScalarState`], which these used to fall into, because the two
    /// answer opposite questions about a value. A joint-position stream that carries no summarizable
    /// values is a measurement Veridex could not read, and `STATISTICAL.UNMEASURED_VALUES` is right
    /// to say so. A calibration channel has no values to summarize *by construction* — it announces
    /// a transform, not a reading — so reporting it as unmeasured describes the request rather than
    /// the data, and buries the streams that genuinely went unread in a longer list.
    ///
    /// Its content is not lost: it is decoded into [`Dataset::calibration`], which is where a rig's
    /// geometry belongs, and the `autonomy.calibration-*` checks grade it there.
    Calibration,
    /// A channel that reports the rig's own **health** rather than measuring the world: a
    /// `diagnostic_msgs/msg/DiagnosticArray`, which is what the `diagnostic_updater` in a ROS driver
    /// and the `diagnostic_aggregator` beside it publish.
    ///
    /// Not a rig sensor, for the reason [`Modality::Calibration`] is not: it observes the rig rather
    /// than the scene, so comparing its span against a LiDAR's would report a synchronized rig as
    /// drifting. It has no values to summarize either — a level and a sentence are not a measurement
    /// — so the statistical family passes over it rather than listing it as unread.
    ///
    /// Its content is not lost: it is summarized into [`Stream::observed_diagnostics`], where
    /// `autonomy.reported-health` grades what the components said about themselves.
    Diagnostics,
    /// A channel drawn **for a viewer**: a `visualization_msgs` marker, an image overlay
    /// (`foxglove_msgs/ImageMarkerArray`, `foxglove.ImageAnnotations`), a 3D scene update.
    ///
    /// Not a sensor, for the reason [`Modality::Calibration`] is not: it is derived from other
    /// streams for display, not sampled from the world. Typing it by topic name made it one — the
    /// nuScenes-to-MCAP converter publishes `/CAM_FRONT/image_markers_lidar` beside each camera, and
    /// the word "image" made twelve overlay topics twelve cameras, each then reported for declaring
    /// no frame, carrying no capture time and no pixel dimensions. Nothing here is a value to
    /// summarize either, so the statistical family passes over it.
    Visualization,
}

impl Modality {
    /// The stable canonical tag for this modality, used in hashing and reporting.
    pub fn tag(self) -> &'static str {
        match self {
            Modality::Video => "video",
            Modality::ScalarState => "scalar-state",
            Modality::Action => "action",
            Modality::Audio => "audio",
            Modality::TactileForceTorque => "tactile-force-torque",
            Modality::PointCloud => "point-cloud",
            Modality::Imu => "imu",
            Modality::Gnss => "gnss",
            Modality::CanSignal => "can-signal",
            Modality::EgoPose => "ego-pose",
            Modality::Calibration => "calibration",
            Modality::Diagnostics => "diagnostics",
            Modality::Visualization => "visualization",
        }
    }

    /// Whether this modality is an **AV-native rig sensor** (LiDAR/radar, IMU, GNSS, CAN, ego-pose).
    /// Used to detect an autonomy rig: these modalities never appear in a manipulation dataset, so a
    /// dataset carrying several is a sensor rig, which routes cross-sensor sync to the rig-wide
    /// `AUTONOMY.RIG_SYNC` check instead of the pairwise `TEMPORAL.CLOCK_SKEW`. Camera (`Video`) is a
    /// rig sensor too but also appears in manipulation, so it does not mark a rig on its own.
    pub fn is_rig_sensor(self) -> bool {
        matches!(
            self,
            Modality::PointCloud
                | Modality::Imu
                | Modality::Gnss
                | Modality::CanSignal
                | Modality::EgoPose
        )
    }

    /// Whether this modality **samples the physical world** — a measurement of something outside the
    /// process, on a cadence its hardware sets.
    ///
    /// Wider than [`Modality::is_rig_sensor`], and asking a different question. That one asks
    /// "does the presence of this stream mean we are looking at an autonomy rig", which a camera
    /// does not answer (manipulation datasets have cameras). This one asks "is this stream a sensor
    /// at all", which a camera plainly is — and which `/rosout`, `/parameter_events`, a commanded
    /// trajectory, and a `CameraInfo` channel plainly are not.
    ///
    /// `AUTONOMY.RIG_SYNC` compares spans across this set, because that check's whole claim is that
    /// sensors recording one drive segment should cover the same window. A log topic writes when a
    /// node has something to say and a parameter event fires at startup; neither has a window to
    /// cover, and neither has observations to be mis-aligned. Every `ros2 bag record -a` captures
    /// all three, so grading them as sensors failed a synchronized rig with an error naming
    /// `/rosout` as the sensor that drifted.
    pub fn is_sensor(self) -> bool {
        self.is_rig_sensor()
            || matches!(
                self,
                Modality::Video | Modality::Audio | Modality::TactileForceTorque
            )
    }
}

/// What a stream's timestamps actually are.
///
/// Not every source records time. RLDS/TFDS has no per-step timestamp at all, so its frames are
/// stamped with their step index — a perfectly good *order*, and not a measurement of anything. The
/// distinction has to be in the CDM rather than in a comment, because a check cannot tell the two
/// apart by looking at the numbers: an index is flawlessly monotonic, perfectly regular, and
/// identical across every stream of an episode, so every temporal check *passes* on it. That pass is
/// what reaches the report and the signed certificate, where it reads as "these sensors are
/// synchronized" rather than "there was nothing here to measure".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClockKind {
    /// Timestamps are measured time on some clock. Every temporal check applies.
    #[default]
    Measured,
    /// Timestamps are a positional step index, not time. The checks that compare durations, rates,
    /// gaps, or cross-stream alignment have nothing to measure and abstain, and
    /// `temporal.clock-measurability` reports that they did.
    StepIndex,
}

impl ClockKind {
    /// The stable canonical tag for this kind, used in hashing and reporting.
    pub fn tag(self) -> &'static str {
        match self {
            ClockKind::Measured => "measured",
            ClockKind::StepIndex => "step-index",
        }
    }
}

/// One stream within an episode (e.g. a camera, a joint-state channel).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stream {
    /// Stream name, unique within its episode. The canonical sort key.
    pub name: String,
    /// The modality of this stream.
    pub modality: Modality,
    /// Declared/nominal sampling rate in Hz, if the source states one.
    pub declared_rate_hz: Option<f64>,
    /// Identifier of the clock this stream's timestamps are measured against. Streams sharing a
    /// `clock_id` are directly comparable; differing ids require alignment (the `TEMPORAL.CLOCK_SKEW`
    /// check, design D4).
    pub clock_id: String,
    /// Whether [`Frame::ts`] is *measured time* or a positional index. Defaults to
    /// [`ClockKind::Measured`]; a source that records no clock at all (RLDS/TFDS) sets
    /// [`ClockKind::StepIndex`].
    #[serde(default)]
    pub clock_kind: ClockKind,
    /// Declared element data type of each value (e.g. `float32`, `uint8`, `video`), if the source
    /// states one. Checks compare it across a stream's appearances; Veridex never infers it.
    pub dtype: Option<String>,
    /// Declared per-frame value shape (tensor dimensions), if the source states one. A stream that
    /// keeps a different `shape` in different episodes cannot be batched — the
    /// `structural.shape-consistency` check flags that. `None` when the source declares no shape.
    pub shape: Option<Vec<u64>>,
    /// The source's own name for each scalar dimension of this stream, in dimension order — a
    /// LeRobot feature's `names`, the `name[]` array a `JointState` publishes, an IMU's fixed axes.
    ///
    /// Every statistical finding on a multi-DoF stream names a dimension, and a dimension index is
    /// only actionable if the reader can map it back to a joint. "`observation.state` dim 5 is
    /// saturated" sends someone to count columns; "`observation.state` joint `gripper` is saturated"
    /// does not. `None` where the source names nothing, or names something that is not one name per
    /// scalar (an image feature's `["height", "width", "channel"]` describes axes of a tensor, not
    /// elements of a vector) — the findings then fall back to the index, as they always did.
    pub dim_names: Option<Vec<String>>,
    /// The frames, in recorded order. Frame order is data-defined and is preserved (not sorted).
    pub frames: Vec<Frame>,
    /// Stored per-stream summary statistics, if the source records them (e.g. LeRobot's
    /// `meta/stats.json`). Checks may sanity-check these without decoding frame payloads.
    pub stats: Option<StreamStats>,
    /// Stored statistics **per dimension** of a multi-DoF feature, when the source records per-element
    /// arrays (LeRobot's `meta/stats.json` stores `min`/`max`/… as vectors). `None` for a scalar
    /// feature — its one dimension is already in [`Stream::stats`]. The `statistical.stored-vs-observed`
    /// check pairs these with [`Stream::observed_dim_stats`] so a stale stat in a non-first joint is
    /// caught: robot normalization is per dimension, so an element-0-only comparison gives false
    /// confidence.
    pub dim_stats: Option<Vec<DimStats>>,
    /// Statistics Veridex **recomputed** from the actual feature values, when the adapter reads them
    /// (the LeRobot adapter fingerprints feature cells, so it recomputes these in the same pass). The
    /// `statistical.stored-vs-observed` check compares these against [`Stream::stats`] to catch a
    /// stale or wrong `meta/stats.json`. `None` when the source's values weren't read.
    pub observed_stats: Option<StreamStats>,
    /// How often the stream's recomputed values sit exactly pinned at an extreme, when the adapter
    /// reads them. The `statistical.saturation` check uses this to flag a clamped/saturated actuator.
    /// `None` when the source's values weren't read.
    pub observed_saturation: Option<Saturation>,
    /// Count of **non-finite** scalar feature values (NaN or ±infinity) the adapter encountered when
    /// recomputing from the actual data — scanning *every* dimension of a multi-DoF cell, not just the
    /// first, so a NaN buried in one joint is still counted. These are excluded from [`Stream::observed_stats`]
    /// (a NaN would poison every summary), so this field is the only record that they exist — the
    /// `statistical.non-finite-observed` check flags any stream where it is non-zero. `None` when the
    /// source's values weren't read; `Some(0)` when they were read and all were finite.
    pub observed_non_finite: Option<u64>,
    /// Recomputed statistics **per dimension** of a multi-DoF feature, when the adapter reads values
    /// and the feature has more than one dimension (`None` for scalar streams — their single
    /// dimension is already in [`Stream::observed_stats`] — and where values weren't read). The
    /// `statistical.extreme-outlier` check scans these so a spike buried in one joint of a 7-DoF
    /// `action` is caught, not just element 0.
    pub observed_dim_stats: Option<Vec<DimStats>>,
    /// Whether the source **declares** this stream is delivered *latched* — published once and
    /// retained for late subscribers, rather than sampled on a cadence.
    ///
    /// `None` means the source says nothing about delivery, which is most sources; it is never
    /// inferred from the frames. A one-message stream and a latched stream look identical in the
    /// data, and the difference is the whole point: one is a sensor that fired once and stopped, the
    /// other is a transform tree doing exactly what it is supposed to. Only a recorded QoS profile
    /// distinguishes them, so only a recorded QoS profile sets this.
    ///
    /// `Some(true)` suppresses `STRUCTURAL.SINGLE_FRAME_STREAM` and the start/end-offset checks for
    /// the stream, whose statements — "no temporal signal", "ends before the others" — are true of
    /// every latched topic by design and describe a fault in none of them. Bound into the content
    /// hash (`canonical.rs`) since CANONICAL_VERSION v8, because checks reach different verdicts on
    /// it: without that, a rig whose transform tree is latched and one whose LiDAR died after one
    /// sweep would hash alike, and the clean one's certificate would verify the broken one.
    #[serde(default)]
    pub latched: Option<bool>,
    /// The range the **source declares** this stream's values fall in — a DBC signal's `[min|max]`,
    /// the physical span the bus designer specified.
    ///
    /// Distinct from [`Stream::stats`] and [`Stream::observed_stats`], which are summaries *of
    /// values*: this is a claim the source makes *about* them, before any value is read. Recording
    /// it is what lets a check ask the one question neither summary can — whether the values agree
    /// with what the source said they would be. They disagree when a log is decoded against the
    /// wrong database, which produces plausible numbers that are wrong in every stream at once.
    #[serde(default)]
    pub declared_range: Option<DeclaredRange>,
    /// Declared per-point field layout (e.g. `x`, `y`, `z`, `intensity`, `ring`) for a point-cloud
    /// stream (LiDAR/radar). `None` for every non-cloud stream. Order is significant (it is the
    /// point record's field order), so it is preserved, not sorted. Veridex records the declared
    /// schema, never the point payloads. Extension for `autonomy-sensor-data` A0.
    #[serde(default)]
    pub point_fields: Option<Vec<PointField>>,
    /// What the rig's components said about **their own health**, from the
    /// `diagnostic_msgs/msg/DiagnosticArray` messages on this stream — `None` for every stream that
    /// carries none, and for a run that did not open the message bodies. Sorted by component name.
    ///
    /// The other `observed_*` fields summarize what a sensor *measured*; this is the one that
    /// records what the rig *said*. A driver that lost its sensor, a camera that overheated, a
    /// receiver that lost the sky: each is usually reported by its own driver at the time, in the
    /// recording, beside the data — and before this field nothing in Veridex read it.
    #[serde(default)]
    pub observed_diagnostics: Option<Vec<ComponentHealth>>,
    /// The media file backing a video stream, when the source stores its pixels outside the data
    /// table (LeRobot keeps video in `videos/**.mp4` and only the timeline in Parquet). Carries both
    /// what the manifest *declares* about the encoding and what Veridex read out of the container
    /// itself, so the `video.*` checks can compare them. `None` for every stream with no separate
    /// media file — a scalar feature, or a dataset that stores its images inline.
    #[serde(default)]
    pub media: Option<Media>,
    /// How many points the point-cloud messages on this stream actually carried, summarized over the
    /// episode — `None` for every non-cloud stream and for a run that did not open the message
    /// bodies. Extension for `autonomy-sensor-data`.
    ///
    /// [`Stream::point_fields`] records what the cloud's records are *shaped* like; this records
    /// whether there were any. They are different questions with different answers: a LiDAR whose
    /// driver lost its sensor still publishes a perfectly-formed `PointCloud2` at 10 Hz with `width`
    /// of zero, which has the schema, the timestamps, the rate and the frame of a working LiDAR and
    /// none of its data.
    #[serde(default)]
    pub observed_point_counts: Option<PointCounts>,
    /// What this stream's camera frames said about **their own size** — `None` for every source that
    /// carries no per-message image dimensions, and for a run that did not open the message bodies.
    /// Extension for `autonomy-sensor-data`.
    ///
    /// The camera counterpart of [`Stream::observed_point_counts`], and it exists for the same
    /// fault: a driver that lost its sensor keeps publishing well-formed frames at its configured
    /// rate, with the right schema, the right coordinate frame and monotonic timestamps, carrying no
    /// pixels. Read from the message's own `height`/`width`, never from the pixel blob.
    #[serde(default)]
    pub observed_image_dims: Option<ImageDims>,
    /// How many of this stream's message bodies the reader could decode — `None` for every stream
    /// whose schema this reader has no typed decoder for, and for a run that did not open the
    /// message bodies. Extension for `autonomy-sensor-data`.
    ///
    /// Everything else on this struct that came out of a body — the statistics, the point counts,
    /// the frame sizes, the capture stamps, the fix availability — is summarized over the bodies
    /// that *decoded*. This is what says how many there were to decode, and so whether those
    /// summaries describe the stream or a sample of it that the file chose.
    #[serde(default)]
    pub observed_body_decodes: Option<BodyDecodes>,
    /// What this stream's messages declared about the byte order of their own payload — `None` for
    /// every schema that carries no such flag, and for a run that did not open the message bodies.
    /// Extension for `autonomy-sensor-data`.
    ///
    /// The flag says how the bulk blob must be read, and Veridex never reads that blob — which is
    /// exactly why the declaration is worth recording: a consumer that ignores it decodes a
    /// big-endian payload into byte-swapped values, and nothing else in the CDM differs.
    #[serde(default)]
    pub observed_byte_order: Option<ByteOrderCounts>,
    /// What this stream's messages said about **their own** sampling time, against the times the
    /// recorder wrote them — `None` for every source that carries no such stamp, and for a run that
    /// did not open the message bodies. Extension for `autonomy-sensor-data`.
    ///
    /// [`Frame::ts`] is the recorder's clock: the moment a message reached the bag. A ROS message
    /// additionally carries the sensor's own clock in its `header.stamp`, and only that one says when
    /// the data was *sampled*. Every temporal and cross-sensor result on a bag is computed from the
    /// recorder's clock, so this is what says whether that clock is standing in for a sensor clock
    /// that agrees with it — or for one that was never set.
    #[serde(default)]
    pub observed_header_stamps: Option<HeaderStamps>,
    /// What the publisher's own per-message counter said about this stream — how many messages it
    /// numbered, against how many the recording holds. `None` for every source that carries no such
    /// counter, and for a run that did not open the messages. Extension for `autonomy-sensor-data`.
    ///
    /// The difference between this and [`Stream::frames`]'s timing is the difference between a
    /// measurement and an inference. `AUTONOMY.SEQUENCE_COMPLETE` estimates lost frames from a
    /// stream's median cadence, which needs a cadence to exist at all and abstains on anything
    /// event-driven. A publisher that numbers its messages has already counted them.
    #[serde(default)]
    pub observed_sequence: Option<SequenceNumbers>,
    /// What this stream's satellite receiver said about **its own** ability to fix a position — how
    /// many messages it published, and how many of those it stamped as having no fix at all. `None`
    /// for every non-GNSS stream, for a source that carries no such status, and for a run that did
    /// not open the message bodies. Extension for `autonomy-sensor-data`.
    ///
    /// Two sources state it. A `NavSatFix` carries `NavSatStatus.status`, and a KITTI OXTS row carries
    /// `numsats` — the satellites the receiver tracked, where zero is the same fact in the row's own
    /// terms. The difference is what each one then says about its coordinates, and it is why the ROS
    /// case is the stronger one:
    ///
    /// A `NavSatFix` whose `status` is `STATUS_NO_FIX` still carries latitude, longitude and
    /// altitude — whatever the driver last had, or zero — so those fields are not recorded as a
    /// position, and the message contributes no values. That leaves a frame with a timestamp and
    /// nothing in it, which every timing check reads as a continuous stream. This is the count that
    /// says otherwise: without it a receiver that lost the sky for most of a drive is
    /// indistinguishable, in a report, from one that never did.
    #[serde(default)]
    pub observed_fix_availability: Option<FixAvailability>,
    /// How far this stream's satellite receiver said the vehicle moved, one entry per fixed-length
    /// window of the recording. `None` for every non-GNSS stream, for a receiver that never fixed,
    /// and for a run that did not open the message bodies. Extension for `autonomy-sensor-data`.
    ///
    /// **A summary, never a position.** Each window keeps the straight-line distance between its
    /// first and last fix and the time between them, and nothing that locates the vehicle: the
    /// coordinates are read, used and dropped inside the decoder. That is enough to say how fast the
    /// receiver thinks the vehicle moved, which is what `autonomy.gnss-odometry-agreement` compares
    /// against the ego trajectory, and it keeps a report or certificate from carrying where a drive
    /// went.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_gnss_travel: Option<Vec<TravelWindow>>,
    /// How far this stream's IMU says the vehicle turned, one entry per fixed-length window: the
    /// gyro's angular speed integrated over time. `None` for every stream that is not an `Imu`, for
    /// one that reports no angular velocity, and for a run that did not open the message bodies.
    /// Extension for `autonomy-sensor-data`; `autonomy.imu-odometry-agreement` compares it with the
    /// ego trajectory's orientation.
    ///
    /// The *magnitude* of the angular velocity, so the result does not depend on how the IMU is
    /// mounted: an upside-down or sideways IMU turns as far as the vehicle it is bolted to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_imu_rotation: Option<Vec<RotationWindow>>,
    /// The coordinate frame this sensor's data is expressed in (a ROS `header.frame_id`, e.g.
    /// `lidar_top` or `camera_front`), when the source records one. This is the name that has to
    /// appear in [`Calibration::transforms`] for the sensor to be relatable to any other — the
    /// `autonomy.sensor-frame-resolution` check reads it. `None` for a source that declares no frame.
    #[serde(default)]
    pub frame_id: Option<FrameId>,
}

impl Stream {
    /// Whether this stream's timestamps are measured time, and so can be compared, differenced, or
    /// turned into a rate.
    ///
    /// Every temporal check guards on this. A step index passes all of them trivially — it is
    /// perfectly monotonic, perfectly regular, and identical across an episode's streams — and that
    /// pass is indistinguishable in a report from a genuinely well-synchronized rig.
    pub fn has_measured_time(&self) -> bool {
        self.clock_kind == ClockKind::Measured
    }
}

/// Recomputed summary statistics for one dimension of a multi-DoF feature, tagged with its index.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DimStats {
    /// The dimension index within the feature cell (e.g. `6` for the gripper of a 7-DoF `action`).
    pub dim: u64,
    /// The recomputed statistics for that dimension's values.
    pub stats: StreamStats,
}

/// How often a stream's recomputed values sit **exactly** at their extreme — the fingerprint of a
/// saturated/clamped actuator. Values are counted as pinned only on exact equality with the observed
/// min/max (the same false-positive-free philosophy as `STRUCTURAL.STUCK_STREAM`): a real, noisy
/// sensor never lands on the same float many times, so a large pinned fraction is unambiguous.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Saturation {
    /// Finite values considered (the denominator for the pinned fractions).
    pub sample_count: u64,
    /// Values exactly equal to `min`.
    pub at_min: u64,
    /// Values exactly equal to `max`.
    pub at_max: u64,
    /// The observed minimum the `at_min` count is pinned to.
    pub min: f64,
    /// The observed maximum the `at_max` count is pinned to.
    pub max: f64,
    /// The dimension index this summary is for, within a multi-DoF feature cell (0 for a scalar
    /// stream, or the saturating joint of a vector — e.g. `6` for the gripper of a 7-DoF `action`).
    /// The adapter reports the worst-saturating dimension; the check names it in its finding.
    pub dim: u64,
}

/// How many points the point-cloud messages on a stream carried, summarized over the episode.
///
/// A `PointCloud2` states its own point count as `height × width` in the message header, ahead of
/// the bulk `data` blob — so this is read without decoding a single point, the same discipline the
/// rest of the autonomy decode follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointCounts {
    /// Messages whose point count was read (the denominator for `empty`).
    pub message_count: u64,
    /// The smallest point count seen.
    pub min: u64,
    /// The largest point count seen.
    pub max: u64,
    /// How many messages carried no points at all. Counted rather than inferred from `min`, because
    /// "the smallest sweep was empty" and "half the sweeps were empty" are different faults and a
    /// reader acts on them differently.
    pub empty: u64,
}

/// The sizes a camera stream's frames declared, summarized over the episode.
///
/// The camera counterpart of [`PointCounts`]. `min_*`/`max_*` are over the frames that carried
/// pixels: an empty frame has no resolution, and folding its zeros into the range would report every
/// dead camera as one that also changed resolution. All four are zero when every frame was empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageDims {
    /// Frames whose dimensions were read (the denominator for `empty`).
    pub message_count: u64,
    /// How many frames declared no pixels at all — a zero width or a zero height.
    pub empty: u64,
    /// The narrowest frame that carried pixels.
    pub min_width: u32,
    /// The widest frame that carried pixels.
    pub max_width: u32,
    /// The shortest frame that carried pixels.
    pub min_height: u32,
    /// The tallest frame that carried pixels.
    pub max_height: u32,
}

/// How many of a stream's message bodies the reader was able to decode, summarized over the episode.
///
/// Every typed decoder in the ROS readers is strict on purpose: it returns a value only once the
/// body's own invariants prove it is the message it claims to be, so a mislabelled topic, a
/// truncated write or a stubbed payload cannot yield a fabricated reading. That guard is only half
/// a mechanism without this. The bodies that fail it carry a timestamp, a schema and a coordinate
/// frame like any other, so every structural, temporal and frame-resolution result counts them as
/// sound frames — and everything derived from the bodies (a stream's statistics, its point counts,
/// its fix availability, its ego trajectory) is computed from whichever ones survived and reported
/// as a property of the stream.
///
/// So the reader counts its own failures. `attempted` is the messages this reader has a typed
/// decoder for; a stream of a schema it only fingerprints carries no summary at all rather than a
/// summary of zeros, because "nothing failed" and "nothing was tried" are opposite facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BodyDecodes {
    /// Messages whose body this reader tried to decode into a typed reading.
    pub attempted: u64,
    /// How many of those did not decode — the body is present and its own invariants do not hold.
    pub failed: u64,
}

/// What a stream's messages declared about the **byte order of their own payload**, summarized over
/// the episode.
///
/// `sensor_msgs/Image` and `sensor_msgs/PointCloud2` each carry an `is_bigendian` flag, and it is a
/// statement about the bulk blob behind it: the pixels, or the packed point records. Veridex never
/// opens that blob — but the flag is the one field that says how a consumer must read it, and almost
/// nothing reads it. A loader that reinterprets the bytes as a little-endian array, which is what
/// `numpy.frombuffer`, most Python bag tooling and PCL's default readers do, turns a big-endian
/// payload into values that are wrong by byte-swapping rather than absent — a corruption that
/// changes no frame count, no cadence and no schema.
///
/// So this counts the declaration rather than interpreting it, and the check reading it reports what
/// the dataset said. A stream whose messages disagree with each other is worse than one that is
/// consistently big-endian: no single rule reads it correctly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteOrderCounts {
    /// Messages whose byte-order flag this reader read (the denominator).
    pub message_count: u64,
    /// How many of those declared **big-endian** payload bytes.
    pub big_endian: u64,
}

impl ByteOrderCounts {
    /// Whether every message this reader read declared big-endian bytes.
    pub fn all_big_endian(&self) -> bool {
        self.message_count > 0 && self.big_endian == self.message_count
    }

    /// Whether the stream's messages disagree with each other about their own byte order.
    pub fn mixed(&self) -> bool {
        self.big_endian > 0 && self.big_endian < self.message_count
    }
}

/// What a stream's messages said about their own sampling time, against the times they were recorded
/// at, summarized over the episode.
///
/// Every number here is a comparison between two clocks: the sensor's (`header.stamp`) and the
/// recorder's (the bag's log time, which becomes [`Frame::ts`]). A rig whose clocks are disciplined
/// together produces a small, steady offset — the sensor's pipeline latency. The faults are a stamp
/// that was never set, a stamp that runs backwards, and an offset that says the two clocks are not
/// measuring the same time at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeaderStamps {
    /// Messages whose `header.stamp` was decoded (the denominator for `unset`).
    pub message_count: u64,
    /// How many of them carried a stamp of exactly zero — the epoch, which is what a driver that
    /// never stamped its messages publishes and no recording ever legitimately holds.
    pub unset: u64,
    /// The smallest `log_time − header.stamp` over the stamped messages, in nanoseconds. Signed: a
    /// negative offset is a sensor clock running ahead of the recorder's.
    pub min_offset_ns: i64,
    /// The largest such offset. With `min_offset_ns` it brackets the two clocks' disagreement: the
    /// pair being far from zero *together* is a clock difference, while a wide spread between them is
    /// recording jitter.
    pub max_offset_ns: i64,
    /// How many stamped messages carried a stamp earlier than the message recorded before them —
    /// the sensor's clock stepping backwards under a recorder's that did not.
    pub regressions: u64,
}

/// What a publisher's own per-message counter said about a stream, summarized over the episode.
///
/// An MCAP message carries a `sequence` its publisher set: a counter that increments once per
/// message on that channel. A hole in the numbering is direct evidence that a message was published
/// and never reached the file — the transport dropped it, or the recorder could not keep up. No
/// cadence is assumed and no minimum frame count is needed, which is what makes it answerable on the
/// event-driven streams the timing estimate has to abstain on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequenceNumbers {
    /// Messages carrying a number (the denominator).
    pub message_count: u64,
    /// How many numbers the publisher used that the recording does not hold — the sum of the holes
    /// between consecutive messages.
    pub missing: u64,
    /// Messages whose number did not advance past the one before it: a message delivered twice, or a
    /// publisher restarting its counter mid-recording. Either way the numbering below it no longer
    /// means what a hole in it would mean.
    pub non_increasing: u64,
}

/// What a satellite receiver said about its own fix, summarized over the episode.
///
/// `sensor_msgs/msg/NavSatFix` carries a `NavSatStatus.status`, and `STATUS_NO_FIX` (-1) is the
/// receiver stating that the coordinates beside it are not a position. Those messages contribute no
/// values, so a stream of them looks — to every check that reads timestamps — exactly like a healthy
/// one: same frame count, same cadence, same span. Only this pair says how much of the recording the
/// receiver disclaimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixAvailability {
    /// Messages decoded on this stream (the denominator).
    pub message_count: u64,
    /// How many of those the receiver stamped `STATUS_NO_FIX`.
    pub unfixed: u64,
}

impl FixAvailability {
    /// The share of messages the receiver disclaimed, in `[0.0, 1.0]`. Zero when it published none,
    /// so a stream with no messages is not reported as wholly unfixed.
    pub fn unfixed_fraction(&self) -> f64 {
        if self.message_count == 0 {
            return 0.0;
        }
        self.unfixed as f64 / self.message_count as f64
    }
}

/// One window of a satellite receiver's travel — see [`Stream::observed_gnss_travel`].
///
/// Displacement rather than path length on purpose: a fix carries metres of noise, and summing the
/// steps between noisy fixes adds that noise up, so a parked vehicle would appear to drive. The
/// straight line between the first and last fix carries the noise of two fixes, whatever the window
/// holds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TravelWindow {
    /// Timestamp of the window's first fix.
    pub start_ts: TimestampNs,
    /// Timestamp of the window's last fix.
    pub end_ts: TimestampNs,
    /// Great-circle distance between the window's first and last fix, in metres, to the millimetre
    /// (so the hash does not depend on the machine's `sin`).
    pub displacement_m: f64,
    /// Fixes the window holds.
    pub fixes: u64,
}

/// One window of an IMU's rotation — see [`Stream::observed_imu_rotation`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RotationWindow {
    /// Timestamp of the window's first sample.
    pub start_ts: TimestampNs,
    /// Timestamp of the window's last sample.
    pub end_ts: TimestampNs,
    /// The angular speed integrated over the window, in radians (trapezoidal, between consecutive
    /// samples). Built from `*`, `+` and `sqrt` alone, which IEEE-754 rounds identically everywhere,
    /// so the hashed value does not depend on the machine.
    pub rotation_rad: f64,
    /// Samples the window holds.
    pub samples: u64,
}

/// The media file backing a video stream, and what Veridex learned about it.
///
/// A LeRobot video feature is split across two places: the manifest declares the encoding
/// (`meta/info.json` → `features[key].info`) and the timeline lives as one Parquet row per frame,
/// while the pixels live in a separate `.mp4`. Nothing in either half checks the other, which is how
/// a re-encoded or half-uploaded video silently ends up with a different frame count, resolution, or
/// codec than the data it is paired with. This type holds both halves so the `video.*` checks can.
///
/// Veridex reads the container's **headers** only — it never decodes a pixel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Media {
    /// The media file's path relative to the dataset root. For a file the manifest implies but that
    /// is not on disk, this is the path that was looked for.
    pub uri: String,
    /// What the source manifest declares about the encoding.
    pub declared: MediaParams,
    /// Whether the container could be read, and why not when it could not.
    pub status: MediaStatus,
    /// What the container itself says. Every field is `None` unless `status` is
    /// [`MediaStatus::Read`] — and even then a field the container omits stays `None`.
    pub observed: MediaParams,
    /// Frames the container holds (its sample count). Compared against the frames the paired data
    /// stream carries — that disagreement is the video/data desync. `None` when unread.
    pub frame_count: Option<u64>,
    /// The longest interval between two consecutive frames, in nanoseconds, as the container's own
    /// per-frame timing states it.
    ///
    /// [`MediaParams::fps`] is frames over elapsed time — an average, and an average absorbs a
    /// stall. A camera that froze for two seconds in the middle of a minute-long clip still divides
    /// out to its declared rate, so every rate comparison passed on a recording with a hole in it.
    /// This is the quantity that does not average: the worst gap the file itself recorded.
    ///
    /// `None` when the container states no per-frame timing, or states it in an order a single pass
    /// cannot read as elapsed time — not zero, which would mean "measured, and perfectly even".
    pub longest_frame_gap_ns: Option<u64>,
}

/// Whether a stream's media file could be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum MediaStatus {
    /// The container parsed; [`Media::observed`] holds what it declared.
    Read,
    /// The manifest implies a media file that is not on disk.
    Missing,
    /// The file exists but its container could not be parsed.
    Unreadable {
        /// What went wrong, in the container parser's words.
        reason: String,
    },
    /// The manifest declares this stream's pixels live in video files, but no file can be attributed
    /// to an episode — a layout that concatenates episodes into shared files rather than writing one
    /// per episode. Nothing about the container is asserted, and the conformance checks abstain.
    ///
    /// Recorded rather than left absent, because `media: None` is indistinguishable from "this is not
    /// a video feature": with nothing attached, the whole video family iterated past these streams
    /// and emitted nothing at all — not even for a file holding no container. A status the checks can
    /// see is what turns that silence into a statement.
    Unattributable {
        /// Why no file could be attributed, in the adapter's words.
        reason: String,
    },
}

/// Video encoding parameters, either as declared by the manifest or as read from the container.
/// Every field is optional: a source states what it states, and Veridex never infers the rest.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MediaParams {
    /// The codec identifier (an ISO-BMFF sample-entry fourcc such as `avc1`/`hvc1`/`av01`, or the
    /// manifest's own name for it). Compared case-insensitively, and across the known aliases for one
    /// codec, so `h264` and `avc1` are not reported as a mismatch.
    pub codec: Option<String>,
    /// Frame width in pixels.
    pub width: Option<u64>,
    /// Frame height in pixels.
    pub height: Option<u64>,
    /// Frames per second.
    pub fps: Option<f64>,
}

/// The canonical name for a codec, so the manifest's spelling and the container's fourcc compare
/// equal when they mean the same encoder — or `None` when the name is one Veridex does not know.
///
/// A manifest's codec field and a container's sample-entry fourcc are drawn from two different, open
/// namespaces: the manifest usually records the *encoder* (`libx264`, `h264_videotoolbox`,
/// `libopenh264`, whatever was passed to ffmpeg), the container records the *format*. New encoders
/// appear constantly. So an unrecognized spelling yields `None` and the comparison abstains, rather
/// than treating "I have not heard of this" as "these differ" — an open namespace cannot be judged
/// by a closed table without flagging honest data.
pub fn canonical_codec(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "h264" | "avc" | "avc1" | "x264" | "libx264" | "libopenh264" | "openh264"
        | "h264_videotoolbox" | "h264_nvenc" | "h264_qsv" | "h264_vaapi" | "h264_amf"
        | "v_mpeg4/iso/avc" => Some("avc1"),
        "h265" | "hevc" | "hvc1" | "hev1" | "x265" | "libx265" | "hevc_videotoolbox"
        | "hevc_nvenc" | "hevc_qsv" | "hevc_vaapi" | "hevc_amf" | "v_mpegh/iso/hevc" => {
            Some("hvc1")
        }
        "av1" | "av01" | "libaom-av1" | "libsvtav1" | "librav1e" | "av1_nvenc" | "av1_qsv"
        | "av1_vaapi" | "v_av1" => Some("av01"),
        "vp9" | "vp09" | "libvpx-vp9" | "vp9_vaapi" | "vp9_qsv" | "v_vp9" => Some("vp09"),
        "vp8" | "vp08" | "libvpx" | "v_vp8" => Some("vp08"),
        "mpeg4" | "mp4v" | "libxvid" | "xvid" | "v_mpeg4/iso/asp" | "v_mpeg4/iso/sp" => {
            Some("mp4v")
        }
        "mjpeg" | "jpeg" | "mjpg" | "v_mjpeg" => Some("mjpg"),
        "prores" | "apcn" | "prores_ks" | "prores_videotoolbox" | "v_prores" => Some("apcn"),
        _ => None,
    }
}

/// Stored summary statistics for a stream, as recorded by the source (not recomputed by Veridex).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StreamStats {
    /// Minimum value.
    pub min: f64,
    /// Maximum value.
    pub max: f64,
    /// Mean value.
    pub mean: f64,
    /// Standard deviation.
    pub std: f64,
}

// ---- Autonomy / world-model sensor-rig extensions (autonomy-sensor-data A0) ----
//
// These types extend the CDM to represent a multi-sensor autonomy rig without forking the model
// (design A1): a LiDAR is just a [`Stream`] with `Modality::PointCloud`, calibration and the
// transform tree are first-class and time-scoped (A2), and the ego trajectory is a sequence of
// timestamped poses. They are all optional; a manipulation dataset leaves them empty and is
// unaffected.

/// What one component said about **itself** over a recording, summarized from the
/// `diagnostic_msgs/msg/DiagnosticArray` messages a rig publishes about its own hardware.
///
/// A ROS driver written with `diagnostic_updater` publishes its own state, and the
/// `diagnostic_aggregator` beside it republishes the rig's. So a recording made while a sensor was
/// failing usually **contains the driver's own statement that it was failing** — and nothing read
/// it. Every other family sees a sensor that kept publishing: the frames are there, on cadence, in
/// the right frame, and the data within them may be perfectly well-formed rubbish. This is the one
/// record of the rig telling you so at the time.
///
/// Counted per component name, which is what a `DiagnosticStatus` is keyed by, so the summary is
/// about a *piece of hardware* rather than about the topic that reported it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentHealth {
    /// The component's own name, as it published it (e.g. `velodyne: Hardware`). The canonical sort
    /// key, and unique within a stream by construction.
    pub name: String,
    /// The hardware id the component reported, where it reported one.
    pub hardware_id: Option<String>,
    /// How many statuses this component published (the denominator).
    pub messages: u64,
    /// How many of those were `ERROR` (level 2): the component stating it is not working.
    pub error: u64,
    /// How many were `WARN` (level 1).
    pub warn: u64,
    /// How many were `STALE` (level 3): the aggregator stating the component stopped reporting,
    /// which is a different fact from the component reporting a fault.
    pub stale: u64,
    /// The first status message text seen at the component's worst level, as it wrote it — so a
    /// finding can quote the rig rather than paraphrase it. `None` when the component published a
    /// level with no message.
    pub detail: Option<String>,
}

impl ComponentHealth {
    /// The worst level this component reported, as the `DiagnosticStatus` constant
    /// (0 OK, 1 WARN, 2 ERROR, 3 STALE). `STALE` is treated as worse than `WARN` and less severe
    /// than `ERROR` for ordering, which is how `diagnostic_aggregator` ranks them.
    pub fn worst_level(&self) -> u8 {
        if self.error > 0 {
            2
        } else if self.stale > 0 {
            3
        } else if self.warn > 0 {
            1
        } else {
            0
        }
    }

    /// The share of this component's statuses that were `ERROR`, in `[0.0, 1.0]`.
    pub fn error_fraction(&self) -> f64 {
        if self.messages == 0 {
            return 0.0;
        }
        self.error as f64 / self.messages as f64
    }
}

/// One field of a point-cloud stream's per-point record layout (e.g. `x`, `y`, `z`, `intensity`,
/// `ring`). Veridex records the declared schema, never the point payloads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PointField {
    /// The field name (e.g. `x`, `intensity`).
    pub name: String,
    /// The field's declared element type (e.g. `float32`, `uint16`), if the source states one.
    pub dtype: Option<String>,
    /// Where in each point's record this field starts, in bytes, where the source states it.
    ///
    /// A `PointCloud2` is a flat byte blob plus this record, and the offset is the only thing that
    /// says where a consumer reads a field from. Two fields that start at the same byte — a
    /// hand-rolled publisher that copied a template and changed a dtype without recomputing the
    /// offsets — produce correct values for one of them and garbage for the other, from a cloud
    /// whose point count, cadence, field names and dtypes are all exactly right.
    #[serde(default)]
    pub offset: Option<u32>,
    /// How many elements of `dtype` this field holds per point, where the source states it (1 for
    /// a scalar field, which is what every coordinate is).
    #[serde(default)]
    pub elements: Option<u32>,
}

/// A 6-DoF pose: a translation in metres and a unit-quaternion rotation `[x, y, z, w]`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Pose {
    /// Translation `[x, y, z]` in metres.
    pub translation: [f64; 3],
    /// Rotation as a unit quaternion `[x, y, z, w]`.
    pub rotation: [f64; 4],
}

/// A rigid-body transform from `parent_frame` to `child_frame`, valid over an optional
/// `[valid_from, valid_to]` time range on the rig clock. Rigs are recalibrated and coordinate frames
/// can move within a log, so a transform is time-scoped; the autonomy spatial checks resolve the
/// transform valid at each timestamp (design A2). A `None` bound is open-ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transform {
    /// The parent coordinate frame (e.g. `base_link`).
    pub parent_frame: FrameId,
    /// The child coordinate frame (e.g. `lidar_top`).
    pub child_frame: FrameId,
    /// The transform itself (parent → child).
    pub pose: Pose,
    /// Start of the validity range on the rig clock, or `None` for open-ended.
    pub valid_from: Option<TimestampNs>,
    /// End of the validity range on the rig clock, or `None` for open-ended.
    pub valid_to: Option<TimestampNs>,
}

/// A coordinate-frame identifier interned as a short string (`base_link`, `lidar_top`, `map`, …).
pub type FrameId = String;

/// Pinhole camera intrinsics for a named camera stream, with an optional validity range. Distortion
/// coefficients are recorded verbatim in source order (their meaning is model-specific and Veridex
/// does not interpret them) alongside the name of the model they belong to, which is what says how
/// many of them the source should have written.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CameraIntrinsics {
    /// The camera [`Stream::name`] these intrinsics calibrate.
    pub stream: String,
    /// Focal length in pixels, x.
    pub fx: f64,
    /// Focal length in pixels, y.
    pub fy: f64,
    /// Principal point x, in pixels.
    pub cx: f64,
    /// Principal point y, in pixels.
    pub cy: f64,
    /// Distortion coefficients in source order (empty when the source records none).
    pub distortion: Vec<f64>,
    /// The distortion model the coefficients belong to (`plumb_bob`, `rational_polynomial`,
    /// `equidistant`, …), as the source names it — `None` when it does not name one. The
    /// coefficients are recorded verbatim and never interpreted, but the model is what says how many
    /// of them there should be, which is the one thing about them Veridex can check.
    pub distortion_model: Option<String>,
    /// Image width in pixels, as the calibration itself declares it — `None` when the source does
    /// not say. A `sensor_msgs/msg/CameraInfo` carries `width` and `height` in the same message as
    /// the intrinsic matrix, and they are what makes the principal point checkable: `cx` is a pixel
    /// coordinate, so it has to fall inside the image the calibration was computed for.
    pub width: Option<u64>,
    /// Image height in pixels, as the calibration itself declares it — `None` when the source does
    /// not say. See [`CameraIntrinsics::width`].
    pub height: Option<u64>,
    /// Start of the validity range on the rig clock, or `None` for open-ended.
    pub valid_from: Option<TimestampNs>,
    /// End of the validity range on the rig clock, or `None` for open-ended.
    pub valid_to: Option<TimestampNs>,
}

/// The rig's calibration: the coordinate-frame transform (TF) tree and per-camera intrinsics, each
/// time-scoped. Both collections are order-insensitive — canonicalized by content — so two logs that
/// record the same calibration in a different order hash identically.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Calibration {
    /// The transform tree (edges between coordinate frames), time-scoped.
    pub transforms: Vec<Transform>,
    /// Per-camera intrinsics, time-scoped.
    pub intrinsics: Vec<CameraIntrinsics>,
}

/// One timestamped ego-vehicle pose on the episode's clock. The sequence over an episode forms the
/// ego trajectory the `AUTONOMY.EGO_POSE_CONTINUITY` check reads (design A2).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EgoPose {
    /// The pose timestamp on the episode's clock.
    pub ts: TimestampNs,
    /// The ego-vehicle pose at `ts`.
    pub pose: Pose,
}

/// One frame: a timestamped pointer to a value in streamed storage.
///
/// Values are not necessarily held in memory; [`Frame::value_ref`] locates the bytes so checks can
/// stream them on demand (design D2/D5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    /// The frame timestamp on its stream's clock.
    pub ts: TimestampNs,
    /// Where the frame's value lives.
    pub value_ref: ValueRef,
}

/// A reference into streamed storage locating a frame's value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValueRef {
    /// The backing store for the value (a shard path, an MCAP channel, etc.).
    ///
    /// Shared, not owned: every frame of a stream names the same store, and one heap string per
    /// frame was a third of what a frame cost in memory. Clone the stream's `Arc` rather than
    /// formatting the name again.
    pub uri: std::sync::Arc<str>,
    /// Byte offset of the value within `uri`, if applicable.
    pub byte_offset: Option<u64>,
    /// Byte length of the value, if known.
    pub byte_len: Option<u64>,
    /// SHA-256 of the value bytes, if the source records or Veridex has computed it.
    pub content_hash: Option<[u8; 32]>,
}

/// A label / annotation attached to an episode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Label {
    /// The label kind/namespace (e.g. `language`, `success`).
    pub key: String,
    /// The label value.
    pub value: String,
    /// When the annotation applies, on the episode's clock, for a **timestamped** annotation such as a
    /// language event (an instruction that takes effect part-way through an episode). `None` for a
    /// persistent episode-level label. The `semantic.annotation-integrity` check verifies that a
    /// timestamped annotation falls within its episode's time span, never editing it.
    pub ts: Option<TimestampNs>,
}

/// How well a provenance element is known.
///
/// Veridex never infers provenance: an element is either extracted from the source (`Known`),
/// attested by the producer (`Asserted`), or absent (`Unknown`) — design D9.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProvenanceClass {
    /// Extracted directly from the source bytes.
    Known,
    /// Attested by the producer (e.g. a signed assertion).
    Asserted,
    /// Not present.
    Unknown,
}

impl ProvenanceClass {
    /// The stable canonical tag for this class.
    pub fn tag(self) -> &'static str {
        match self {
            ProvenanceClass::Known => "known",
            ProvenanceClass::Asserted => "asserted",
            ProvenanceClass::Unknown => "unknown",
        }
    }
}

/// The scope a [`Provenance`] record applies to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProvenanceScope {
    /// Applies to the whole dataset.
    Dataset,
    /// Applies to a single episode (by index).
    Episode(u64),
    /// Applies to a single stream within an episode.
    Stream { episode: u64, stream: String },
}

/// A provenance record: a set of classified elements for a given scope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Provenance {
    /// What this record describes.
    pub scope: ProvenanceScope,
    /// The provenance elements. Canonicalized by [`ProvenanceElement::key`].
    pub elements: Vec<ProvenanceElement>,
}

/// One provenance fact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProvenanceElement {
    /// The element name (e.g. `sensor`, `license`, `annotator`, `upstream_dataset`).
    pub key: String,
    /// The element value. `None` is valid and expected when `class` is [`ProvenanceClass::Unknown`].
    pub value: Option<String>,
    /// How well this element is known.
    pub class: ProvenanceClass,
}

impl ProvenanceElement {
    /// True when the element carries a value that isn't a low-information placeholder. Placeholder
    /// values (`unknown`, `n/a`, `none`, …) are present in form but empty in substance, so they must
    /// not count as real provenance — for either the completeness check or the coverage score.
    pub fn has_real_value(&self) -> bool {
        self.value
            .as_deref()
            .is_some_and(|v| !is_placeholder_value(v))
    }
}

/// Low-information provenance values that are present in form but empty in substance. Compared
/// case-insensitively after trimming.
const PLACEHOLDER_VALUES: &[&str] = &[
    "",
    "unknown",
    "n/a",
    "na",
    "none",
    "null",
    "nil",
    "todo",
    "tbd",
    "unspecified",
    "placeholder",
    "-",
    "--",
    "?",
];

/// Whether a provenance value is an effectively-empty placeholder.
pub fn is_placeholder_value(value: &str) -> bool {
    let norm = value.trim().to_ascii_lowercase();
    PLACEHOLDER_VALUES.contains(&norm.as_str())
}
