//! Autonomy sensor-rig checks (`autonomy-sensor-data`). The first is rig-wide time sync, the
//! N-sensor generalization of the core pairwise [`ClockSkew`](crate::checks::temporal::ClockSkew).

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::cdm::{CameraIntrinsics, Dataset, Episode, Modality, Stream, Transform};
use crate::check::{Category, Check, CheckContext, Finding, Location, Scope, Severity};

/// Number of AV-native rig sensors (LiDAR/IMU/GNSS/CAN/ego-pose) an episode must carry to be treated
/// as a sensor rig. At this threshold the dataset is unambiguously an autonomy rig, not a manipulation
/// dataset, so cross-sensor sync is reported rig-wide (`AUTONOMY.RIG_SYNC`) rather than as the pairwise
/// `TEMPORAL.CLOCK_SKEW` — which would emit O(n²) findings for one drifting sensor. A manipulation
/// dataset has zero such sensors, so it never enters rig mode and `TEMPORAL.CLOCK_SKEW` is unchanged.
pub const RIG_SENSOR_THRESHOLD: usize = 3;

/// Whether an episode is an autonomy sensor rig: it carries at least [`RIG_SENSOR_THRESHOLD`] streams
/// with an AV-native rig modality. Shared with [`ClockSkew`](crate::checks::temporal::ClockSkew),
/// which skips rig episodes so the two checks never double-report cross-sensor sync.
pub fn is_rig_episode(ep: &Episode) -> bool {
    let sensors = ep.streams.iter().filter(|s| s.modality.is_rig_sensor());
    let mut modalities = std::collections::BTreeSet::new();
    let mut count = 0usize;
    for s in sensors {
        modalities.insert(s.modality.tag());
        count += 1;
    }
    // Sensor count alone is not a rig. A CAN or MF4 measurement is dozens of `CanSignal` streams off
    // one bus — not several sensors observing the world from different places, which is what the rig
    // checks reason about. Requiring two distinct AV-native modalities keeps a bus-only log out of
    // rig mode (where it would trip rig-wide sync on ordinary raster differences) without excluding
    // any real rig, which always mixes LiDAR/IMU/GNSS/ego-pose.
    count >= RIG_SENSOR_THRESHOLD && modalities.len() >= 2
}

/// `min_ts`, `max_ts` over a stream's frames (frames are not assumed sorted). Duplicated from the
/// temporal module's private helper to keep the two check families decoupled.
fn span_bounds(stream: &Stream) -> Option<(i64, i64)> {
    let mut it = stream.frames.iter().map(|f| f.ts);
    let first = it.next()?;
    let (mut lo, mut hi) = (first, first);
    for ts in it {
        lo = lo.min(ts);
        hi = hi.max(ts);
    }
    Some((lo, hi))
}

/// **Rig-wide time sync (design A2/A4).** Across an autonomy rig's sensors, the streams recorded over
/// one drive segment should span the same real-time duration. The rig-wide *spread* — the widest
/// sensor span minus the tightest — is the worst cross-sensor drift; when it exceeds the tolerance a
/// sensor came online late, dropped out early, or ran on a drifting clock, silently mis-aligning that
/// sensor from the rest of the rig. This is the N-sensor generalization of the pairwise
/// [`ClockSkew`](crate::checks::temporal::ClockSkew): it emits **one** finding per episode naming the
/// tightest- and widest-spanning sensors and the spread, instead of O(n²) pairwise findings. Like
/// `ClockSkew` it compares *durations*, so it needs no shared epoch across differing clocks.
pub struct RigSync {
    /// Maximum tolerated spread (widest − tightest span) across the rig's sensors, in nanoseconds.
    pub tolerance_ns: i64,
}

impl Default for RigSync {
    fn default() -> Self {
        RigSync {
            tolerance_ns: 50_000_000, // 50 ms, matching ClockSkew
        }
    }
}

impl Check for RigSync {
    fn id(&self) -> &'static str {
        "autonomy.rig-sync"
    }
    fn finding_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.RIG_SYNC", "AUTONOMY.RIG_SYNC_UNCOMPARED"]
    }
    fn abstention_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.RIG_SYNC_UNCOMPARED"]
    }
    fn title(&self) -> &'static str {
        "Rig-wide time sync"
    }
    fn category(&self) -> Category {
        Category::Autonomy
    }
    fn default_severity(&self) -> Severity {
        Severity::Error
    }
    fn scope(&self) -> Scope {
        Scope::Episode
    }
    fn version(&self) -> &'static str {
        "1"
    }
    fn run(&self, dataset: &Dataset) -> Vec<Finding> {
        self.run_with(dataset, true)
    }
    fn run_in(&self, dataset: &Dataset, context: &CheckContext) -> Vec<Finding> {
        self.run_with(dataset, context.frames_read)
    }
}

impl RigSync {
    /// `frames_read` is false under a metadata-only ingest, where no stream has frames *by request*.
    /// The comparison cannot run then either — but the reason is the request, not the recording, and
    /// an abstention that cannot tell those apart says "this rig could not be checked for drift"
    /// about a rig nobody asked to check. `COVERAGE.*` already states what such a run did not read.
    fn run_with(&self, dataset: &Dataset, frames_read: bool) -> Vec<Finding> {
        let mut findings = Vec::new();
        for ep in &dataset.episodes {
            if !is_rig_episode(ep) {
                continue;
            }
            // Every sensor with a measurable span (name, span, sampling period), sorted by
            // (span, name) so the tightest and widest are deterministic and ties break stably.
            //
            // `is_sensor`, not "every stream in the episode". A rig log carries more than its rig:
            // `/rosout`, `/parameter_events`, `/diagnostics`, a latched transform tree, a
            // `CameraInfo` channel. None of them samples the world, none keeps a sensor's cadence,
            // and all of them are routinely short of the recording's window — so comparing their
            // spans against a LiDAR's reported a synchronized rig as out of sync, at error severity,
            // naming a log topic as the sensor that drifted. Their timing is still covered, by
            // `TEMPORAL.START_OFFSET` / `TEMPORAL.END_OFFSET`, which say what is actually true about
            // them without claiming they are sensors.
            let mut spans: Vec<SensorSpan> = ep
                .streams
                .iter()
                .filter(|s| s.modality.is_sensor())
                .filter_map(|s| {
                    span_bounds(s).map(|(lo, hi)| SensorSpan {
                        name: s.name.as_str(),
                        clock: s.clock_id.as_str(),
                        lo,
                        hi,
                        span: hi.saturating_sub(lo),
                        period: crate::checks::temporal::sampling_period_ns(s),
                    })
                })
                .filter(|s| s.span > 0)
                .collect();
            if spans.len() < 2 {
                if !frames_read {
                    continue;
                }
                // Fewer than two sensors whose span could be measured, so there was no cross-sensor
                // comparison to make. A rig reaches this with a sensor that published once — a
                // driver that emitted a single scan and stopped — and reporting nothing would put
                // "rig sensors within a 20 ms cross-sensor span drift" in a signed certificate on
                // the strength of a comparison that never happened. `world-model-ready` judges that
                // criterion on this check, and a criterion passes only when its check ran and found
                // nothing: saying so here is what stops the vacuous pass.
                findings.push(
                    Finding::new(
                        self.id(),
                        Category::Autonomy,
                        Severity::Info,
                        Location::Episode { episode: ep.index },
                        "AUTONOMY.RIG_SYNC_UNCOMPARED",
                        format!(
                            "episode {}: {} sensor stream(s) have a measurable time span, so the \
                             cross-sensor drift this check exists to measure was never compared",
                            ep.index,
                            spans.len()
                        ),
                    )
                    .with_risk(
                        "Nothing in this run says whether this rig's sensors are synchronized. A \
                         clean result here is the absence of a measurement, not evidence that \
                         observations from different sensors describe the same instant — and \
                         `world-model-ready` judges that criterion on this check.",
                    )
                    .with_remedy(
                        "Check whether a sensor stopped after its first message, or whether the \
                         recording is too short for any sensor to span time; a rig log with one \
                         measurable sensor cannot be checked for cross-sensor drift.",
                    ),
                );
                continue;
            }
            spans.sort_by(|a, b| a.span.cmp(&b.span).then_with(|| a.name.cmp(b.name)));
            let tight = spans[0];
            let wide = spans[spans.len() - 1];
            let spread = wide.span - tight.span;
            // A rig is multi-rate by construction — a 10 Hz LiDAR beside a 100 Hz IMU beside a 5 Hz
            // GNSS — and each sensor's span quantizes to its own period, so a perfectly synchronized
            // rig shows a spread of up to the slower sensor's period with no drift at all. Widen the
            // tolerance by that quantum (see `temporal::sampling_period_ns`); without it the check
            // fires on every honest rig carrying a sensor slower than 20 Hz.
            let allowance = self
                .tolerance_ns
                .saturating_add(tight.period.max(wide.period));
            if spread > allowance {
                findings.push(rig_sync_finding(
                    self.id(),
                    ep.index,
                    tight,
                    wide,
                    spans.len(),
                ));
            }
        }
        findings
    }
}

/// One rig sensor's measured window, as [`RigSync`] compares it.
#[derive(Clone, Copy)]
struct SensorSpan<'a> {
    name: &'a str,
    clock: &'a str,
    lo: i64,
    hi: i64,
    span: i64,
    period: i64,
}

/// The `AUTONOMY.RIG_SYNC` finding for a rig whose tightest- and widest-spanning sensors differ by
/// more than the allowance.
///
/// What the difference *is* depends on whether the two share a clock. Across clocks only durations
/// are comparable, so a duration difference is all there is to say, and it is drift. On one clock the
/// edges are comparable, and a span difference is exactly how much later the tighter sensor started
/// plus how much earlier it stopped — nothing else. The first real rig log reached this: CAN recorded
/// from t=0 and the drivers came up 2–3 s later, all ending together on one recorder clock, and the
/// finding called it "a 2955 ms drift". No clock ran fast. A rate disagreement between capture clocks
/// is `autonomy.sensor-clock`'s finding, made from `header.stamp`; it cannot be seen in one recorder
/// clock's spans. So on a shared clock the finding names the late start and the early stop, each by
/// its size, and the remedy is to trim to the window every sensor covers.
///
/// The finding itself and its severity do not change: an untrimmed window with a sensor missing from
/// part of it is still a rig whose observations are not all paired, and `world-model-ready` judges
/// its sync criterion on this check.
fn rig_sync_finding(
    check: &'static str,
    episode: u64,
    tight: SensorSpan<'_>,
    wide: SensorSpan<'_>,
    sensors: usize,
) -> Finding {
    let ms = |ns: i64| ns as f64 / 1e6;
    let location = Location::Episode { episode };
    if tight.clock != wide.clock {
        return Finding::new(
            check,
            Category::Autonomy,
            Severity::Error,
            location,
            "AUTONOMY.RIG_SYNC",
            format!(
                "episode {episode}: rig sensors are out of sync — `{}` spans {:.1} ms but `{}` \
                 spans {:.1} ms, a {:.1} ms drift across {sensors} sensors",
                tight.name,
                ms(tight.span),
                wide.name,
                ms(wide.span),
                ms(wide.span - tight.span),
            ),
        )
        .with_risk(
            "A sensor out of sync with the rest of the rig mis-aligns its observations from every \
             other sensor and from the ego trajectory, so fused perception and world-model training \
             learn from inconsistent snapshots of the scene.",
        )
        .with_remedy(
            "Re-synchronize the rig against a common time base, or record and apply per-sensor \
             trigger/latency offsets before fusing.",
        );
    }
    // Signed edges: a positive `late` is a later start, a positive `early` an earlier stop. Their
    // sum is the span difference, which exceeds the allowance, so at least one is non-zero.
    let late = tight.lo.saturating_sub(wide.lo);
    let early = wide.hi.saturating_sub(tight.hi);
    let mut edges = Vec::new();
    if late != 0 {
        let side = if late > 0 { "after" } else { "before" };
        edges.push(format!(
            "`{}` starts {:.1} ms {side} `{}`",
            tight.name,
            ms(late.abs()),
            wide.name
        ));
    }
    if early != 0 {
        let side = if early > 0 { "before" } else { "after" };
        let subject = if edges.is_empty() {
            format!("`{}`", tight.name)
        } else {
            "it".to_string()
        };
        edges.push(format!(
            "{subject} stops {:.1} ms {side} `{}`",
            ms(early.abs()),
            wide.name
        ));
    }
    Finding::new(
        check,
        Category::Autonomy,
        Severity::Error,
        location,
        "AUTONOMY.RIG_SYNC",
        format!(
            "episode {episode}: rig sensors do not cover the same window of clock `{}` — {} \
             ({:.1} ms spanned against {:.1} ms, across {sensors} sensors)",
            tight.clock,
            edges.join(" and "),
            ms(tight.span),
            ms(wide.span),
        ),
    )
    .with_risk(
        "For part of the recording the rig is missing a sensor: those observations have no \
         counterpart from it, and a loader that pairs sensors by index rather than by time \
         mis-aligns the whole stream.",
    )
    .with_remedy(
        "Trim each episode to the window every sensor covers, or find why the sensor came online \
         late or stopped early. On one recorder clock this is an edge of the recording, not a clock \
         running fast — a capture clock that disagrees with the recorder's is the \
         `autonomy.sensor-clock` check's finding.",
    )
}

/// **GNSS plausibility (design A2 follow-up).** A satellite fix is the one rig measurement whose
/// validity has an absolute, physical answer: a latitude outside ±90° or a longitude outside ±180°
/// is not a place. When one appears, the receiver, the unit conversion, or the field order is wrong
/// — and every downstream use of the trajectory is wrong with it, silently, because the numbers look
/// like coordinates.
///
/// The second case is a fix at exactly `(0, 0)` for the whole recording. Null Island is a real point
/// in the Gulf of Guinea, so this is judged by **exact equality across every frame**: a receiver that
/// never acquired a fix reports precisely zero, and a vehicle that genuinely drove there would not
/// hold six decimal places of zero for an entire log. That is the same reasoning
/// `STATISTICAL.SATURATED` rests on, and it is what keeps this free of false positives.
///
/// A satellite receiver that told you it had no fix, for a share of the recording nothing else can
/// see.
///
/// Two sources state it, in their own words. A `sensor_msgs/msg/NavSatFix` carries the receiver's
/// verdict in `NavSatStatus.status`; a KITTI OXTS row carries the number of satellites it tracked,
/// and zero of them is the same fact — the position beside it was not measured from the sky. The
/// paragraphs below are the ROS case, which is the stronger one: there the message disclaims its own
/// coordinates, while an OXTS row still reports a blended inertial position.
///
/// `sensor_msgs/msg/NavSatFix` carries the receiver's own verdict in `NavSatStatus.status`, and
/// `STATUS_NO_FIX` means the latitude and longitude beside it are whatever the driver left behind —
/// the last known position, or zero. Veridex does not record those as measurements, which is right:
/// a vehicle is not parked at Null Island because its receiver lost the sky. But it made the outage
/// vanish. The message still produced a frame, with a timestamp and nothing in it, so the stream
/// keeps its frame count, its cadence and its span, and every temporal check reads it as continuous.
/// The surviving fixes are all `autonomy.gnss-plausibility` sees, and they are plausible.
///
/// A recording whose receiver had no fix for four fifths of the drive was, in a report, identical to
/// one that never lost it — same findings, same score, same grade — and certified `world-model-ready`
/// on GNSS. This is the count that separates them.
///
/// The threshold is a *fraction* rather than any outage at all, because a brief one is a fact about
/// the road and not a fault in the data: a tunnel, an underpass, an urban canyon. What is a fault is
/// a trajectory that is mostly absence.
pub struct GnssFixAvailability {
    /// Maximum tolerated share of a receiver's messages that may declare no fix before the stream is
    /// flagged.
    pub max_unfixed_fraction: f64,
}

impl Default for GnssFixAvailability {
    fn default() -> Self {
        GnssFixAvailability {
            max_unfixed_fraction: 0.5, // half
        }
    }
}

impl Check for GnssFixAvailability {
    fn id(&self) -> &'static str {
        "autonomy.gnss-fix-availability"
    }
    fn finding_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.GNSS_NO_FIX", "AUTONOMY.GNSS_STATUS_UNREAD"]
    }

    fn abstention_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.GNSS_STATUS_UNREAD"]
    }
    fn title(&self) -> &'static str {
        "GNSS fix availability"
    }
    fn category(&self) -> Category {
        Category::Autonomy
    }
    fn default_severity(&self) -> Severity {
        Severity::Error
    }
    fn scope(&self) -> Scope {
        Scope::Stream
    }
    fn version(&self) -> &'static str {
        "1"
    }
    fn run(&self, dataset: &Dataset) -> Vec<Finding> {
        let mut findings = Vec::new();
        for ep in &dataset.episodes {
            for stream in &ep.streams {
                // Every stream that carried a `NavSatFix`. Keyed on the summary rather than on the
                // modality: the summary exists exactly when the decode read `NavSatFix` bodies, so a
                // stream without one had nothing to disclaim and is not silently passed as fixed.
                let Some(fix) = stream.observed_fix_availability else {
                    continue;
                };
                let fraction = fix.unfixed_fraction();
                if fraction <= self.max_unfixed_fraction {
                    continue;
                }
                findings.push(
                    Finding::new(
                        self.id(),
                        Category::Autonomy,
                        Severity::Error,
                        Location::Stream {
                            episode: ep.index,
                            stream: stream.name.clone(),
                        },
                        "AUTONOMY.GNSS_NO_FIX",
                        format!(
                            "episode {}: receiver `{}` reported no fix for {:.0}% of its messages \
                             ({} of {}) — that share of the trajectory is not a satellite-measured \
                             position",
                            ep.index,
                            stream.name,
                            fraction * 100.0,
                            fix.unfixed,
                            fix.message_count,
                        ),
                    )
                    .with_risk(
                        "The receiver said so itself, and nothing else in the recording does: a \
                         no-fix message still arrives on time, so the stream keeps its frame count, \
                         its cadence and its span, and every timing check reads it as continuous. \
                         The fixes that did land are plausible, so the plausibility check passes on \
                         them. A world model or a map association built from this trajectory is \
                         built from the fraction that was measured, with the rest interpolated \
                         over, or dead-reckoned, as though it were.",
                    )
                    .with_remedy(
                        "Check the antenna, its placement and the receiver's sky view for the \
                         affected segment, and confirm the route was not mostly enclosed. Where the \
                         outage is real, drop the segment or mark the unfixed spans so downstream \
                         use does not interpolate across them.",
                    ),
                );
            }
        }
        // The same rule the plausibility check follows, on the other half of the message: a `Gnss`
        // stream with no decoded status is one this check never asked its question about. It matters
        // more here than almost anywhere, because the fault this check exists to catch is invisible
        // to every other one — an outage leaves the frames, the cadence and the span intact — so its
        // silence over an undecoded receiver is the exact shape of the defect it is meant to report.
        if let Some((count, listed)) =
            undecoded_receivers(dataset, |s| s.observed_fix_availability.is_some())
        {
            findings.push(
                Finding::new(
                    self.id(),
                    Category::Autonomy,
                    Severity::Info,
                    Location::Dataset,
                    "AUTONOMY.GNSS_STATUS_UNREAD",
                    format!(
                        "{count} satellite receiver stream(s) carry no decoded fix status, so the \
                         availability rule had nothing to measure on them ({listed})"
                    ),
                )
                .with_risk(
                    "Nothing in this run can tell you whether these receivers ever had a fix. The \
                     outage this check exists to catch leaves the frame count, the cadence and the \
                     span intact, so every other check reads such a stream as healthy — and \
                     `world-model-ready` judges that criterion on this check.",
                )
                .with_remedy(
                    "Treat the availability result as unverified for these streams. The status is \
                     a field of the receiver's own `NavSatFix` messages, so it is available \
                     wherever those bodies are decoded rather than only fingerprinted.",
                ),
            );
        }
        findings
    }

    /// Withholds the abstention under a metadata-only ingest.
    ///
    /// The fix status is decoded from a `NavSatFix` body, so a run that opened none read no status
    /// on any dataset — and `AUTONOMY.GNSS_STATUS_UNREAD` would then tell a reader that a receiver
    /// "carries no decoded fix status" when the receiver carries it and the run declined to look.
    /// `COVERAGE.METADATA_ONLY` already states the run's shape, and `AUTONOMY.GNSS_NO_FIX` cannot
    /// fire without the status anyway.
    fn run_in(&self, dataset: &Dataset, context: &CheckContext) -> Vec<Finding> {
        if !context.frames_read {
            return Vec::new();
        }
        self.run(dataset)
    }
}

/// GNSS and odometry agreement: the satellite receiver and the ego trajectory are two independent
/// accounts of how the vehicle moved, and each window where they disagree about how far it went is
/// a window where at least one of them is wrong.
///
/// Every other check reads one source at a time, and each source can be self-consistent and wrong:
/// a wheel odometry with a misconfigured wheel radius is smooth, continuous and plausible at every
/// step, and so is a receiver replaying another drive's positions. Only comparing them catches it.
///
/// Compared by **displacement over the same interval**: for each of the receiver's windows (see
/// [`crate::cdm::TravelWindow`], which carries distances and never positions), the ego trajectory's
/// straight-line horizontal displacement between the window's first and last fix, each interpolated
/// from the poses around it. Displacement, not path length, so a fix's metres of noise enter twice
/// rather than once per message — a parked vehicle does not appear to drive. Frame-independent: a
/// distance is the same in `odom` as on the ground, so no transform between the two is needed.
pub struct GnssOdometryAgreement;

impl GnssOdometryAgreement {
    /// A window shorter than this says too little about speed to compare.
    const MIN_SPAN_NS: i64 = 1_000_000_000;
    /// The odometry must bracket each end of a window within this, or it is not interpolated.
    const MAX_BRACKET_NS: i64 = 1_000_000_000;
    /// Disagreement below this is inside two consumer-grade fixes' combined noise.
    const MIN_DISAGREE_M: f64 = 5.0;
    /// …and below this share of the larger distance is inside an ordinary odometry scale error.
    const MIN_DISAGREE_FRACTION: f64 = 0.25;
}

/// The ego trajectory as finite `(ts, x, y)` samples in time order.
fn ego_track(poses: &[crate::cdm::EgoPose]) -> Vec<(i64, f64, f64)> {
    let mut track: Vec<(i64, f64, f64)> = poses
        .iter()
        .map(|p| (p.ts, p.pose.translation[0], p.pose.translation[1]))
        .filter(|(_, x, y)| x.is_finite() && y.is_finite())
        .collect();
    track.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.total_cmp(&b.1))
            .then(a.2.total_cmp(&b.2))
    });
    track
}

/// The trajectory's horizontal position at `ts`, linearly interpolated between the poses either
/// side of it — `None` unless both exist within [`GnssOdometryAgreement::MAX_BRACKET_NS`].
fn ego_position_at(track: &[(i64, f64, f64)], ts: i64) -> Option<(f64, f64)> {
    let after = track.partition_point(|p| p.0 < ts);
    let next = track.get(after)?;
    if next.0 == ts {
        return Some((next.1, next.2));
    }
    let prev = track.get(after.checked_sub(1)?)?;
    if next.0 - prev.0 > GnssOdometryAgreement::MAX_BRACKET_NS {
        return None;
    }
    let f = (ts - prev.0) as f64 / (next.0 - prev.0) as f64;
    Some((
        prev.1 + f * (next.1 - prev.1),
        prev.2 + f * (next.2 - prev.2),
    ))
}

impl Check for GnssOdometryAgreement {
    fn id(&self) -> &'static str {
        "autonomy.gnss-odometry-agreement"
    }
    fn finding_codes(&self) -> &'static [&'static str] {
        &[
            "AUTONOMY.GNSS_ODOMETRY_DISAGREE",
            "AUTONOMY.GNSS_ODOMETRY_UNCOMPARED",
        ]
    }
    fn abstention_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.GNSS_ODOMETRY_UNCOMPARED"]
    }
    fn title(&self) -> &'static str {
        "GNSS and odometry agree"
    }
    fn category(&self) -> Category {
        Category::Autonomy
    }
    fn default_severity(&self) -> Severity {
        Severity::Warning
    }
    fn scope(&self) -> Scope {
        Scope::Stream
    }
    fn version(&self) -> &'static str {
        "1"
    }
    fn run(&self, dataset: &Dataset) -> Vec<Finding> {
        let mut findings = Vec::new();
        for ep in &dataset.episodes {
            let track = ego_track(ep.ego_poses.as_deref().unwrap_or_default());
            // (stream, why it could not be compared)
            let mut uncompared: Vec<(&str, &str)> = Vec::new();
            for stream in &ep.streams {
                let Some(windows) = stream.observed_gnss_travel.as_deref() else {
                    // A receiver with nothing to compare is not a receiver that agreed: the
                    // criterion is judged on this check, and silence would read as a pass.
                    if stream.modality == Modality::Gnss {
                        uncompared
                            .push((stream.name.as_str(), "no usable fix was decoded from it"));
                    }
                    continue;
                };
                if track.len() < 2 {
                    uncompared.push((stream.name.as_str(), "the episode has no ego trajectory"));
                    continue;
                }
                let mut compared = 0usize;
                let mut long_enough = 0usize;
                // (window, gnss metres, odometry metres)
                let mut disagree: Vec<(&crate::cdm::TravelWindow, f64, f64)> = Vec::new();
                for w in windows {
                    if w.end_ts.saturating_sub(w.start_ts) < Self::MIN_SPAN_NS {
                        continue;
                    }
                    long_enough += 1;
                    let (Some(a), Some(b)) = (
                        ego_position_at(&track, w.start_ts),
                        ego_position_at(&track, w.end_ts),
                    ) else {
                        continue;
                    };
                    compared += 1;
                    let odom = (b.0 - a.0).hypot(b.1 - a.1);
                    let gnss = w.displacement_m;
                    let tolerance =
                        Self::MIN_DISAGREE_M.max(Self::MIN_DISAGREE_FRACTION * gnss.max(odom));
                    if (gnss - odom).abs() > tolerance {
                        disagree.push((w, gnss, odom));
                    }
                }
                if compared == 0 {
                    uncompared.push((
                        stream.name.as_str(),
                        if long_enough == 0 {
                            "no stretch of fixes spans a second, too short to measure motion over"
                        } else {
                            "the ego trajectory does not cover both ends of any window"
                        },
                    ));
                    continue;
                }
                let Some(&(worst, gnss, odom)) = disagree
                    .iter()
                    .max_by(|a, b| (a.1 - a.2).abs().total_cmp(&(b.1 - b.2).abs()))
                else {
                    continue;
                };
                let span_s = (worst.end_ts - worst.start_ts) as f64 / 1e9;
                findings.push(
                    Finding::new(
                        self.id(),
                        Category::Autonomy,
                        Severity::Warning,
                        Location::TimeRange {
                            episode: ep.index,
                            stream: stream.name.clone(),
                            start_ts: worst.start_ts,
                            end_ts: worst.end_ts,
                        },
                        "AUTONOMY.GNSS_ODOMETRY_DISAGREE",
                        format!(
                            "episode {}: receiver `{}` and the ego trajectory disagree on how far \
                             the vehicle moved in {} of {} compared window(s); the worst, over \
                             {span_s:.1} s: GNSS {gnss:.1} m ({:.1} m/s), odometry {odom:.1} m \
                             ({:.1} m/s)",
                            ep.index,
                            stream.name,
                            disagree.len(),
                            compared,
                            gnss / span_s,
                            odom / span_s,
                        ),
                    )
                    .with_risk(
                        "Two independent accounts of the same motion that do not match mean at \
                         least one is wrong, and each passes every check that reads it alone: a \
                         mis-scaled wheel odometry is smooth and plausible at every step. A world \
                         model trained on this pairs observations with motion that did not happen.",
                    )
                    .with_remedy(
                        "Check the odometry's scale (wheel radius, encoder ticks) and the \
                         receiver's fix quality over the flagged window, and confirm both topics \
                         come from the same drive.",
                    ),
                );
            }
            if !uncompared.is_empty() {
                let listed = uncompared
                    .iter()
                    .map(|(name, why)| format!("`{name}`: {why}"))
                    .collect::<Vec<_>>()
                    .join("; ");
                findings.push(
                    Finding::new(
                        self.id(),
                        Category::Autonomy,
                        Severity::Info,
                        Location::Episode { episode: ep.index },
                        "AUTONOMY.GNSS_ODOMETRY_UNCOMPARED",
                        format!(
                            "episode {}: {} receiver stream(s) were not compared with the ego \
                             trajectory ({listed})",
                            ep.index,
                            uncompared.len()
                        ),
                    )
                    .with_risk(
                        "A passing agreement result over these receivers is the absence of a \
                         comparison, not evidence the two sources describe the same drive.",
                    )
                    .with_remedy(
                        "Record the ego odometry alongside the receiver for the whole drive, so \
                         each window has a pose before and after it.",
                    ),
                );
            }
        }
        findings
    }

    /// Silent under a metadata-only ingest: both sides are decoded from message bodies, so a run
    /// that opened none has no windows and no poses, and an abstention would describe the flag.
    fn run_in(&self, dataset: &Dataset, context: &CheckContext) -> Vec<Finding> {
        if !context.frames_read {
            return Vec::new();
        }
        self.run(dataset)
    }
}

/// IMU and odometry agreement: the gyro and the ego trajectory's orientation are two independent
/// accounts of how far the vehicle turned, and a window where they disagree is a window where at
/// least one of them is wrong — a gyro railed or stuck at zero, an odometry whose heading comes from
/// a mis-scaled wheel base, or an IMU recorded from a different drive.
///
/// Compared by **total rotation**, frame-independently: the IMU's angular speed (the magnitude of
/// its angular velocity) integrated over each window, against the sum of the rotation angles
/// between consecutive odometry orientations over the same stretch, scaled to the IMU window's span.
/// A magnitude needs no extrinsic between the IMU and the body, so an IMU mounted upside down or on
/// its side is compared as fairly as one mounted level.
pub struct ImuOdometryAgreement;

impl ImuOdometryAgreement {
    /// A window shorter than this says too little about rotation to compare.
    const MIN_SPAN_NS: i64 = 500_000_000;
    /// The odometry's poses inside a window must span at least this share of it.
    const MIN_COVERAGE: f64 = 0.8;
    /// Disagreement below this is inside a consumer gyro's bias over a window.
    const MIN_DISAGREE_RAD: f64 = 0.3;
    /// …and below this share of the larger rotation is inside ordinary heading drift.
    const MIN_DISAGREE_FRACTION: f64 = 0.25;
    /// Two poses logged at one instant whose orientations differ by more than this are two
    /// different headings the recorder put in no order. Far below any turn the check could report,
    /// and above the rounding of a pose written twice.
    const TIE_RAD: f64 = 1e-6;
}

/// The ego trajectory's orientations as finite unit quaternions with their timestamps, in time order.
fn ego_orientations(poses: &[crate::cdm::EgoPose]) -> Vec<(i64, [f64; 4])> {
    let mut track: Vec<(i64, [f64; 4])> = poses
        .iter()
        .filter_map(|p| {
            let q = p.pose.rotation;
            let norm = q.iter().map(|v| v * v).sum::<f64>().sqrt();
            (norm.is_finite() && norm > 0.0).then(|| (p.ts, q.map(|v| v / norm)))
        })
        .collect();
    track.sort_by_key(|p| p.0);
    track
}

/// The angle in radians between two unit quaternions — how far one orientation turns to the other.
fn rotation_between(a: &[f64; 4], b: &[f64; 4]) -> f64 {
    let dot: f64 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    2.0 * dot.abs().min(1.0).acos()
}

impl Check for ImuOdometryAgreement {
    fn id(&self) -> &'static str {
        "autonomy.imu-odometry-agreement"
    }
    fn finding_codes(&self) -> &'static [&'static str] {
        &[
            "AUTONOMY.IMU_ODOMETRY_DISAGREE",
            "AUTONOMY.IMU_ODOMETRY_UNCOMPARED",
        ]
    }
    fn abstention_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.IMU_ODOMETRY_UNCOMPARED"]
    }
    fn title(&self) -> &'static str {
        "IMU and odometry agree"
    }
    fn category(&self) -> Category {
        Category::Autonomy
    }
    fn default_severity(&self) -> Severity {
        Severity::Warning
    }
    fn scope(&self) -> Scope {
        Scope::Stream
    }
    fn version(&self) -> &'static str {
        "1"
    }
    fn run(&self, dataset: &Dataset) -> Vec<Finding> {
        let mut findings = Vec::new();
        for ep in &dataset.episodes {
            let track = ego_orientations(ep.ego_poses.as_deref().unwrap_or_default());
            let mut uncompared: Vec<(&str, String)> = Vec::new();
            for stream in &ep.streams {
                let Some(windows) = stream.observed_imu_rotation.as_deref() else {
                    if stream.modality == Modality::Imu {
                        uncompared.push((
                            stream.name.as_str(),
                            "no angular velocity was decoded from it".into(),
                        ));
                    }
                    continue;
                };
                if track.len() < 2 {
                    uncompared.push((
                        stream.name.as_str(),
                        "the episode has no ego trajectory".into(),
                    ));
                    continue;
                }
                let (mut compared, mut long_enough, mut unordered) = (0usize, 0usize, 0usize);
                // (window, imu radians, odometry radians scaled to the window)
                let mut disagree: Vec<(&crate::cdm::RotationWindow, f64, f64)> = Vec::new();
                for w in windows {
                    let span = w.end_ts.saturating_sub(w.start_ts);
                    if span < Self::MIN_SPAN_NS {
                        continue;
                    }
                    long_enough += 1;
                    let from = track.partition_point(|p| p.0 < w.start_ts);
                    let to = track.partition_point(|p| p.0 <= w.end_ts);
                    let inside = &track[from..to];
                    let (Some(first), Some(last)) = (inside.first(), inside.last()) else {
                        continue;
                    };
                    let covered = last.0 - first.0;
                    if (covered as f64) < Self::MIN_COVERAGE * span as f64 {
                        continue;
                    }
                    // The turn is summed pose to pose, so it needs the poses in the order the
                    // vehicle took them. Two different headings logged at one instant have no
                    // order the recording vouches for, and summing them in file order walks the
                    // heading back and forth: a converter that logs each half-second of odometry
                    // at one keyframe time read a 48° turn as 90°.
                    if inside.windows(2).any(|p| {
                        p[0].0 == p[1].0 && rotation_between(&p[0].1, &p[1].1) > Self::TIE_RAD
                    }) {
                        unordered += 1;
                        continue;
                    }
                    compared += 1;
                    let turned: f64 = inside
                        .windows(2)
                        .map(|p| rotation_between(&p[0].1, &p[1].1))
                        .sum();
                    let odom = turned * span as f64 / covered as f64;
                    let imu = w.rotation_rad;
                    let tolerance =
                        Self::MIN_DISAGREE_RAD.max(Self::MIN_DISAGREE_FRACTION * imu.max(odom));
                    if (imu - odom).abs() > tolerance {
                        disagree.push((w, imu, odom));
                    }
                }
                if unordered > 0 {
                    uncompared.push((
                        stream.name.as_str(),
                        format!(
                            "in {unordered} window(s) the ego trajectory logs different poses at \
                             the same instant, so the order the vehicle turned in is not recorded"
                        ),
                    ));
                }
                if compared == 0 {
                    if unordered == 0 {
                        uncompared.push((
                            stream.name.as_str(),
                            if long_enough == 0 {
                                "no stretch of samples spans half a second".into()
                            } else {
                                "the ego trajectory does not cover any window".into()
                            },
                        ));
                    }
                    continue;
                }
                let Some(&(worst, imu, odom)) = disagree
                    .iter()
                    .max_by(|a, b| (a.1 - a.2).abs().total_cmp(&(b.1 - b.2).abs()))
                else {
                    continue;
                };
                let span_s = (worst.end_ts - worst.start_ts) as f64 / 1e9;
                findings.push(
                    Finding::new(
                        self.id(),
                        Category::Autonomy,
                        Severity::Warning,
                        Location::TimeRange {
                            episode: ep.index,
                            stream: stream.name.clone(),
                            start_ts: worst.start_ts,
                            end_ts: worst.end_ts,
                        },
                        "AUTONOMY.IMU_ODOMETRY_DISAGREE",
                        format!(
                            "episode {}: IMU `{}` and the ego trajectory disagree on how far the \
                             vehicle turned in {} of {} compared window(s); the worst, over \
                             {span_s:.1} s: IMU {:.1}°, odometry {:.1}°",
                            ep.index,
                            stream.name,
                            disagree.len(),
                            compared,
                            imu.to_degrees(),
                            odom.to_degrees(),
                        ),
                    )
                    .with_risk(
                        "Two independent accounts of the same turning that do not match mean at \
                         least one is wrong, and each passes every check that reads it alone. A \
                         model trained on this pairs what the sensors saw with a heading the \
                         vehicle did not have.",
                    )
                    .with_remedy(
                        "Check the gyro for a stuck or railed axis and the odometry's heading \
                         source (wheel base, yaw fusion) over the flagged window, and confirm both \
                         topics come from the same drive.",
                    ),
                );
            }
            if !uncompared.is_empty() {
                let listed = uncompared
                    .iter()
                    .map(|(name, why)| format!("`{name}`: {why}"))
                    .collect::<Vec<_>>()
                    .join("; ");
                findings.push(
                    Finding::new(
                        self.id(),
                        Category::Autonomy,
                        Severity::Info,
                        Location::Episode { episode: ep.index },
                        "AUTONOMY.IMU_ODOMETRY_UNCOMPARED",
                        format!(
                            "episode {}: {} IMU stream(s) were not compared with the ego \
                             trajectory ({listed})",
                            ep.index,
                            uncompared.len()
                        ),
                    )
                    .with_risk(
                        "A passing agreement result over these IMUs is the absence of a \
                         comparison, not evidence the two sources describe the same drive.",
                    )
                    .with_remedy(
                        "Record the ego odometry alongside the IMU for the whole drive, with its \
                         angular velocity populated.",
                    ),
                );
            }
        }
        findings
    }

    /// Silent under a metadata-only ingest, for the reason [`GnssOdometryAgreement`] is.
    fn run_in(&self, dataset: &Dataset, context: &CheckContext) -> Vec<Finding> {
        if !context.frames_read {
            return Vec::new();
        }
        self.run(dataset)
    }
}

/// Names of `Gnss` streams for which `have` reports no decoded evidence, deduplicated across
/// episodes and rendered as a `list_a_few` phrase with the count.
///
/// Both receiver checks read something the adapter decoded out of `NavSatFix` — the coordinate
/// dimension statistics, or the receiver's own status — and a stream carrying neither is one the
/// check never asked its question about. That silence is indistinguishable in the report from a
/// receiver that was asked and came back clean, which is the whole value of the result. Named by the
/// *property* rather than by a list of formats, which goes stale the moment an adapter reads more.
fn undecoded_receivers<F>(dataset: &Dataset, have: F) -> Option<(usize, String)>
where
    F: Fn(&crate::cdm::Stream) -> bool,
{
    let mut names: std::collections::BTreeSet<&str> = Default::default();
    for ep in &dataset.episodes {
        for s in ep.streams.iter().filter(|s| s.modality == Modality::Gnss) {
            if !have(s) {
                names.insert(s.name.as_str());
            }
        }
    }
    if names.is_empty() {
        return None;
    }
    let names: Vec<&str> = names.into_iter().collect();
    let shown = names.iter().take(4).copied().collect::<Vec<_>>().join(", ");
    let listed = match names.len().saturating_sub(4) {
        0 => shown,
        rest => format!("{shown} and {rest} more"),
    };
    Some((names.len(), listed))
}

/// Reads the per-dimension statistics the `NavSatFix` decode produces, so it needs no per-frame
/// join. A rig whose GNSS was never decoded raises `AUTONOMY.GNSS_UNMEASURED` here rather than
/// relying on `STATISTICAL.UNMEASURED_VALUES`, which was the original arrangement and left a gap:
/// that finding belongs to `statistical.value-measurability`, a different check id, so it disclosed
/// the silence in the report while `world-model-ready` still counted *this* check as passed —
/// "every satellite fix is a possible place" attested over coordinates nobody decoded. A criterion
/// is judged by its own check's findings, so a deferral cannot carry it.
pub struct GnssPlausibility;

/// Where the `NavSatFix` decode puts each coordinate. Matched by name, not by position, so a future
/// decoder that adds a dimension cannot silently shift which one is checked against which bound.
const GNSS_BOUNDS: &[(&str, f64, f64)] = &[("latitude", -90.0, 90.0), ("longitude", -180.0, 180.0)];

impl Check for GnssPlausibility {
    fn id(&self) -> &'static str {
        "autonomy.gnss-plausibility"
    }
    fn finding_codes(&self) -> &'static [&'static str] {
        &[
            "AUTONOMY.GNSS_IMPLAUSIBLE",
            "AUTONOMY.GNSS_UNSET",
            "AUTONOMY.GNSS_UNMEASURED",
        ]
    }

    fn abstention_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.GNSS_UNMEASURED"]
    }
    fn title(&self) -> &'static str {
        "GNSS coordinate plausibility"
    }
    fn category(&self) -> Category {
        Category::Autonomy
    }
    fn default_severity(&self) -> Severity {
        Severity::Error
    }
    fn scope(&self) -> Scope {
        Scope::Stream
    }
    fn version(&self) -> &'static str {
        "1"
    }
    fn run(&self, dataset: &Dataset) -> Vec<Finding> {
        let mut findings = Vec::new();
        for ep in &dataset.episodes {
            for stream in ep.streams.iter().filter(|s| s.modality == Modality::Gnss) {
                let (Some(names), Some(dims)) = (&stream.dim_names, &stream.observed_dim_stats)
                else {
                    continue;
                };
                let stat_for = |wanted: &str| {
                    names
                        .iter()
                        .position(|n| n == wanted)
                        .and_then(|i| dims.iter().find(|d| d.dim as usize == i))
                        .map(|d| d.stats)
                };

                for (name, low, high) in GNSS_BOUNDS {
                    let Some(stats) = stat_for(name) else {
                        continue;
                    };
                    // Either bound broken is enough: the extreme is a real recorded value.
                    let (out, value) = if stats.min < *low {
                        (true, stats.min)
                    } else if stats.max > *high {
                        (true, stats.max)
                    } else {
                        (false, 0.0)
                    };
                    if out {
                        findings.push(
                            Finding::new(
                                self.id(),
                                Category::Autonomy,
                                Severity::Error,
                                Location::Stream {
                                    episode: ep.index,
                                    stream: stream.name.clone(),
                                },
                                "AUTONOMY.GNSS_IMPLAUSIBLE",
                                format!(
                                    "episode {}: stream `{}` records a {name} of {value}, outside \
                                     the possible range [{low}, {high}] — that is not a place",
                                    ep.index, stream.name
                                ),
                            )
                            .with_risk(
                                "A coordinate outside the possible range means the receiver, the \
                                 unit conversion, or the field order is wrong. Every use of the \
                                 trajectory — geo-referencing, map association, cross-drive \
                                 alignment — is wrong with it, and silently, because the numbers \
                                 still look like coordinates.",
                            )
                            .with_remedy(
                                "Check the receiver's output units and the message field order \
                                 (degrees, not radians or scaled integers), then re-record or \
                                 re-convert the affected segment.",
                            ),
                        );
                    }
                }

                // Every fix at exactly (0, 0): a receiver that never acquired one.
                let unset = ["latitude", "longitude"]
                    .iter()
                    .all(|n| stat_for(n).is_some_and(|s| s.min == 0.0 && s.max == 0.0));
                if unset {
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Warning,
                            Location::Stream {
                                episode: ep.index,
                                stream: stream.name.clone(),
                            },
                            "AUTONOMY.GNSS_UNSET",
                            format!(
                                "episode {}: stream `{}` reports latitude and longitude of exactly \
                                 0 for every frame — a receiver that never acquired a fix, not a \
                                 drive through the Gulf of Guinea",
                                ep.index, stream.name
                            ),
                        )
                        .with_risk(
                            "A trajectory anchored at Null Island places the whole recording \
                             somewhere the vehicle never was. Anything that fuses the drive with a \
                             map, or compares it against another drive, is aligned to the wrong \
                             point on Earth.",
                        )
                        .with_remedy(
                            "Confirm the receiver had a fix for the recording (its `status` field \
                             says so) and drop or re-record the segment that did not.",
                        ),
                    );
                }
            }
        }
        // A check that measured nothing must say so, or its silence reads as a pass. This is the
        // same rule `AUTONOMY.POINT_CLOUD_UNMEASURED` follows for a LiDAR whose point counts were
        // never read, and the receiver is that situation one sensor over: a `Gnss` stream with no
        // decoded coordinate statistics is one the plausibility rules never asked their question
        // about, and it came back as clean as a receiver that was asked.
        if let Some((count, listed)) = undecoded_receivers(dataset, |s| {
            s.dim_names.is_some() && s.observed_dim_stats.is_some()
        }) {
            findings.push(
                Finding::new(
                    self.id(),
                    Category::Autonomy,
                    Severity::Info,
                    Location::Dataset,
                    "AUTONOMY.GNSS_UNMEASURED",
                    format!(
                        "{count} satellite receiver stream(s) carry no decoded coordinates, so the \
                         plausibility rules had nothing to measure on them ({listed})"
                    ),
                )
                .with_risk(
                    "Nothing in this run can tell you whether these receivers recorded a possible \
                     place. A clean result here is the absence of a measurement, not evidence that \
                     the trajectory can be geo-referenced — and `world-model-ready` judges that \
                     criterion on this check.",
                )
                .with_remedy(
                    "Treat the plausibility result as unverified for these streams. The \
                     coordinates are read from the receiver's own `NavSatFix` messages, so they \
                     are available wherever those bodies are decoded rather than only fingerprinted.",
                ),
            );
        }
        findings
    }

    /// Withholds the abstention under a metadata-only ingest, for the reason its sibling above does:
    /// the coordinates are decoded from a `NavSatFix` body, so "carries no decoded coordinates"
    /// would describe the request rather than the receiver.
    fn run_in(&self, dataset: &Dataset, context: &CheckContext) -> Vec<Finding> {
        if !context.frames_read {
            return Vec::new();
        }
        self.run(dataset)
    }
}

/// **Rig sequence completeness (design A2).** Over an episode, each rig sensor should deliver frames
/// steadily at its own cadence; a sensor that quietly drops a fraction of its frames leaves the rig
/// with incomplete per-tick snapshots — holes a world model trains straight through. This measures the
/// **aggregate** drop rate: the observed frame count against the count the sensor's own median
/// inter-frame interval implies over its active span, flagging a shortfall beyond
/// [`SequenceComplete::max_drop_fraction`].
///
/// It is complementary to the per-stream checks: [`Gaps`](crate::checks::temporal::Gaps) catches a
/// *single* oversized interval, and [`RateConformance`](crate::checks::temporal::RateConformance)
/// needs a *declared* rate (which MCAP rigs don't carry) — a rig sensor can slip past both while
/// still dropping, say, 15% of its frames as many small holes. The median-interval baseline is robust
/// to those holes (most intervals are still nominal), so it needs no declared rate and no shared clock.
/// Only rig episodes are checked, and only streams with enough frames for a stable median.
pub struct SequenceComplete {
    /// Maximum tolerated fraction of expected frames a sensor may be missing before it is flagged.
    pub max_drop_fraction: f64,
}

impl Default for SequenceComplete {
    fn default() -> Self {
        SequenceComplete {
            max_drop_fraction: 0.05, // 5%
        }
    }
}

impl SequenceComplete {
    /// Above this coefficient of variation the stream has no steady cadence to fall short of, so the
    /// drop estimate is meaningless and the check abstains (see the guard in `run`).
    ///
    /// Lowered from 0.5, which was not consistent with the 5% default drop threshold it guards: on a
    /// 401-frame stream with gaussian jitter and **nothing dropped**, an interval CV of 0.44 measured
    /// "~6% of its frames" and 0.47 measured "~7%" — both inside the zone this constant declared
    /// honest. At high jitter a single interval reaches twice the median by chance often enough that
    /// nothing distinguishes it from a hole, so the estimate is not merely noisy, it is unfounded.
    const MAX_INTERVAL_CV: f64 = 0.40;

    /// Minimum frames for a stable median inter-frame interval; below this the drop estimate is noise.
    const MIN_FRAMES: usize = 8;

    /// How far an inter-frame interval may sit from an exact multiple of the cadence and still be
    /// read as swallowed frames, in units of the cadence. A dropped frame leaves a hole near `k·T`;
    /// an idle burst lands anywhere, so it is not counted.
    ///
    /// Narrowed from 0.25 alongside the CV gate: a window of `[1.75, 2.25]·T` is wide enough that
    /// ordinary jitter walks into it, and each visit was charged as a swallowed frame. Together the
    /// two constants were measured over 40 honest jittery streams (CV 0.1 to 0.45, no drops) with no
    /// false positive, while still catching a real 10% drop rate.
    const MULTIPLE_TOLERANCE: f64 = 0.15;

    /// An interval longer than this many cadence periods is a *silence* rather than jitter: past the
    /// CV gate's 0.40 it lies some five standard deviations out, which ordinary jitter does not
    /// reach. The same factor as `TEMPORAL.GAP`'s default, so the abstention that names a silence
    /// can point at the gap finding reporting it.
    const SILENCE_PERIODS: f64 = 3.0;

    /// Grade a stream from the publisher's own per-message counter, rather than from its timing.
    ///
    /// This is the same question `AUTONOMY.SEQUENCE_COMPLETE` estimates — did this sensor's frames
    /// all make it into the file — answered by counting instead of inferring. It needs no cadence,
    /// so it works on the event-driven streams the estimate abstains on, and no minimum frame count,
    /// so it works on the short ones; and it does not care whether the losses were scattered, which
    /// is precisely the shape the estimate cannot see (a drop spread one frame at a time leaves
    /// intervals near `2·T`, but so does ordinary jitter).
    ///
    /// A counter that ran backwards or stalled makes the numbering below it unreadable — a hole
    /// after a restart is a difference between two unrelated counts, not a loss — so that is
    /// reported on its own and no drop fraction is derived from the stream.
    fn grade_numbering(
        &self,
        episode: u64,
        stream: &Stream,
        q: &crate::cdm::SequenceNumbers,
    ) -> Vec<Finding> {
        let at = || Location::Stream {
            episode,
            stream: stream.name.clone(),
        };
        if q.non_increasing > 0 {
            return vec![Finding::new(
                self.id(),
                Category::Autonomy,
                Severity::Warning,
                at(),
                "AUTONOMY.SEQUENCE_RENUMBERED",
                format!(
                    "episode {}: sensor `{}` re-used or rewound its message numbering {} time(s) \
                     across {} message(s) — the publisher restarted, or a message was delivered \
                     twice",
                    episode, stream.name, q.non_increasing, q.message_count
                ),
            )
            .with_risk(
                "The numbering is what says whether this sensor's messages all arrived, and a \
                 counter that restarts mid-recording makes every hole below it unreadable: a gap \
                 after a restart is the distance between two unrelated counts, not a loss. \
                 Completeness for this stream is unverified, which a clean result would not say.",
            )
            .with_remedy(
                "Check whether the publisher was restarted during the recording, and cut the \
                 segment at the restart rather than treating it as one continuous stream.",
            )];
        }
        if q.missing == 0 {
            return Vec::new();
        }
        let expected = q.message_count.saturating_add(q.missing) as f64;
        let drop_fraction = q.missing as f64 / expected;
        if drop_fraction <= self.max_drop_fraction {
            return Vec::new();
        }
        vec![Finding::new(
            self.id(),
            Category::Autonomy,
            Severity::Warning,
            at(),
            "AUTONOMY.SEQUENCE_DROPPED",
            format!(
                "episode {}: sensor `{}` lost {:.0}% of its messages — the publisher numbered {} \
                 and the recording holds {}",
                episode,
                stream.name,
                drop_fraction * 100.0,
                q.missing + q.message_count,
                q.message_count,
            ),
        )
        .with_risk(
            "This is a count, not an estimate: the messages were published and are not in the \
             file. The timeline hides it — scattered losses leave a cadence that still looks \
             regular — so the rig has incomplete per-tick snapshots while every timing check on \
             this stream passes.",
        )
        .with_remedy(
            "Investigate the transport and the recorder for that sensor (bandwidth, QoS depth, \
             buffer overruns, disk throughput); re-record or mark the affected segments.",
        )]
    }
}

impl Check for SequenceComplete {
    fn id(&self) -> &'static str {
        "autonomy.sequence-complete"
    }
    fn finding_codes(&self) -> &'static [&'static str] {
        &[
            "AUTONOMY.SEQUENCE_COMPLETE",
            "AUTONOMY.SEQUENCE_DROPPED",
            "AUTONOMY.SEQUENCE_RENUMBERED",
            "AUTONOMY.SEQUENCE_UNMEASURED",
        ]
    }
    fn abstention_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.SEQUENCE_UNMEASURED"]
    }
    fn title(&self) -> &'static str {
        "Rig sequence completeness"
    }
    fn category(&self) -> Category {
        Category::Autonomy
    }
    fn default_severity(&self) -> Severity {
        Severity::Warning
    }
    fn scope(&self) -> Scope {
        Scope::Episode
    }
    fn version(&self) -> &'static str {
        "1"
    }
    fn run(&self, dataset: &Dataset) -> Vec<Finding> {
        self.run_with(dataset, true)
    }
    fn run_in(&self, dataset: &Dataset, context: &CheckContext) -> Vec<Finding> {
        self.run_with(dataset, context.frames_read)
    }
}

impl SequenceComplete {
    /// `frames_read` is false under a metadata-only ingest, where every stream is empty *by request*
    /// — so nothing could be judged for a reason that is about the run, not the rig.
    fn run_with(&self, dataset: &Dataset, frames_read: bool) -> Vec<Finding> {
        let mut findings = Vec::new();
        for ep in &dataset.episodes {
            if !is_rig_episode(ep) {
                continue;
            }
            // Sensors this episode could say nothing about. Counted per episode rather than named
            // one by one: a rig carries several, and one sentence saying which family of streams
            // went unjudged is read where a dozen findings are skimmed.
            //
            // Only `is_sensor` streams, for the reason `AUTONOMY.RIG_SYNC` learned the hard way: a
            // rig log also carries `/rosout`, a latched transform tree and a `CameraInfo` channel,
            // none of which has a cadence whose gaps mean dropped observations. Reporting those as
            // unjudged would be noise on every sound recording.
            let mut unmeasured: Vec<&str> = Vec::new();
            // Sensors whose cadence is steady but stops for stretches: (name, silences, longest).
            let mut interrupted: Vec<(&str, usize, i64)> = Vec::new();
            for stream in &ep.streams {
                // A publisher that numbers its messages has already counted them, so where the
                // numbering survived the recording there is nothing left to estimate. The estimate
                // and the measurement are answers to the same question, and an inference must not be
                // allowed to contradict a count — so the measurement takes the stream and the
                // cadence rule below never sees it.
                if let Some(q) = &stream.observed_sequence {
                    findings.extend(self.grade_numbering(ep.index, stream, q));
                    continue;
                }
                if stream.frames.len() < Self::MIN_FRAMES {
                    if stream.modality.is_sensor() {
                        unmeasured.push(stream.name.as_str());
                    }
                    continue;
                }
                // Median positive inter-frame interval — the sensor's own cadence, robust to the very
                // drops we are hunting (a minority of doubled intervals doesn't move the median).
                let mut intervals: Vec<i64> = stream
                    .frames
                    .windows(2)
                    .map(|w| w[1].ts.saturating_sub(w[0].ts))
                    .filter(|d| *d > 0)
                    .collect();
                if intervals.is_empty() {
                    if stream.modality.is_sensor() {
                        unmeasured.push(stream.name.as_str());
                    }
                    continue;
                }
                intervals.sort_unstable();
                let median = intervals[intervals.len() / 2] as f64;
                // A median cadence only means something for a stream that *has* a cadence. An
                // event-driven signal — a change-triggered CAN channel, say — arrives in bursts with
                // long idles, so "frames the median implies over the span" is not a target it ever
                // aimed at, and comparing against it reports a complete log as 88% dropped. Abstain
                // when the intervals are far from uniform; `TEMPORAL.JITTER` is the check for that
                // shape, and a genuinely dropping steady stream stays well inside this bound (5%
                // dropped frames put the CV near 0.2).
                let mean =
                    intervals.iter().map(|d| *d as f64).sum::<f64>() / intervals.len() as f64;
                if mean > 0.0 {
                    let variance = intervals
                        .iter()
                        .map(|d| (*d as f64 - mean).powi(2))
                        .sum::<f64>()
                        / intervals.len() as f64;
                    if variance.sqrt() / mean > Self::MAX_INTERVAL_CV {
                        if stream.modality.is_sensor() {
                            // Abstaining is right either way — a sensor that stopped and an
                            // on-change signal that idled on its bus cycle leave the same
                            // timestamps, holes at exact multiples included — but the cause must
                            // be the true one. A steady cadence broken by a few long silences is
                            // not "irregular", and those silences are exactly what
                            // `TEMPORAL.GAP` reports.
                            let long: Vec<i64> = intervals
                                .iter()
                                .copied()
                                .filter(|d| *d as f64 > Self::SILENCE_PERIODS * median)
                                .collect();
                            let rest: Vec<f64> = intervals
                                .iter()
                                .filter(|d| **d as f64 <= Self::SILENCE_PERIODS * median)
                                .map(|d| *d as f64)
                                .collect();
                            if !long.is_empty()
                                && coefficient_of_variation(&rest) <= Self::MAX_INTERVAL_CV
                            {
                                let longest = long.iter().copied().max().unwrap_or_default();
                                interrupted.push((stream.name.as_str(), long.len(), longest));
                            } else {
                                unmeasured.push(stream.name.as_str());
                            }
                        }
                        continue;
                    }
                }
                if median <= 0.0 {
                    if stream.modality.is_sensor() {
                        unmeasured.push(stream.name.as_str());
                    }
                    continue;
                }
                // Count the frames that are actually missing, rather than dividing the span by the
                // median. A dropped frame leaves a hole that is a *multiple* of the cadence — two
                // periods where one was due — so only an interval close to an integer multiple is
                // counted, and each contributes the `k - 1` frames it swallowed. An interval of no
                // particular relation to the cadence is not a drop: it is a stream that idles, which
                // the span/median estimator charged as missing frames and reported a complete
                // event-driven log as a quarter dropped.
                let missing: f64 = intervals
                    .iter()
                    .map(|d| {
                        let ratio = *d as f64 / median;
                        let k = ratio.round();
                        if k >= 2.0 && (ratio - k).abs() <= Self::MULTIPLE_TOLERANCE {
                            k - 1.0
                        } else {
                            0.0
                        }
                    })
                    .sum();
                if missing <= 0.0 {
                    continue;
                }
                let observed = stream.frames.len() as f64;
                let expected = observed + missing;
                let drop_fraction = missing / expected;
                if drop_fraction > self.max_drop_fraction {
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Warning,
                            Location::Stream {
                                episode: ep.index,
                                stream: stream.name.clone(),
                            },
                            "AUTONOMY.SEQUENCE_COMPLETE",
                            format!(
                                "episode {}: sensor `{}` dropped ~{:.0}% of its frames — {} arrived, \
                                 and the gaps at multiples of its ~{:.1} ms cadence account for \
                                 ~{:.0} more",
                                ep.index,
                                stream.name,
                                drop_fraction * 100.0,
                                stream.frames.len(),
                                median / 1e6,
                                missing,
                            ),
                        )
                        .with_risk(
                            "A sensor missing a fraction of its frames leaves the rig with incomplete \
                             per-tick snapshots: fusion and world-model training fill or skip the \
                             holes, learning from moments where that modality was absent.",
                        )
                        .with_remedy(
                            "Investigate the recorder/transport for that sensor (bandwidth, buffer \
                             overruns, cabling); re-record or mark the affected segments.",
                        ),
                    );
                }
            }
            // Sensors this check could not judge: too few frames to imply a cadence, or a cadence
            // too irregular for a gap to mean a dropped frame rather than an idle bus.
            // `world-model-ready` judges "no rig sensor dropping more than 5% of its frames" here,
            // and a criterion passes when its check ran and found nothing — so a rig whose sensors
            // were all unjudgeable certified against a measurement none of them received.
            if frames_read && !(unmeasured.is_empty() && interrupted.is_empty()) {
                let mut clauses: Vec<String> = Vec::new();
                if !unmeasured.is_empty() {
                    clauses.push(format!(
                        "{} rig sensor(s) carry neither publisher numbering nor a cadence regular \
                         enough to imply how many frames were due, so nothing here says whether \
                         they dropped any ({})",
                        unmeasured.len(),
                        unmeasured.join(", ")
                    ));
                }
                if !interrupted.is_empty() {
                    let named: Vec<String> = interrupted
                        .iter()
                        .map(|(name, n, longest)| {
                            format!(
                                "{name}: {n} silence(s), longest {:.1} ms",
                                *longest as f64 / 1e6
                            )
                        })
                        .collect();
                    clauses.push(format!(
                        "{} rig sensor(s) keep a steady cadence that stops for longer than three \
                         periods ({}) — a sensor that stopped and an on-change signal that idled \
                         leave the same timestamps, so nothing here says how many frames those \
                         silences swallowed; `TEMPORAL.GAP` reports each one",
                        interrupted.len(),
                        named.join("; ")
                    ));
                }
                findings.push(
                    Finding::new(
                        self.id(),
                        Category::Autonomy,
                        Severity::Info,
                        Location::Episode { episode: ep.index },
                        "AUTONOMY.SEQUENCE_UNMEASURED",
                        format!("episode {}: {}", ep.index, clauses.join("; and ")),
                    )
                    .with_risk(
                        "A dropped frame leaves no trace in a recording that does not number its \
                         messages, and for these sensors the cadence could not stand in for that \
                         count. A clean result is the absence of a measurement, not evidence that \
                         nothing was lost.",
                    )
                    .with_remedy(
                        "Record with a transport that preserves publisher sequence numbers (an \
                         MCAP or ROS 1 bag carries them; a rosbag2 `.db3` does not), or check \
                         whether these streams are event-driven rather than sampled.",
                    ),
                );
            }
        }
        findings
    }
}

/// **Ego-pose continuity (design A2).** The ego vehicle's trajectory should evolve smoothly: between
/// consecutive poses the implied speed (distance moved / elapsed time) must stay physically plausible.
/// A jump — a GPS glitch, a localization reset, a stitched-together log — teleports the ego frame, so
/// every sensor observation after it is registered against a wrong pose. This flags an episode whose
/// `ego_poses` contain a step whose implied speed exceeds [`EgoPoseContinuity::max_speed_mps`],
/// reporting the worst jump and how many occurred. Translations are metres and timestamps nanoseconds
/// (per the CDM), so the speed is in m/s. Needs at least two poses with a positive time delta.
pub struct EgoPoseContinuity {
    /// Maximum plausible ego speed in metres per second; a step implying more is a discontinuity.
    pub max_speed_mps: f64,
}

impl Default for EgoPoseContinuity {
    fn default() -> Self {
        // ~360 km/h — far above any ground vehicle, so only a true teleport/reset trips it.
        EgoPoseContinuity {
            max_speed_mps: 100.0,
        }
    }
}

impl Check for EgoPoseContinuity {
    fn id(&self) -> &'static str {
        "autonomy.ego-pose-continuity"
    }
    fn finding_codes(&self) -> &'static [&'static str] {
        &[
            "AUTONOMY.EGO_POSE_CONTINUITY",
            "AUTONOMY.EGO_POSE_NON_FINITE",
            "AUTONOMY.EGO_POSE_UNMEASURED",
        ]
    }
    fn abstention_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.EGO_POSE_UNMEASURED"]
    }
    fn title(&self) -> &'static str {
        "Ego-pose continuity"
    }
    fn category(&self) -> Category {
        Category::Autonomy
    }
    fn default_severity(&self) -> Severity {
        Severity::Error
    }
    fn scope(&self) -> Scope {
        Scope::Episode
    }
    fn version(&self) -> &'static str {
        "1"
    }
    fn run(&self, dataset: &Dataset) -> Vec<Finding> {
        self.run_with(dataset, true)
    }
    fn run_in(&self, dataset: &Dataset, context: &CheckContext) -> Vec<Finding> {
        self.run_with(dataset, context.frames_read)
    }
}

impl EgoPoseContinuity {
    /// `frames_read` is false under a metadata-only ingest, where a trajectory legitimately carries
    /// no poses *by request*. The measurement cannot run then either, but the reason is the request
    /// rather than the recording, and `COVERAGE.*` already states what such a run did not read.
    fn run_with(&self, dataset: &Dataset, frames_read: bool) -> Vec<Finding> {
        const NS_PER_S: f64 = 1_000_000_000.0;
        let mut findings = Vec::new();
        for ep in &dataset.episodes {
            let Some(poses) = &ep.ego_poses else {
                continue;
            };
            if poses.len() < 2 {
                if frames_read {
                    findings.push(self.unmeasured(ep.index, poses.len(), 0));
                }
                continue;
            }
            let mut breaks = 0u64;
            let mut worst_speed = 0.0f64;
            let mut worst_ts = 0i64;
            let mut non_finite = 0u64;
            // Steps this check could actually subtract. A trajectory whose timestamps never advance
            // yields none, and then every rule below is silent about a trajectory nobody measured.
            let mut measured = 0u64;
            // The trajectory's own cadence: the median interval between poses that advanced. A
            // recorder under load drains its queue in bursts and logs poses sampled tens of
            // milliseconds apart within a fraction of one, and dividing a 20 cm step by that
            // fraction reads a shuttle bus at 4 m/s as one moving at 1,700 m/s. A pose stream cannot
            // be sampled faster than its own cadence, so no step is timed shorter than it; a jump at
            // the stream's own rate measures exactly as before.
            let cadence = {
                let mut steps: Vec<i64> = poses
                    .windows(2)
                    .map(|p| p[1].ts.saturating_sub(p[0].ts))
                    .filter(|&d| d > 0)
                    .collect();
                steps.sort_unstable();
                steps.get(steps.len() / 2).copied().unwrap_or(0) as f64 / NS_PER_S
            };
            for pair in poses.windows(2) {
                let (a, b) = (&pair[0], &pair[1]);
                let dt = b.ts.saturating_sub(a.ts) as f64 / NS_PER_S;
                if dt <= 0.0 {
                    // Non-increasing pose timestamps are a monotonicity fault, not this check's.
                    continue;
                }
                let dt = dt.max(cadence);
                let dx = b.pose.translation[0] - a.pose.translation[0];
                let dy = b.pose.translation[1] - a.pose.translation[1];
                let dz = b.pose.translation[2] - a.pose.translation[2];
                let dist = (dx * dx + dy * dy + dz * dz).sqrt();
                let speed = dist / dt;
                // A non-finite coordinate makes `dist` NaN, and `NaN > max` is false — so the pair
                // was neither flagged nor mentioned, and it poisons *both* pairs it touches. A
                // trajectory reading (0, NaN, 10000) over two seconds hid a genuine 10 km/s teleport
                // and certified clean. Counted and reported instead: this check cannot measure a
                // trajectory it cannot subtract, and saying nothing is the one answer it must not
                // give.
                if !speed.is_finite() {
                    non_finite += 1;
                    continue;
                }
                measured += 1;
                if speed > self.max_speed_mps {
                    breaks += 1;
                    if speed > worst_speed {
                        worst_speed = speed;
                        worst_ts = b.ts;
                    }
                }
            }
            // Nothing subtractable. `non_finite` covers the trajectory whose coordinates broke —
            // that is its own error — so this is the other way to measure nothing: timestamps that
            // never advance, which leave the continuity rule with no step to judge.
            if measured == 0 && non_finite == 0 && frames_read {
                findings.push(self.unmeasured(ep.index, poses.len(), poses.len() as u64 - 1));
            }
            if non_finite > 0 {
                findings.push(
                    Finding::new(
                        self.id(),
                        Category::Autonomy,
                        Severity::Error,
                        Location::Episode { episode: ep.index },
                        "AUTONOMY.EGO_POSE_NON_FINITE",
                        format!(
                            "episode {}: {non_finite} ego-trajectory step(s) have a non-finite position, so the distance travelled over them cannot be computed — the trajectory's continuity is unverifiable across those steps, not verified",
                            ep.index
                        ),
                    )
                    .with_risk(
                        "A NaN or infinite pose breaks every geometric use of the trajectory, and it hides the discontinuities on either side of it: the comparison that would catch a teleport silently evaluates to false against a NaN.",
                    )
                    .with_remedy(
                        "Find where the localization output went non-finite and drop or repair those poses before training on the segment.",
                    ),
                );
            }
            if breaks > 0 {
                findings.push(
                    Finding::new(
                        self.id(),
                        Category::Autonomy,
                        Severity::Error,
                        Location::Episode { episode: ep.index },
                        "AUTONOMY.EGO_POSE_CONTINUITY",
                        format!(
                            "episode {}: ego trajectory has {breaks} discontinuit{} — the worst \
                             implies {worst_speed:.0} m/s at ts {worst_ts} (max plausible {:.0} m/s)",
                            ep.index,
                            if breaks == 1 { "y" } else { "ies" },
                            self.max_speed_mps,
                        ),
                    )
                    .with_risk(
                        "A jump in the ego pose teleports the vehicle frame: every sensor observation \
                         after it is registered against the wrong world pose, so fused maps and any \
                         world model trained on them are geometrically inconsistent.",
                    )
                    .with_remedy(
                        "Inspect the localization/GNSS source for resets or glitches; drop or re-solve \
                         the affected segment, or split the log where it was stitched.",
                    ),
                );
            }
        }
        findings
    }
    /// The one thing this check must not do is stay silent about a trajectory it never measured.
    ///
    /// `world-model-ready` judges "ego trajectory continuous (no step above 100 m/s implied speed)"
    /// on this check, and a criterion passes when its check ran and found nothing — so a trajectory
    /// of one pose, or one whose timestamps never advance, certified as continuous on a comparison
    /// that never happened.
    fn unmeasured(&self, episode: u64, poses: usize, steps: u64) -> Finding {
        Finding::new(
            self.id(),
            Category::Autonomy,
            Severity::Info,
            Location::Episode { episode },
            "AUTONOMY.EGO_POSE_UNMEASURED",
            format!(
                "episode {episode}: the ego trajectory carries {poses} pose(s) and {steps} \
                 measurable step(s), so its continuity was never judged"
            ),
        )
        .with_risk(
            "Nothing in this run says whether the vehicle's trajectory is continuous. A clean \
             result here is the absence of a measurement, not evidence that the localization held \
             together — and `world-model-ready` judges that criterion on this check.",
        )
        .with_remedy(
            "Check whether the localization output stopped after its first pose, or whether every \
             pose carries the same timestamp; a trajectory with no advancing step cannot be checked \
             for discontinuity.",
        )
    }
}

/// The number of connected components in the coordinate-frame graph induced by `transforms` (each
/// transform is an undirected edge between its parent and child frame). One component means every
/// frame can be related to every other; more than one means the tree is split and sensors in different
/// components cannot be spatially related.
fn tf_component_count(transforms: &[Transform]) -> usize {
    // Adjacency over frame names.
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut frames: BTreeSet<&str> = BTreeSet::new();
    for t in transforms {
        adj.entry(&t.parent_frame).or_default().push(&t.child_frame);
        adj.entry(&t.child_frame).or_default().push(&t.parent_frame);
        frames.insert(&t.parent_frame);
        frames.insert(&t.child_frame);
    }
    let mut seen: HashSet<&str> = HashSet::new();
    let mut components = 0;
    for &start in &frames {
        if !seen.insert(start) {
            continue;
        }
        components += 1;
        // BFS the component.
        let mut stack = vec![start];
        while let Some(f) = stack.pop() {
            if let Some(neighbors) = adj.get(f) {
                for &n in neighbors {
                    if seen.insert(n) {
                        stack.push(n);
                    }
                }
            }
        }
    }
    components
}

/// **Rig calibration completeness (design A2, the missing-calibration checks).** Spatial fusion — the
/// whole point of a multi-sensor rig — needs the extrinsic transform (TF) tree relating the sensors
/// and camera intrinsics to project into the image. This is the principle-respecting form of the
/// LiDAR-camera reprojection check: Veridex never decodes the bulk point/pixel payload, so it cannot
/// reproject actual points, but it *can* verify the calibration needed to is present and coherent. On
/// a rig with spatial sensors (point-cloud or camera) it flags: no transform tree at all; a transform
/// tree split into disconnected components (sensors that can't be related); or cameras with no
/// intrinsics. Each is a distinct reason the rig cannot be spatially fused.
pub struct CalibrationCompleteness;

impl Check for CalibrationCompleteness {
    fn id(&self) -> &'static str {
        "autonomy.calibration-completeness"
    }
    fn finding_codes(&self) -> &'static [&'static str] {
        &[
            "AUTONOMY.CALIBRATION_INCOMPLETE",
            "AUTONOMY.CALIBRATION_IMPLAUSIBLE",
            "AUTONOMY.CALIBRATION_AMBIGUOUS",
            "AUTONOMY.CALIBRATION_UNCHECKED",
            "AUTONOMY.CALIBRATION_RESOLUTION",
        ]
    }
    fn abstention_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.CALIBRATION_UNCHECKED"]
    }
    fn title(&self) -> &'static str {
        "Rig calibration completeness"
    }
    fn category(&self) -> Category {
        Category::Autonomy
    }
    fn default_severity(&self) -> Severity {
        Severity::Warning
    }
    fn scope(&self) -> Scope {
        Scope::Episode
    }
    fn version(&self) -> &'static str {
        "1"
    }
    fn run(&self, dataset: &Dataset) -> Vec<Finding> {
        let mut findings = Vec::new();
        // The transform tree is dataset-level, and so is everything derived from it. Reading it
        // inside the episode loop made the work the product of the episode count and the tree size
        // — both numbers the input file chooses — for an answer that is the same on every episode.
        let transforms = dataset
            .calibration
            .as_ref()
            .map(|c| c.transforms.as_slice())
            .unwrap_or(&[]);
        let intrinsics_empty = dataset
            .calibration
            .as_ref()
            .map(|c| c.intrinsics.is_empty())
            .unwrap_or(true);
        let intrinsics_count = dataset
            .calibration
            .as_ref()
            .map(|c| c.intrinsics.len())
            .unwrap_or(0);
        // Computed once, and only when it can be needed: the walk is over the whole tree.
        let tree_frames: HashSet<&str> = transforms
            .iter()
            .flat_map(|t| [t.parent_frame.as_str(), t.child_frame.as_str()])
            .collect();
        let mut components: Option<usize> = None;
        let flag = |episode: u64, msg: String| {
            Finding::new(
                "autonomy.calibration-completeness",
                Category::Autonomy,
                Severity::Warning,
                Location::Episode { episode },
                "AUTONOMY.CALIBRATION_INCOMPLETE",
                msg,
            )
            .with_risk(
                "Without the extrinsic transform tree and camera intrinsics, sensor observations \
                 cannot be projected into a common frame: LiDAR-camera fusion and any world model \
                 built on it are geometrically undefined.",
            )
            .with_remedy(
                "Record the full static TF tree relating every sensor frame, and a CameraInfo \
                 (intrinsics) for each camera, in the log.",
            )
        };
        // The same shape, for calibration that is present and cannot be used. Error, not warning: a
        // focal length of zero is not a judgment call, it is arithmetic with no answer.
        let unusable = |msg: String| {
            Finding::new(
                "autonomy.calibration-completeness",
                Category::Autonomy,
                Severity::Error,
                Location::Dataset,
                "AUTONOMY.CALIBRATION_IMPLAUSIBLE",
                msg,
            )
            .with_risk(
                "Calibration that is present but arithmetically impossible is worse than \
                 calibration that is absent: every presence check passes, so the rig certifies as \
                 fusable while every projection built on it is undefined. It is what an \
                 uncalibrated driver publishes by default.",
            )
            .with_remedy(
                "Calibrate the camera and re-record, or re-publish the `CameraInfo` and static \
                 transforms from the calibration file the rig actually uses.",
            )
        };
        // And for calibration that is present, well-formed edge by edge, and not a tree. Error for
        // the same reason: which of two chains places the sensor is not a judgment call, it is a
        // question the log does not answer.
        let ambiguous = |msg: String| {
            Finding::new(
                "autonomy.calibration-completeness",
                Category::Autonomy,
                Severity::Error,
                Location::Dataset,
                "AUTONOMY.CALIBRATION_AMBIGUOUS",
                msg,
            )
            .with_risk(
                "Every consumer resolves the sensor's pose through whichever chain it happens to \
                 walk, so two tools fusing the same log place the same sensor differently and \
                 neither is flagged. The tree is connected and every edge is individually valid, \
                 which is why the completeness and per-sensor frame checks pass on it.",
            )
            .with_remedy(
                "Publish exactly one parent per frame: remove the duplicate broadcaster, or \
                 re-parent the sensor under the mount it is actually measured against. For a \
                 cycle, drop the edge that closes the loop so the tree has a single root.",
            )
        };
        for ep in &dataset.episodes {
            if !is_rig_episode(ep) {
                continue;
            }
            let has_cloud = ep
                .streams
                .iter()
                .any(|s| s.modality == Modality::PointCloud);
            let has_camera = ep.streams.iter().any(|s| s.modality == Modality::Video);
            if !has_cloud && !has_camera {
                continue; // no spatial sensors that need extrinsics/intrinsics
            }

            if transforms.is_empty() {
                findings.push(flag(
                    ep.index,
                    format!(
                        "episode {}: the rig has spatial sensors but no transform (TF) tree — the \
                         extrinsics relating the sensors are unknown, so they cannot be fused",
                        ep.index
                    ),
                ));
            } else if !break_is_localizable(ep, &tree_frames) {
                // Deferred to `autonomy.sensor-frame-resolution` only when that check can actually
                // name the stranded sensors — which is what a reader acts on. When it cannot (a
                // sensor that declares no frame, or no camera to anchor connectivity against), this
                // episode-level report is the only warning that exists, so it stays.
                let components = *components.get_or_insert_with(|| tf_component_count(transforms));
                if components > 1 {
                    findings.push(flag(
                        ep.index,
                        format!(
                            "episode {}: the transform tree is disconnected ({components} separate \
                             components) — sensors in different components cannot be spatially related",
                            ep.index
                        ),
                    ));
                }
            }

            if has_camera && intrinsics_empty {
                findings.push(flag(
                    ep.index,
                    format!(
                        "episode {}: the rig has camera(s) but no camera intrinsics (CameraInfo) — \
                         projecting points into the image is undefined",
                        ep.index
                    ),
                ));
            } else if let Some(cameras) = distinct_cameras(ep) {
                // Present for *one* camera is not present for the rig. The rule above asks only
                // whether the intrinsics list is empty, so a six-camera surround rig that published
                // a single `CameraInfo` — one driver configured, five not — satisfied it, and the
                // `world-model-ready` calibration criterion reported green over five cameras
                // nothing can project into.
                //
                // Counted, not name-matched: a `CameraInfo` names its own topic
                // (`/camera_front/camera_info`), never the image stream it calibrates, so pairing
                // them means guessing at the ROS namespace convention and accusing whichever camera
                // the guess missed. Arithmetic cannot make that mistake — n cameras and fewer than
                // n intrinsics means at least one camera has none, whichever it is.
                if cameras > intrinsics_count {
                    findings.push(flag(
                        ep.index,
                        format!(
                            "episode {}: the rig carries {cameras} camera(s) but only \
                             {intrinsics_count} set(s) of camera intrinsics (CameraInfo) — at least \
                             {} camera cannot be projected into",
                            ep.index,
                            cameras - intrinsics_count
                        ),
                    ));
                }
            }
        }

        // The calibration is dataset-level, so what is wrong *with* it is one defect however many
        // episodes the rig recorded — unlike the two rules above, which genuinely ask a per-episode
        // question (does this episode carry spatial sensors, does its tree localize its own
        // streams). Emitted once, at dataset scope, for the same reason
        // `autonomy.sensor-frame-resolution` claims each stream once: a 200-episode drive log
        // otherwise buries the one actionable line under 200 copies of it, and inflates every
        // rollup that counts findings by episode.
        //
        // Only when the dataset has a rig at all — a manipulation dataset's calibration is not this
        // check's business, and reading it here would report on a dataset the rest of the check
        // never entered.
        if dataset.episodes.iter().any(is_rig_episode) {
            // Present is not the same as usable. An uncalibrated ROS camera driver publishes a
            // `CameraInfo` of all zeros, which satisfies every presence test above while making the
            // projection it exists for undefined — and the rig then certifies as world-model-ready
            // on a camera with no focal length. Only impossibilities are judged, never
            // implausibility: a focal length must be positive and finite, a principal point
            // non-negative and finite, a rotation quaternion an actual rotation.
            for reason in unusable_calibration(dataset) {
                findings.push(unusable(reason));
            }
            // Connected is not the same as unique. Both rules above — and the per-sensor frame
            // resolution that succeeds this check — walk the frame graph undirected, so a tree in
            // which some frame has two parents, or which closes into a loop, satisfies every one of
            // them while the transform between two sensors has more than one answer.
            for reason in ambiguous_calibration(dataset) {
                findings.push(ambiguous(reason));
            }
            // Present, coherent, unambiguous — and computed for a different image than the one
            // recorded, which no rule above can see: the tree is fine and the numbers are finite.
            for reason in calibration_resolution_mismatch(dataset) {
                findings.push(
                    Finding::new(
                        "autonomy.calibration-completeness",
                        Category::Autonomy,
                        Severity::Error,
                        Location::Dataset,
                        "AUTONOMY.CALIBRATION_RESOLUTION",
                        reason,
                    )
                    .with_risk(
                        "Every projection between this camera and the rest of the rig is wrong by \
                         the ratio between the two image sizes. Nothing else reports it: the \
                         transform tree is connected, the intrinsics are finite, and the principal \
                         point can sit well inside the image the calibration declares while being \
                         wrong for the image recorded.",
                    )
                    .with_remedy(
                        "Re-calibrate at the resolution the rig records, or scale the intrinsics to \
                         it — `fx`, `fy`, `cx` and `cy` all scale with the image. Recording at a \
                         different size than the calibration was computed for is not something a \
                         consumer can correct after the fact without knowing which was intended.",
                    ),
                );
            }
        } else if let Some(note) = calibration_unjudged(dataset) {
            findings.push(note);
        }
        findings
    }
    /// Abstains entirely under a metadata-only ingest.
    ///
    /// This check concludes from the *absence* of a transform tree and camera intrinsics — and on a
    /// rig log both are decoded from message bodies, which a metadata-only run does not open. So it
    /// read the absence it created itself and reported a fully calibrated bag as having "no
    /// transform (TF) tree", twice, at warning severity. A check that fires on what a run declined
    /// to look at is measuring the request, not the data.
    ///
    /// Unlike the frame-based checks this is not visible from the CDM alone: a metadata-only rig and
    /// a genuinely uncalibrated one carry an identical `None` calibration, which is exactly why the
    /// ingest's own answer has to be the one consulted. The coverage is disclosed by
    /// `COVERAGE.METADATA_ONLY`, so the silence here is not the reader's only signal.
    fn run_in(&self, dataset: &Dataset, context: &CheckContext) -> Vec<Finding> {
        if !context.frames_read {
            return Vec::new();
        }
        self.run(dataset)
    }
}

/// The sensors whose observations are placed in space, and so must resolve through the transform
/// tree: the perception sensors plus the inertial/positioning units that carry a mount pose.
///
/// Deliberately excludes `CanSignal` and `EgoPose`. A bus signal (vehicle speed, steering angle) is a
/// scalar, never projected into an image; and an ego-pose stream's frame (`odom`, `map`) is joined to
/// the body dynamically, not by the static TF tree — demanding a static chain from either would be a
/// threshold meaningful for spatial sensors applied to everything, which is how a check starts
/// flagging honest data.
fn is_spatial_sensor(modality: Modality) -> bool {
    matches!(
        modality,
        Modality::PointCloud | Modality::Video | Modality::Imu | Modality::Gnss
    )
}

/// Whether [`SensorFrameResolution`] can localize a transform-tree break in this episode — the only
/// condition under which [`CalibrationCompleteness`] may stay silent about a disconnected tree.
///
/// The successor speaks about a stream **only if that stream declares a frame**, and its connectivity
/// half needs a camera whose frame the tree knows. So suppression is sound only when both hold for the
/// whole episode: a camera anchors the connectivity question, and every spatial sensor declares a
/// frame. Miss either and the stranded sensor may be one the successor never mentions — leaving the
/// break reported by neither check, which is worse than reporting it twice.
fn break_is_localizable(ep: &Episode, known: &HashSet<&str>) -> bool {
    let camera_anchors_the_question = ep
        .streams
        .iter()
        .filter(|s| s.modality == Modality::Video)
        .any(|s| s.frame_id.as_deref().is_some_and(|f| known.contains(f)));
    camera_anchors_the_question
        && ep
            .streams
            .iter()
            .filter(|s| is_spatial_sensor(s.modality))
            .all(|s| s.frame_id.is_some())
}

/// **Per-sensor calibration resolution (design A2, the LiDAR-camera miscalibration class).**
///
/// [`CalibrationCompleteness`] asks whether a rig has a transform tree at all. This asks the question
/// that actually decides whether a fusion pipeline works: for *this* sensor, does a transform chain
/// exist from the frame it stamps its data with to the camera it is meant to be fused against?
///
/// Two ways that fails, and neither is visible from counting the tree's components:
///
/// - **The sensor's frame is not in the tree.** A rig can carry a perfectly connected TF tree that was
///   recorded for `lidar_top` while the LiDAR stamps `lidar_top_v2`. Every geometric operation
///   involving that sensor silently has no transform, and nothing about the tree itself looks wrong.
/// - **The sensor's frame is in the tree but not connected to the camera.** The extrinsics exist for
///   part of the rig and the chain to the image frame is missing, so points cannot be projected.
///
/// Veridex never decodes point coordinates or pixels, so it does not compute a reprojection *error* —
/// it verifies that the reprojection is defined at all. A sensor that declares no frame abstains
/// (nothing was claimed), and a rig with no transform tree abstains too: that is
/// `AUTONOMY.CALIBRATION_INCOMPLETE`, already reported once.
pub struct SensorFrameResolution;

impl Check for SensorFrameResolution {
    fn id(&self) -> &'static str {
        "autonomy.sensor-frame-resolution"
    }
    fn finding_codes(&self) -> &'static [&'static str] {
        &[
            "AUTONOMY.SENSOR_FRAME_UNDECLARED",
            "AUTONOMY.SENSOR_FRAME_UNKNOWN",
            "AUTONOMY.SENSOR_FRAME_UNRELATED",
            "AUTONOMY.CAMERA_FRAME_UNRELATED",
            "AUTONOMY.EGO_FRAME_UNKNOWN",
            "AUTONOMY.SENSOR_FRAME_UNCHECKED",
        ]
    }

    fn abstention_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.SENSOR_FRAME_UNCHECKED"]
    }
    fn title(&self) -> &'static str {
        "Sensor frame resolves through the rig calibration"
    }
    fn category(&self) -> Category {
        Category::Autonomy
    }
    fn default_severity(&self) -> Severity {
        Severity::Error
    }
    fn scope(&self) -> Scope {
        Scope::Stream
    }
    fn version(&self) -> &'static str {
        "1"
    }
    fn run(&self, dataset: &Dataset) -> Vec<Finding> {
        let transforms = dataset
            .calibration
            .as_ref()
            .map(|c| c.transforms.as_slice())
            .unwrap_or(&[]);
        if transforms.is_empty() {
            // No tree at all is one defect, and `autonomy.calibration-completeness` reports it —
            // this check must not accuse the rig a second time for the same missing document.
            //
            // But returning nothing was not the same as saying nothing: a criterion is judged by its
            // own check's findings, so `world-model-ready` signed "✓ every sensor's own frame
            // resolves through the tree to a camera" beside the failing calibration criterion, over
            // a rig with no tree to resolve through. `ready` was already false from the other
            // criterion, so nothing was certified that should not have been — but the sentence was
            // untrue about the run, and a reader deciding what to fix was told the spatial wiring
            // was sound. So: abstain out loud, which is a statement about this check rather than a
            // second accusation about the data.
            // ...and only for a rig. This check's *faults* are per stream and self-limiting — a
            // dataset with no sensors declaring frames produces none — but an abstention is
            // dataset-scoped and fires on the absence of a tree, which almost nothing outside an
            // autonomy rig carries. Ungated, it told every LeRobot arm recording and every
            // ordinary MCAP file that it "declares no transform tree", which is true and not a
            // gap in anything they were being measured for.
            if !dataset.episodes.iter().any(is_rig_episode) {
                return Vec::new();
            }
            return vec![Finding::new(
                self.id(),
                Category::Autonomy,
                Severity::Info,
                Location::Dataset,
                "AUTONOMY.SENSOR_FRAME_UNCHECKED",
                "the dataset declares no transform tree, so no sensor's frame could be resolved \
                 through one"
                    .to_string(),
            )
            .with_risk(
                "Nothing in this run can tell you where these sensors sit relative to one another. \
                 A clean frame-resolution result here is the absence of a check, not evidence that \
                 the rig can be spatially fused.",
            )
            .with_remedy(
                "Record the rig's transform tree alongside the data (a `/tf_static` topic, or the \
                 calibration document the recorder was configured with). The missing tree itself is \
                 reported by `autonomy.calibration-completeness`.",
            )];
        }

        // Every frame the tree names. Built once for the whole dataset: it depends only on the
        // dataset-level calibration, and the per-sensor question below is membership in it.
        let tree_frames: HashSet<&str> = transforms
            .iter()
            .flat_map(|t| [t.parent_frame.as_str(), t.child_frame.as_str()])
            .collect();

        let mut findings = Vec::new();
        // The calibration is dataset-level and stream names repeat in every episode, so the same
        // mis-stamped sensor is the same single defect however many episodes it appears in. Claim each
        // (stream, code) once — a 200-episode drive log would otherwise bury the one actionable line
        // under 200 copies of it. Same reason `statistical.rs` dedupes its dataset-level stats checks.
        let mut reported: BTreeSet<(&str, &'static str)> = BTreeSet::new();
        // The ego trajectory's own frame is a separate question from the sensors' — and the one the
        // per-sensor rule below deliberately does not ask. An ego-pose stream's `frame_id` is the
        // *reference* frame (`odom`, `map`), joined to the body dynamically rather than by the
        // static tree, which is why it is excluded from `is_spatial_sensor`. The body frame the
        // trajectory is *of* is the static question: it is what every sensor's extrinsics hang off,
        // so a trajectory tracking a frame the tree never names cannot be related to a single sensor
        // observation. A rig that publishes odometry for `base_footprint` while its tree roots at
        // `base_link` is exactly that, and every other frame check passes on it.
        //
        // Once per episode, because the trajectory is per-episode. Silent when the source names no
        // body frame — a trajectory that does not say what it is of is not a trajectory of the wrong
        // thing.
        let mut ego_reported: BTreeSet<&str> = BTreeSet::new();
        for ep in &dataset.episodes {
            if !is_rig_episode(ep) {
                continue;
            }
            if let Some(frame) = ep.ego_frame.as_deref() {
                if !tree_frames.contains(frame) && ego_reported.insert(frame) {
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Error,
                            Location::Episode { episode: ep.index },
                            "AUTONOMY.EGO_FRAME_UNKNOWN",
                            format!(
                                "episode {}: the ego trajectory is recorded for frame `{frame}`, \
                                 which the transform (TF) tree never names — the vehicle the \
                                 trajectory tracks is not the one the sensors are mounted on, as \
                                 far as the calibration says",
                                ep.index
                            ),
                        )
                        .with_risk(
                            "Every sensor's extrinsics hang off the body frame, so a trajectory \
                             expressed for a frame outside the tree cannot place a single \
                             observation along the drive. Nothing else reports it: the tree is \
                             well-formed, every sensor resolves through it, and the trajectory \
                             itself is continuous.",
                        )
                        .with_remedy(
                            "Publish the static transform joining the odometry's `child_frame_id` \
                             to the rig's root (commonly `base_footprint` → `base_link`), or \
                             re-record the odometry against the frame the tree already uses.",
                        ),
                    );
                }
            }

            // The camera frames the other sensors have to reach. Only cameras that name a frame the
            // tree knows can serve as a reference; without one there is nothing to measure against and
            // the connectivity half abstains.
            // A set, and deduplicated: a rig routinely publishes one camera on several topics
            // (`image_raw` beside `compressed`), and the frame is tested per spatial sensor below.
            // A `Vec` made that test a scan of every camera per sensor — the product of two counts
            // an input file chooses, since nothing caps how many channels a bag may declare and a
            // log of 50k image topics beside 50k point-cloud topics is a legal one.
            let camera_frames: BTreeSet<&str> = ep
                .streams
                .iter()
                .filter(|s| s.modality == Modality::Video)
                .filter_map(|s| s.frame_id.as_deref())
                .collect();
            // One multi-source walk, not one walk per camera. `tf_reachable_from` visits the whole
            // component each time it is called, so calling it per camera re-walked the same tree
            // once for every camera on the rig.
            let reachable_from_a_camera: HashSet<&str> =
                tf_reachable_from_any(transforms, &camera_frames);

            // The question above is answered from *any* camera, which is what the per-sensor rule
            // wants: a sensor that reaches one camera can be projected into it. On a multi-camera
            // rig that leaves a gap the rule cannot see. If the cameras themselves sit in different
            // components of the tree — two sensor pods, and only one of them wired to the body,
            // which is what a rig whose second pod's extrinsics were never recorded looks like —
            // then every sensor reaches the camera in *its* component and the rig passes, while
            // nothing on it can be projected into the other camera at all. Every image that camera
            // recorded is unusable for fusion, and not one rule said so.
            //
            // Asked once per episode over the camera frames alone: they are all in one component or
            // they are not, and the sensors' own reachability is the loop below.
            // Only cameras the tree names: one it never mentions has no extrinsics at all, which the
            // unknown-frame rule below reports per stream. Joining it would make the anchor a frame
            // with no component, and the anchor then listed itself among the cameras nothing joins
            // it to.
            let placed_cameras: BTreeSet<&str> = camera_frames
                .iter()
                .copied()
                .filter(|f| tree_frames.contains(f))
                .collect();
            if placed_cameras.len() > 1 {
                let first = placed_cameras
                    .iter()
                    .copied()
                    .take(1)
                    .collect::<BTreeSet<_>>();
                let anchor_component = tf_reachable_from_any(transforms, &first);
                let stranded: Vec<&str> = placed_cameras
                    .iter()
                    .copied()
                    .filter(|f| !anchor_component.contains(f))
                    .collect();
                if !stranded.is_empty() && reported.insert(("", "AUTONOMY.CAMERA_FRAME_UNRELATED"))
                {
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Error,
                            Location::Episode { episode: ep.index },
                            "AUTONOMY.CAMERA_FRAME_UNRELATED",
                            format!(
                                "episode {}: the rig's cameras are in more than one disconnected \
                                 part of the transform tree — no chain joins {} to {}, so no sensor \
                                 can be projected into both",
                                ep.index,
                                stranded.join(", "),
                                first.iter().copied().collect::<Vec<_>>().join(", "),
                            ),
                        )
                        .with_risk(
                            "Every per-sensor result on this rig is satisfied by reaching *a* \
                             camera, so a sensor that reaches the camera in its own part of the tree \
                             passes — while nothing on the rig can be projected into the cameras in \
                             the other part. Their images are unusable for fusion, and every other \
                             frame rule reads the rig as resolved.",
                        )
                        .with_remedy(
                            "Record the transform that joins the two parts (the second pod's or \
                             mast's extrinsics to the body frame). Until it exists, treat the \
                             stranded cameras as uncalibrated rather than as part of this rig.",
                        ),
                    );
                }
            }

            for stream in &ep.streams {
                if !is_spatial_sensor(stream.modality) {
                    continue;
                }
                let Some(frame) = stream.frame_id.as_deref() else {
                    // The source declares no frame for a spatial sensor on a rig that *does* carry a
                    // transform tree. Skipping silently was the worst outcome available: the check
                    // then found nothing, the `world-model-ready` criterion it backs read as
                    // satisfied, and a certificate went out attesting "every sensor's own frame
                    // resolves through the tree to a camera" over a rig where not one sensor said
                    // which frame it was in. An unconfigured ROS driver publishing an empty
                    // `header.frame_id` produces exactly this — a well-formed tree beside sensors
                    // nothing in it describes.
                    //
                    // A warning rather than an error: the recording may be perfectly good for
                    // non-geometric use, and Veridex is not claiming the data is wrong. It is saying
                    // it cannot verify this sensor's calibration — which must not be readable as
                    // having verified it. The finding is what blocks readiness.
                    if !reported.insert((stream.name.as_str(), "AUTONOMY.SENSOR_FRAME_UNDECLARED"))
                    {
                        continue;
                    }
                    findings.push(
                        Finding::new(
                            "autonomy.sensor-frame-resolution",
                            Category::Autonomy,
                            Severity::Warning,
                            Location::Stream {
                                episode: ep.index,
                                stream: stream.name.clone(),
                            },
                            "AUTONOMY.SENSOR_FRAME_UNDECLARED",
                            format!(
                                "episode {}: stream `{}` declares no coordinate frame, so it cannot \
                                 be located in the rig's transform tree — its calibration is \
                                 unverifiable, not verified",
                                ep.index, stream.name
                            ),
                        )
                        .with_risk(
                            "Nothing connects this sensor's data to the rig's geometry, so fusion, \
                             projection, and any world model built on it are unfounded. The tree \
                             being well-formed makes the gap invisible: the calibration checks pass \
                             because there is nothing to contradict, not because anything was \
                             confirmed.",
                        )
                        .with_remedy(
                            "Configure the sensor's driver to stamp its `frame_id` (ROS \
                             `header.frame_id`), then re-record — or re-export the log with the \
                             frame each stream belongs to.",
                        ),
                    );
                    continue;
                };
                // Membership, not reachability. The result was only ever asked whether it was
                // empty — that is "does the tree mention this frame at all", which needs no walk —
                // while `tf_reachable_from` rebuilt the tree's whole adjacency map and traversed its
                // component, once for every spatial sensor on the rig. Both counts come from the
                // input file, so a bag declaring thousands of sensor topics paid their product.
                if !tree_frames.contains(frame) {
                    if !reported.insert((stream.name.as_str(), "AUTONOMY.SENSOR_FRAME_UNKNOWN")) {
                        continue;
                    }
                    findings.push(
                        Finding::new(
                            "autonomy.sensor-frame-resolution",
                            Category::Autonomy,
                            Severity::Error,
                            Location::Stream {
                                episode: ep.index,
                                stream: stream.name.clone(),
                            },
                            "AUTONOMY.SENSOR_FRAME_UNKNOWN",
                            format!(
                                "episode {}: stream `{}` stamps its data with frame `{frame}`, which \
                                 the rig's transform tree never mentions — this sensor has no \
                                 extrinsics",
                                ep.index, stream.name
                            ),
                        )
                        .with_risk(
                            "Every geometric use of this sensor — fusion, projection, occupancy, any \
                             world model built on the rig — silently has no transform for it. The \
                             calibration looks complete because the tree itself is well-formed; the \
                             sensor simply is not in it.",
                        )
                        .with_remedy(
                            "Reconcile the names: either publish the transform for the frame the \
                             sensor actually stamps, or fix the driver to stamp the frame the \
                             calibration was recorded for.",
                        ),
                    );
                    continue;
                }
                // The sensor is in the tree. Is it connected to a camera?
                if reachable_from_a_camera.is_empty() || camera_frames.contains(frame) {
                    continue; // no usable camera reference, or this stream is the camera
                }
                if !reachable_from_a_camera.contains(frame) {
                    if !reported.insert((stream.name.as_str(), "AUTONOMY.SENSOR_FRAME_UNRELATED")) {
                        continue;
                    }
                    findings.push(
                        Finding::new(
                            "autonomy.sensor-frame-resolution",
                            Category::Autonomy,
                            Severity::Error,
                            Location::Stream {
                                episode: ep.index,
                                stream: stream.name.clone(),
                            },
                            "AUTONOMY.SENSOR_FRAME_UNRELATED",
                            format!(
                                "episode {}: stream `{}` is in frame `{frame}`, but no chain of \
                                 transforms connects it to any camera frame ({}) — this sensor \
                                 cannot be projected into the image",
                                ep.index,
                                stream.name,
                                render_frame_list(&camera_frames)
                            ),
                        )
                        .with_risk(
                            "LiDAR-camera fusion for this sensor is geometrically undefined: the \
                             extrinsics exist for part of the rig and the chain to the image frame \
                             is missing, so anything that projects its observations is wrong rather \
                             than absent.",
                        )
                        .with_remedy(
                            "Publish the missing link joining this sensor's subtree to the camera's \
                             (typically sensor → base_link → camera), and re-record the calibration.",
                        ),
                    );
                }
            }
        }
        findings
    }

    /// Withholds the abstention under a metadata-only ingest.
    ///
    /// The transform tree is built from `TFMessage` bodies — no adapter reads one from a manifest —
    /// so a run that opened no body has no tree for any dataset, and the finding said "the dataset
    /// declares no transform tree" about datasets that declare one. That is not a softer claim than
    /// the others in this family; it is a false statement about the recording. The fault codes
    /// cannot fire without a tree anyway.
    fn run_in(&self, dataset: &Dataset, context: &CheckContext) -> Vec<Finding> {
        if !context.frames_read {
            return Vec::new();
        }
        self.run(dataset)
    }
}

/// **Image integrity (design A2).** A camera stream whose frames carried no pixels, or whose
/// resolution changed part-way through the recording.
///
/// The point-cloud story one modality over, and the modality a policy is usually trained on. A
/// driver that lost its sensor keeps publishing a perfectly-formed `sensor_msgs/msg/Image` at its
/// configured rate — right schema, right `frame_id`, monotonic timestamps, no jitter — and a
/// `width` of zero. The structural family sees frames, the temporal family sees a clean 30 Hz,
/// `autonomy.sensor-frame-resolution` places the camera in the tree, and the rig certifies as
/// world-model-ready on a camera that recorded nothing. `AUTONOMY.IMAGE_EMPTY` reports a stream on
/// which *every* frame was empty; `AUTONOMY.IMAGE_DROPPED` reports one where some were, which is the
/// camera cutting out rather than never starting.
///
/// `AUTONOMY.IMAGE_RESIZED` is the second fault: a stream whose frames do not all declare the same
/// size. Nothing else notices — the frames are well-formed at both sizes — and a policy with a fixed
/// input shape trains on whichever the loader happens to resample, so a resolution change part-way
/// through a recording is a silent distribution shift rather than an error anyone sees.
///
/// All three are drawn from the frames whose bodies *decoded*; how many did not is reported by
/// `autonomy.message-decode`, which is what says whether they describe the stream or a sample of it
/// that the recording chose.
///
/// Read from the messages' own `height`/`width`, never from the pixel blob — the size is stated in
/// the header, ahead of the bulk data. Silent for a camera stream that carries no per-message
/// dimensions *and* no container metadata either: a stream whose imagery was never measured is not
/// one that was measured and found empty.
pub struct ImageIntegrity;

impl Check for ImageIntegrity {
    fn id(&self) -> &'static str {
        "autonomy.image-integrity"
    }
    fn finding_codes(&self) -> &'static [&'static str] {
        &[
            "AUTONOMY.IMAGE_EMPTY",
            "AUTONOMY.IMAGE_DROPPED",
            "AUTONOMY.IMAGE_RESIZED",
            "AUTONOMY.IMAGE_UNMEASURED",
        ]
    }

    fn abstention_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.IMAGE_UNMEASURED"]
    }
    fn title(&self) -> &'static str {
        "Image integrity"
    }
    fn category(&self) -> Category {
        Category::Autonomy
    }
    fn default_severity(&self) -> Severity {
        Severity::Error
    }
    fn scope(&self) -> Scope {
        Scope::Stream
    }
    fn version(&self) -> &'static str {
        "1"
    }
    fn run(&self, dataset: &Dataset) -> Vec<Finding> {
        let mut findings = Vec::new();
        for ep in &dataset.episodes {
            for stream in &ep.streams {
                let Some(dims) = &stream.observed_image_dims else {
                    continue;
                };
                let at = || Location::Stream {
                    episode: ep.index,
                    stream: stream.name.clone(),
                };
                if dims.empty == dims.message_count {
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Error,
                            at(),
                            "AUTONOMY.IMAGE_EMPTY",
                            format!(
                                "episode {}: stream `{}` published {} camera frame(s) and every one \
                                 of them declared no pixels — the messages have the schema, the \
                                 rate and the coordinate frame of a working camera and none of its \
                                 image",
                                ep.index, stream.name, dims.message_count
                            ),
                        )
                        .with_risk(
                            "Nothing else reports this. The frames exist, the timestamps are \
                             monotonic and evenly spaced, the transform tree places the camera, \
                             and the stream grades clean — so a rig that recorded no imagery at \
                             all certifies as ready to build a world model from, and a policy \
                             trained on it learns from whatever the loader substitutes for the \
                             missing frames.",
                        )
                        .with_remedy(
                            "Check the camera and its driver for the recording (power, bandwidth, \
                             the driver's own diagnostics) and re-record; the segment holds no \
                             image data to recover.",
                        ),
                    );
                } else if dims.empty > 0 {
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Warning,
                            at(),
                            "AUTONOMY.IMAGE_DROPPED",
                            format!(
                                "episode {}: stream `{}` published {} empty camera frame(s) out of \
                                 {} — the camera cut out during the recording (the frames that \
                                 carried pixels were up to {}x{})",
                                ep.index,
                                stream.name,
                                dims.empty,
                                dims.message_count,
                                dims.max_width,
                                dims.max_height
                            ),
                        )
                        .with_risk(
                            "The gap is invisible to every timing check, because the empty frames \
                             keep the stream's rate and continuity intact. Anything fusing this the \
                             camera with the other sensors is missing its observations over a \
                             stretch of the recording while the timeline says it was present.",
                        )
                        .with_remedy(
                            "Find the dropout in the camera's diagnostics and either re-record or \
                             cut the affected span, rather than training over a stretch the camera \
                             did not see.",
                        ),
                    );
                }
                if dims.min_width != dims.max_width || dims.min_height != dims.max_height {
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Warning,
                            at(),
                            "AUTONOMY.IMAGE_RESIZED",
                            format!(
                                "episode {}: stream `{}` changed resolution during the recording — \
                                 its frames range from {}x{} to {}x{}",
                                ep.index,
                                stream.name,
                                dims.min_width,
                                dims.min_height,
                                dims.max_width,
                                dims.max_height
                            ),
                        )
                        .with_risk(
                            "Every frame is well-formed at both sizes, so nothing else notices. A \
                             policy with a fixed input shape trains on whichever size the loader \
                             resamples to, and the camera's intrinsics — calibrated at one \
                             resolution — are wrong for the other, so the same pixel projects to \
                             two different rays.",
                        )
                        .with_remedy(
                            "Pin the camera's resolution for the whole recording, or split the \
                             segments and re-calibrate each; do not resample across the change.",
                        ),
                    );
                }
            }
        }
        // A check that measured nothing must say so, or its silence reads as a pass. A camera stream
        // carrying no per-frame dimensions is one this check never asked its question about, and it
        // is indistinguishable in the report from one that was asked and came back clean. Named by
        // the *property* rather than by a list of formats, which goes stale the moment an adapter
        // reads more — and a stream whose container metadata *was* read (a video file's own header)
        // is excluded, because something did measure that imagery and the `video.*` family reports
        // on it.
        let unmeasured: Vec<&str> = {
            let mut names: std::collections::BTreeSet<&str> = Default::default();
            for ep in &dataset.episodes {
                for s in &ep.streams {
                    if s.modality == Modality::Video
                        && s.observed_image_dims.is_none()
                        && s.media.is_none()
                    {
                        names.insert(s.name.as_str());
                    }
                }
            }
            names.into_iter().collect()
        };
        if !unmeasured.is_empty() {
            let shown = unmeasured
                .iter()
                .take(4)
                .copied()
                .collect::<Vec<_>>()
                .join(", ");
            let listed = match unmeasured.len().saturating_sub(4) {
                0 => shown,
                rest => format!("{shown} and {rest} more"),
            };
            findings.push(
                Finding::new(
                    self.id(),
                    Category::Autonomy,
                    Severity::Info,
                    Location::Dataset,
                    "AUTONOMY.IMAGE_UNMEASURED",
                    format!(
                        "{} camera stream(s) carry neither per-frame image dimensions nor container \
                         metadata, so the image rules had nothing to measure on them ({listed})",
                        unmeasured.len()
                    ),
                )
                .with_risk(
                    "Nothing in this run can tell you whether these cameras recorded any pixels. A \
                     clean autonomy result here is the absence of a measurement, not evidence that \
                     the camera was working.",
                )
                .with_remedy(
                    "Treat the image result as unverified for these streams. The size is read from \
                     a frame's own header, so it is available wherever the messages themselves are \
                     decoded rather than only fingerprinted.",
                ),
            );
        }
        findings
    }

    /// Withholds the abstention under a metadata-only ingest.
    ///
    /// The three image codes are conclusions about sizes that were read, and a run that did not open
    /// the message bodies read none — so `AUTONOMY.IMAGE_UNMEASURED` would fire on every camera
    /// stream of every format, blaming the data for a silence the *request* caused.
    /// `COVERAGE.METADATA_ONLY` already states that. The other three codes cannot fire without
    /// dimensions anyway, so the whole check stands down rather than reporting half a question.
    fn run_in(&self, dataset: &Dataset, context: &CheckContext) -> Vec<Finding> {
        if !context.frames_read {
            return Vec::new();
        }
        self.run(dataset)
    }
}

/// **Point-cloud density (design A2).** A LiDAR or radar stream whose messages carried no points.
///
/// The one autonomy fault that every other check passes: a driver that lost its sensor keeps
/// publishing a perfectly-formed `PointCloud2` at its configured rate, with the right schema, the
/// right `frame_id`, monotonic timestamps and no jitter — and `width` of zero. The structural family
/// sees frames, the temporal family sees a clean 10 Hz, `autonomy.sensor-frame-resolution` places
/// the sensor in the tree, and the rig certifies as world-model-ready on a LiDAR that recorded
/// nothing. `AUTONOMY.POINT_CLOUD_EMPTY` reports a stream on which *every* message was empty;
/// `AUTONOMY.POINT_CLOUD_DROPPED` reports one where some were, which is the sensor cutting out
/// rather than never starting.
///
/// Both are drawn from the sweeps whose bodies *decoded*; how many did not is reported by
/// `autonomy.message-decode`, which is what says whether these two describe the stream or a sample
/// of it that the recording chose.
///
/// Read from the messages' own `height × width`, never from the point payload — the count is stated
/// in the header, ahead of the bulk blob. A planar scanner is graded the same way and by the same
/// rule: a `LaserScan`'s returns are its points, and the ones that measured something are those
/// inside the scanner's own `[range_min, range_max]`, which is how REP 117 says a driver reports
/// that nothing came back. Silent for a source that carries no point counts at all
/// (every non-ROS format, and a metadata-only run): a stream whose density was never measured is
/// not a stream that was measured and found empty.
pub struct PointCloudDensity;

impl Check for PointCloudDensity {
    fn id(&self) -> &'static str {
        "autonomy.point-cloud-density"
    }
    fn finding_codes(&self) -> &'static [&'static str] {
        &[
            "AUTONOMY.POINT_CLOUD_EMPTY",
            "AUTONOMY.POINT_CLOUD_DROPPED",
            "AUTONOMY.POINT_CLOUD_UNMEASURED",
        ]
    }

    fn abstention_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.POINT_CLOUD_UNMEASURED"]
    }
    fn title(&self) -> &'static str {
        "Point-cloud density"
    }
    fn category(&self) -> Category {
        Category::Autonomy
    }
    fn default_severity(&self) -> Severity {
        Severity::Error
    }
    fn scope(&self) -> Scope {
        Scope::Stream
    }
    fn version(&self) -> &'static str {
        "1"
    }
    fn run(&self, dataset: &Dataset) -> Vec<Finding> {
        let mut findings = Vec::new();
        for ep in &dataset.episodes {
            for stream in &ep.streams {
                let Some(counts) = &stream.observed_point_counts else {
                    continue;
                };
                let at = || Location::Stream {
                    episode: ep.index,
                    stream: stream.name.clone(),
                };
                if counts.empty == 0 {
                    continue;
                }
                if counts.empty == counts.message_count {
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Error,
                            at(),
                            "AUTONOMY.POINT_CLOUD_EMPTY",
                            format!(
                                "episode {}: stream `{}` published {} point cloud(s) and every one \
                                 of them was empty — the messages have the schema, the rate and \
                                 the coordinate frame of a working sensor and none of its data",
                                ep.index, stream.name, counts.message_count
                            ),
                        )
                        .with_risk(
                            "Nothing else reports this. The frames exist, the timestamps are \
                             monotonic and evenly spaced, the transform tree places the sensor, \
                             and the stream grades clean — so a rig that recorded no LiDAR at all \
                             certifies as ready to build a world model from.",
                        )
                        .with_remedy(
                            "Check the sensor and its driver for the recording (power, network, \
                             the driver's own diagnostics) and re-record; the segment holds no \
                             point data to recover.",
                        ),
                    );
                } else {
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Warning,
                            at(),
                            "AUTONOMY.POINT_CLOUD_DROPPED",
                            format!(
                                "episode {}: stream `{}` published {} empty point cloud(s) out of \
                                 {} — the sensor cut out during the recording (the fullest sweep \
                                 held {} points)",
                                ep.index,
                                stream.name,
                                counts.empty,
                                counts.message_count,
                                counts.max
                            ),
                        )
                        .with_risk(
                            "The gap is invisible to every timing check, because the empty \
                             messages keep the stream's rate and continuity intact. Anything \
                             fusing this sensor with the others is missing its observations over a \
                             stretch of the drive while the timeline says it was present.",
                        )
                        .with_remedy(
                            "Find the dropout in the sensor's diagnostics and either re-record or \
                             cut the affected span, rather than training over a stretch the sensor \
                             did not see.",
                        ),
                    );
                }
            }
        }
        // A check that measured nothing must say so, or its silence reads as a pass. A point-cloud
        // stream carrying no per-message count is one this check never asked its question about,
        // and it is indistinguishable in the report from one that was asked and came back clean —
        // which is the whole value of the result. Reported once for the dataset, and named by the
        // *property* rather than by a list of formats, which goes stale the moment an adapter reads
        // more.
        let unmeasured: Vec<&str> = {
            let mut names: std::collections::BTreeSet<&str> = Default::default();
            for ep in &dataset.episodes {
                for s in &ep.streams {
                    if s.modality == Modality::PointCloud && s.observed_point_counts.is_none() {
                        names.insert(s.name.as_str());
                    }
                }
            }
            names.into_iter().collect()
        };
        if !unmeasured.is_empty() {
            let shown = unmeasured
                .iter()
                .take(4)
                .copied()
                .collect::<Vec<_>>()
                .join(", ");
            let listed = match unmeasured.len().saturating_sub(4) {
                0 => shown,
                rest => format!("{shown} and {rest} more"),
            };
            findings.push(
                Finding::new(
                    self.id(),
                    Category::Autonomy,
                    Severity::Info,
                    Location::Dataset,
                    "AUTONOMY.POINT_CLOUD_UNMEASURED",
                    format!(
                        "{} point-cloud stream(s) carry no per-message point count, so the \
                         density rules had nothing to measure on them ({listed})",
                        unmeasured.len()
                    ),
                )
                .with_risk(
                    "Nothing in this run can tell you whether these sensors recorded any points. \
                     A clean autonomy result here is the absence of a measurement, not evidence \
                     that the LiDAR was working.",
                )
                .with_remedy(
                    "Treat the density result as unverified for these streams. The count is read \
                     from a cloud message's own header, so it is available wherever the messages \
                     themselves are decoded rather than only fingerprinted.",
                ),
            );
        }
        findings
    }

    /// Withholds the abstention under a metadata-only ingest.
    ///
    /// The two density codes are conclusions about counts that were read, and a run that did not
    /// open the message bodies read none — so `AUTONOMY.POINT_CLOUD_UNMEASURED` would fire on every
    /// point-cloud stream of every format, blaming the data for a silence the *request* caused.
    /// `COVERAGE.METADATA_ONLY` already states that. The other two codes cannot fire without counts
    /// anyway, so the whole check stands down rather than reporting half a question.
    fn run_in(&self, dataset: &Dataset, context: &CheckContext) -> Vec<Finding> {
        if !context.frames_read {
            return Vec::new();
        }
        self.run(dataset)
    }
}

/// **Point-cloud record layout.** Whether a cloud's points can be read at all.
///
/// A `PointCloud2` is a flat byte blob plus a declared record layout: the `fields` list is the only
/// thing that says where in each point the coordinates sit and how wide they are. Veridex has
/// recorded that layout in the CDM since the first autonomy slice — it is in
/// [`Stream::point_fields`](crate::cdm::Stream::point_fields) and in the content hash — and no check
/// read it, so every way a layout can be wrong passed.
///
/// All three faults below leave a stream that is healthy by every other measure: the sweeps arrive
/// on the sensor's cadence, each one carries points, the bodies decode, the transform tree places
/// the sensor, and the rig certifies as world-model-ready on a cloud no loader can turn into
/// geometry.
///
/// - `AUTONOMY.POINT_CLOUD_NO_GEOMETRY` — the record does not carry all of `x`, `y` and `z`. Every
///   consumer resolves the coordinates by those exact names (`pcl::fromROSMsg`, `ros_numpy`,
///   `open3d`), so a record naming them `X`, `Y`, `Z` or carrying only `intensity` has no geometry
///   to read, however many points it holds. The finding names the case-variant spelling where it is
///   the cause, because that is a republish rather than a re-record.
/// - `AUTONOMY.POINT_CLOUD_FIELD_UNTYPED` — a field whose `datatype` is outside the eight
///   `PointField` types. One such field makes the whole record unreadable rather than one column of
///   it: every field's extent is computed from a datatype width, so a width nothing can compute
///   leaves the stride unverifiable.
/// - `AUTONOMY.POINT_CLOUD_DUPLICATE_FIELD` — one name twice in one record. A consumer resolving a
///   field by name takes one of the two and cannot reach the other, and which one it takes is
///   implementation-defined, so two tools reading the same cloud can read different columns and
///   neither reports anything.
///
/// Silent for a stream that declares no per-point record, which is not the same as one that
/// declares a bad record: a planar scanner (`LaserScan`) has no per-point layout by design, and a
/// format that fingerprints bodies without decoding them records none. The layout question exists
/// only where a layout does, so this check raises no abstention — `AUTONOMY.POINT_CLOUD_UNMEASURED`
/// is what reports a cloud stream whose bodies this run did not read.
pub struct PointCloudLayout;

/// The three coordinate fields every point-cloud consumer resolves by name.
const GEOMETRY_FIELDS: [&str; 3] = ["x", "y", "z"];

/// `["x"]` as `` `x` ``, `["x", "y", "z"]` as `` `x`, `y` or `z` `` — so the finding reads as a
/// sentence whether one axis is missing or all three.
fn or_list(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => format!("`{one}`"),
        [rest @ .., last] => format!("`{}` or `{last}`", rest.join("`, `")),
    }
}

impl Check for PointCloudLayout {
    fn id(&self) -> &'static str {
        "autonomy.point-cloud-layout"
    }
    fn finding_codes(&self) -> &'static [&'static str] {
        &[
            "AUTONOMY.POINT_CLOUD_NO_GEOMETRY",
            "AUTONOMY.POINT_CLOUD_FIELD_UNTYPED",
            "AUTONOMY.POINT_CLOUD_DUPLICATE_FIELD",
            "AUTONOMY.POINT_FIELDS_OVERLAP",
        ]
    }
    fn title(&self) -> &'static str {
        "Point-cloud record layout"
    }
    fn category(&self) -> Category {
        Category::Autonomy
    }
    fn default_severity(&self) -> Severity {
        Severity::Error
    }
    fn scope(&self) -> Scope {
        Scope::Stream
    }
    fn version(&self) -> &'static str {
        "1"
    }
    fn run(&self, dataset: &Dataset) -> Vec<Finding> {
        let mut findings = Vec::new();
        for ep in &dataset.episodes {
            for stream in &ep.streams {
                let Some(fields) = &stream.point_fields else {
                    continue;
                };
                let at = || Location::Stream {
                    episode: ep.index,
                    stream: stream.name.clone(),
                };
                let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();

                // 1. Geometry. An empty record is the same answer as a record without `x`: there is
                // nothing a consumer can read coordinates out of.
                let missing: Vec<&str> = GEOMETRY_FIELDS
                    .iter()
                    .copied()
                    .filter(|axis| !names.contains(axis))
                    .collect();
                if !missing.is_empty() {
                    // A field that is the axis in another case is the whole cause, and names a
                    // different remedy: the data is there and the publisher spelled it wrong.
                    let variants: Vec<&str> = missing
                        .iter()
                        .filter_map(|axis| {
                            names.iter().find(|n| n.eq_ignore_ascii_case(axis)).copied()
                        })
                        .collect();
                    let declared = if names.is_empty() {
                        "it declares no fields at all".to_string()
                    } else {
                        format!("it declares `{}`", names.join("`, `"))
                    };
                    let cause = if variants.len() == missing.len() {
                        format!(
                            " — the coordinates are there under `{}`, and every consumer resolves \
                             them by their exact lower-case names",
                            variants.join("`, `")
                        )
                    } else {
                        String::new()
                    };
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Error,
                            at(),
                            "AUTONOMY.POINT_CLOUD_NO_GEOMETRY",
                            format!(
                                "episode {}: stream `{}` declares a point record with no {} \
                                 field, so its points carry no coordinates a consumer can read \
                                 ({declared}){cause}",
                                ep.index,
                                stream.name,
                                or_list(&missing)
                            ),
                        )
                        .with_risk(
                            "Nothing else reports this. The sweeps arrive on the sensor's cadence, \
                             each one carries points, and the transform tree places the sensor — so \
                             the stream grades clean and the rig certifies as ready to build a \
                             world model from a cloud no loader can turn into geometry. A reader \
                             resolving `x`/`y`/`z` by name gets nothing; one reading the record by \
                             byte offset gets whatever happens to sit there.",
                        )
                        .with_remedy(
                            "Publish the cloud with its coordinate fields named `x`, `y` and `z` — \
                             a rename where the fields differ only in case, a driver or publisher \
                             fix where the coordinates were never in the record. Veridex never \
                             edits the data.",
                        ),
                    );
                }

                // 2. A datatype no consumer can size. The adapters write `unknown` for a
                // `PointField.datatype` outside 1..=8; a CDM built by hand can leave it unstated.
                let untyped: Vec<&str> = fields
                    .iter()
                    .filter(|f| f.dtype.as_deref().unwrap_or("unknown") == "unknown")
                    .map(|f| f.name.as_str())
                    .collect();
                if !untyped.is_empty() {
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Error,
                            at(),
                            "AUTONOMY.POINT_CLOUD_FIELD_UNTYPED",
                            format!(
                                "episode {}: stream `{}` declares field(s) `{}` with no element \
                                 type this reader recognizes, so the width of a point in this the \
                                 cloud cannot be computed",
                                ep.index,
                                stream.name,
                                untyped.join("`, `")
                            ),
                        )
                        .with_risk(
                            "One unreadable datatype makes the whole record unreadable rather than \
                             one column of it: every field's extent is computed from a datatype \
                             width, so nothing can verify the stride the points were written at. \
                             The stream keeps its frames, its cadence and its coordinate frame, so \
                             no other check fails.",
                        )
                        .with_remedy(
                            "Fix the publisher's `PointField.datatype` — one of the eight the \
                             message defines, `INT8` (1) through `FLOAT64` (8) — and re-record. The \
                             points already written cannot be interpreted without it.",
                        ),
                    );
                }

                // 3. One name twice. Proved from the list, not from the payload.
                let mut seen: BTreeSet<&str> = BTreeSet::new();
                let mut repeated: BTreeSet<&str> = BTreeSet::new();
                for name in &names {
                    if !seen.insert(name) {
                        repeated.insert(name);
                    }
                }
                if !repeated.is_empty() {
                    let shown: Vec<&str> = repeated.iter().copied().collect();
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Warning,
                            at(),
                            "AUTONOMY.POINT_CLOUD_DUPLICATE_FIELD",
                            format!(
                                "episode {}: stream `{}` declares `{}` more than once in one point \
                                 record, so a consumer resolving that field by name reaches one of \
                                 them and not the other",
                                ep.index,
                                stream.name,
                                shown.join("`, `")
                            ),
                        )
                        .with_risk(
                            "Which of the two a reader takes is implementation-defined, so two \
                             tools reading the same cloud can read different columns of it and \
                             neither reports a problem — including the tool that recorded the data \
                             and the one that trains on it.",
                        )
                        .with_remedy(
                            "Give every field in the point record a distinct name and re-record; \
                             the duplicate column in the recorded points cannot be addressed.",
                        ),
                    );
                }

                // 4. Two fields reading the same bytes. A `PointCloud2` is a flat blob plus this
                // record, and the offsets are the only thing that says where each field starts — so
                // two fields whose byte ranges intersect means one of them is reading the other's
                // data. The names are right, the dtypes are right, the point count and the cadence
                // are right, and one column is garbage.
                let mut extents: Vec<(u64, u64, &str)> = Vec::new();
                for f in fields {
                    let (Some(offset), Some(dtype)) = (f.offset, f.dtype.as_deref()) else {
                        continue;
                    };
                    let Some(width) = point_dtype_width(dtype) else {
                        continue;
                    };
                    // A field with no stated element count holds one element, which is what every
                    // coordinate is. One that states *zero* occupies nothing, which is the stance
                    // the reader takes too — it declines such a body outright — so it contributes no
                    // extent here rather than a contrived one-element extent nothing would read.
                    let elements = u64::from(f.elements.unwrap_or(1));
                    let start = u64::from(offset);
                    extents.push((
                        start,
                        start.saturating_add(width.saturating_mul(elements)),
                        f.name.as_str(),
                    ));
                }
                extents.sort_unstable();
                let mut overlapping: BTreeSet<(&str, &str)> = BTreeSet::new();
                for (i, (_, end, name)) in extents.iter().enumerate() {
                    for (next_start, _, next_name) in &extents[i + 1..] {
                        if next_start >= end {
                            break; // sorted by start: nothing further can intersect this one
                        }
                        // Ordered by name so the pair reads the same way every run, whichever
                        // order the record declared them in.
                        let pair = if name <= next_name {
                            (*name, *next_name)
                        } else {
                            (*next_name, *name)
                        };
                        overlapping.insert(pair);
                    }
                }
                if !overlapping.is_empty() {
                    let listed: Vec<String> = overlapping
                        .iter()
                        .map(|(a, b)| format!("`{a}` and `{b}`"))
                        .collect();
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Error,
                            at(),
                            "AUTONOMY.POINT_FIELDS_OVERLAP",
                            format!(
                                "episode {}: in stream `{}`'s point record, {} share bytes — the \
                                 same bytes are read as two different fields",
                                ep.index,
                                stream.name,
                                listed.join(", ")
                            ),
                        )
                        .with_risk(
                            "One of the two fields is reading the other's data, and a consumer \
                             cannot tell which: both resolve by name, both are the declared dtype, \
                             and the cloud's point count, cadence and coordinate frame are all \
                             exactly right. It is what a hand-rolled publisher produces after a \
                             template is copied and a dtype widened without recomputing the \
                             offsets, so the field that moved is usually the one after it in the \
                             record — a geometry channel reading an intensity's bytes places every \
                             point somewhere it never was.",
                        )
                        .with_remedy(
                            "Recompute the `PointField.offset` values from the dtypes and \
                             re-record. The points already written cannot be separated: the two \
                             fields are the same bytes.",
                        ),
                    );
                }
            }
        }
        findings
    }
}

/// The byte width of a point field's declared element type, by the name the reader records.
///
/// The widths of the eight `PointField` datatypes `sensor_msgs/PointCloud2` defines. `None` for a
/// name this build does not know, which is what `AUTONOMY.POINT_CLOUD_FIELD_UNTYPED` reports — a
/// field whose width is unknown has no extent, so it is left out of the overlap arithmetic rather
/// than guessed at.
fn point_dtype_width(dtype: &str) -> Option<u64> {
    Some(match dtype {
        "int8" | "uint8" => 1,
        "int16" | "uint16" => 2,
        "int32" | "uint32" | "float32" => 4,
        "float64" => 8,
        _ => return None,
    })
}

/// **Reported health (design A2).** What the rig said about itself, which nothing read.
///
/// A ROS driver written with `diagnostic_updater` publishes its own state, and the
/// `diagnostic_aggregator` beside it republishes the whole rig's. So a recording made while a sensor
/// was failing very often **contains the driver's own statement that it was failing**, on a topic
/// beside the data, at the time — and every other family passes on it. The frames are there, on
/// cadence, in the right coordinate frame; the data in them may even be well-formed. A LiDAR
/// reporting `ERROR: no returns from sensor` for half a drive looked, in a report, exactly like one
/// that reported nothing at all.
///
/// Graded per **component**, which is what a `DiagnosticStatus` is keyed by, so the finding is about
/// a piece of hardware rather than about the topic that reported it:
///
/// - `AUTONOMY.HARDWARE_ERROR` — a component reported `ERROR` on more than `hardware_error_fraction`
///   of its statuses (default 0.1). A fraction rather than any error at all, because a driver that
///   reports one `ERROR` while it starts up and `OK` for the rest of the drive describes a boot, not
///   a fault, and a check that fired on it would be switched off.
/// - `AUTONOMY.HARDWARE_STALE` — the aggregator reported the component `STALE`: it stopped
///   publishing diagnostics. A different fact from reporting a fault, and reported separately,
///   because what it says about the *data* is nothing — only that the component stopped saying.
/// - `AUTONOMY.HARDWARE_WARNING` — a component reported `WARN` on most of its statuses and never
///   `ERROR`. Informational: a sustained warning is the driver saying something is off without
///   saying the data is wrong.
/// - `AUTONOMY.HARDWARE_UNREPORTED` — a diagnostics stream is present and **no body on it decoded**,
///   so the rig's own account of itself was not read. Never raised for a rig that simply does not
///   publish diagnostics: most datasets do not, and a dataset is not worse for the topics it does
///   not carry.
///
/// Each finding quotes the component's own message where it published one, because the driver's
/// sentence is more actionable than any paraphrase of it.
pub struct ReportedHealth {
    /// The share of a component's statuses that must be `ERROR` before it is reported (0.1).
    pub max_error_fraction: f64,
}

impl Check for ReportedHealth {
    fn id(&self) -> &'static str {
        "autonomy.reported-health"
    }
    fn finding_codes(&self) -> &'static [&'static str] {
        &[
            "AUTONOMY.HARDWARE_ERROR",
            "AUTONOMY.HARDWARE_STALE",
            "AUTONOMY.HARDWARE_WARNING",
            "AUTONOMY.HARDWARE_UNREPORTED",
        ]
    }
    fn abstention_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.HARDWARE_UNREPORTED"]
    }
    fn title(&self) -> &'static str {
        "Reported hardware health"
    }
    fn category(&self) -> Category {
        Category::Autonomy
    }
    fn default_severity(&self) -> Severity {
        Severity::Error
    }
    fn scope(&self) -> Scope {
        Scope::Stream
    }
    fn version(&self) -> &'static str {
        "1"
    }
    fn run(&self, dataset: &Dataset) -> Vec<Finding> {
        let mut findings = Vec::new();
        for ep in &dataset.episodes {
            for stream in &ep.streams {
                let Some(components) = &stream.observed_diagnostics else {
                    continue;
                };
                let at = || Location::Stream {
                    episode: ep.index,
                    stream: stream.name.clone(),
                };
                for c in components {
                    let who = match &c.hardware_id {
                        Some(id) => format!("`{}` (hardware `{id}`)", c.name),
                        None => format!("`{}`", c.name),
                    };
                    let said = match &c.detail {
                        Some(d) => format!(" — it said \"{d}\""),
                        None => String::new(),
                    };
                    if c.error_fraction() > self.max_error_fraction {
                        findings.push(
                            Finding::new(
                                self.id(),
                                Category::Autonomy,
                                Severity::Error,
                                at(),
                                "AUTONOMY.HARDWARE_ERROR",
                                format!(
                                    "episode {}: component {who} reported `ERROR` on {} of its {} \
                                     status(es){said}",
                                    ep.index, c.error, c.messages
                                ),
                            )
                            .with_risk(
                                "This is the rig telling you, in the recording, that a component \
                                 was not working — and it is the only place that says so. The \
                                 component kept publishing, so the frames, the cadence and the \
                                 coordinate frames are a healthy sensor's, and whatever the data \
                                 holds was produced by hardware its own driver had given up on.",
                            )
                            .with_remedy(
                                "Read the component's diagnostics for the recording and treat its \
                                 data as suspect over the span it reported the fault; re-record \
                                 once the hardware is sound. Veridex reports what the driver said; \
                                 it does not re-diagnose the device.",
                            ),
                        );
                    } else if c.stale > 0 {
                        findings.push(
                            Finding::new(
                                self.id(),
                                Category::Autonomy,
                                Severity::Warning,
                                at(),
                                "AUTONOMY.HARDWARE_STALE",
                                format!(
                                    "episode {}: component {who} was reported `STALE` on {} of {} \
                                     status(es) — it stopped publishing diagnostics while the \
                                     recording continued{said}",
                                    ep.index, c.stale, c.messages
                                ),
                            )
                            .with_risk(
                                "A stale component is one the rig stopped hearing from. It says \
                                 nothing about the data that component produced, which is exactly \
                                 the problem: the stream may have continued, stopped, or gone \
                                 quietly wrong, and the one source that would have said is the one \
                                 that went silent.",
                            )
                            .with_remedy(
                                "Check whether the component's own stream continued over that \
                                 span, and why its updater stopped — a crashed driver node \
                                 publishes neither diagnostics nor data, while a hung one often \
                                 keeps publishing stale data.",
                            ),
                        );
                    // No `messages > 0` guard: a component that published nothing has
                    // `0 > 0`, which is already false. The sweep that flips these comparisons found
                    // the guard could not change an answer, which is what dead code looks like.
                    } else if c.warn > c.messages / 2 {
                        findings.push(
                            Finding::new(
                                self.id(),
                                Category::Autonomy,
                                Severity::Info,
                                at(),
                                "AUTONOMY.HARDWARE_WARNING",
                                format!(
                                    "episode {}: component {who} reported `WARN` on {} of its {} \
                                     status(es) and never `ERROR`{said}",
                                    ep.index, c.warn, c.messages
                                ),
                            )
                            .with_risk(
                                "A sustained warning is the driver saying something is off without \
                                 saying the data is wrong — a temperature climbing, a buffer \
                                 filling, a link degrading. It is not a verdict about the \
                                 recording, and it is the context a reader of one needs.",
                            )
                            .with_remedy(
                                "Read the component's own message above; it names what it was \
                                 warning about. Nothing here says the data is unusable.",
                            ),
                        );
                    }
                }
            }
        }

        // A diagnostics stream nobody could read is the rig's account of itself going unread, which
        // is not the same as a healthy rig. Scoped to streams that *are* diagnostics: a dataset that
        // publishes none is not missing anything, and saying otherwise would accuse every dataset in
        // every format of a silence it did not cause.
        let unread: BTreeSet<&str> = dataset
            .episodes
            .iter()
            .flat_map(|ep| ep.streams.iter())
            .filter(|s| s.modality == Modality::Diagnostics && s.observed_diagnostics.is_none())
            .map(|s| s.name.as_str())
            .collect();
        if !unread.is_empty() {
            findings.push(
                Finding::new(
                    self.id(),
                    Category::Autonomy,
                    Severity::Info,
                    Location::Dataset,
                    "AUTONOMY.HARDWARE_UNREPORTED",
                    format!(
                        "{} diagnostics stream(s) carry no status this run could read, so the \
                         rig's own account of its health was not graded ({})",
                        unread.len(),
                        unread.into_iter().collect::<Vec<_>>().join(", ")
                    ),
                )
                .with_risk(
                    "The recording holds what the rig said about itself and this run did not read \
                     it. A clean health result here is the absence of a reading, not a rig that \
                     reported itself sound.",
                )
                .with_remedy(
                    "The statuses are decoded from a `diagnostic_msgs/msg/DiagnosticArray` body, \
                     so they are available wherever the message bodies are read rather than only \
                     fingerprinted.",
                ),
            );
        }
        findings
    }

    /// Withholds the abstention under a metadata-only ingest, for the reason its siblings do: a run
    /// that opened no message body read no status on any dataset of any format, so the finding would
    /// blame the data for a silence the request caused. `COVERAGE.METADATA_ONLY` states that.
    fn run_in(&self, dataset: &Dataset, context: &CheckContext) -> Vec<Finding> {
        if !context.frames_read {
            return Vec::new();
        }
        self.run(dataset)
    }
}

/// **Message-body decode.** How much of a stream's data actually survived the recording.
///
/// Every typed decoder in the ROS readers is strict on purpose: it yields a reading only once the
/// body's own invariants prove it is the message it claims to be, so a mislabelled topic, a
/// truncated write or a stubbed payload cannot produce a fabricated number. Nothing reported the
/// other half of that guard. A body that failed it was dropped where it was read, and it leaves
/// behind a frame with a timestamp, a schema and a coordinate frame like any other — so the
/// structural family sees frames, the temporal family sees a clean cadence, the frame checks place
/// the sensor in the tree, and everything derived from the bodies is computed from whichever ones
/// survived and reported as a property of the stream.
///
/// A rig recorded with four IMU messages in five and four GNSS messages in five cut short graded
/// byte-identically to the healthy one: same trust score, same findings, and statistics on both
/// sensors computed from the surviving fifth. `AUTONOMY.MESSAGE_BODY_UNDECODED` is the only thing
/// that reports it.
///
/// A fault, not an abstention — the bytes were reached and they are not the message, the same fact
/// as `VIDEO.MEDIA_UNREADABLE` one format down. The neighbouring silence, a stream whose schema no
/// typed decoder covers, carries no summary at all and is disclosed by the families that wanted to
/// read it (`STATISTICAL.UNMEASURED_VALUES`, `AUTONOMY.POINT_CLOUD_UNMEASURED`), because "nothing
/// failed" and "nothing was tried" are opposite facts and must not share a finding.
pub struct MessageBodyDecode;

impl Check for MessageBodyDecode {
    fn id(&self) -> &'static str {
        "autonomy.message-decode"
    }
    fn finding_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.MESSAGE_BODY_UNDECODED"]
    }
    fn title(&self) -> &'static str {
        "Message-body decode"
    }
    fn category(&self) -> Category {
        Category::Autonomy
    }
    fn default_severity(&self) -> Severity {
        Severity::Error
    }
    fn scope(&self) -> Scope {
        Scope::Stream
    }
    fn version(&self) -> &'static str {
        "1"
    }
    fn run(&self, dataset: &Dataset) -> Vec<Finding> {
        let mut findings = Vec::new();
        for ep in &dataset.episodes {
            for stream in &ep.streams {
                let Some(decodes) = &stream.observed_body_decodes else {
                    continue;
                };
                if decodes.failed == 0 {
                    continue;
                }
                findings.push(
                    Finding::new(
                        self.id(),
                        Category::Autonomy,
                        Severity::Error,
                        Location::Stream {
                            episode: ep.index,
                            stream: stream.name.clone(),
                        },
                        "AUTONOMY.MESSAGE_BODY_UNDECODED",
                        format!(
                            "episode {}: stream `{}` carries {} message(s) out of {} whose body \
                             could not be decoded — the bytes are present and the message's own \
                             invariants do not hold",
                            ep.index, stream.name, decodes.failed, decodes.attempted
                        ),
                    )
                    .with_risk(
                        "The messages still carry a timestamp, a schema and a coordinate frame, so \
                         the structural, temporal and frame-resolution results count them as sound \
                         frames. Everything read out of the bodies — this stream's statistics, its \
                         point counts, its frame sizes, its capture stamps, its fix availability — \
                         was computed from the ones that decoded and is reported as a property of \
                         the whole stream.",
                    )
                    .with_remedy(
                        "Check the recorder and the transport for the run (a truncated write, a \
                         dropped chunk, a publisher whose message layout disagrees with its own \
                         declared sizes); the affected messages hold no recoverable data. Until \
                         then, read every other result on this stream as covering only the share \
                         that decoded.",
                    ),
                );
            }
        }
        findings
    }
}

/// **Sensor clock (design A2).** Whether a rig sensor stamped its own data, and whether the clock it
/// stamped with is the clock the recording was timed by.
///
/// Every temporal and cross-sensor result on a bag is computed from [`Frame::ts`](crate::cdm::Frame::ts), and on a bag that
/// is the **recorder's** clock: the moment a message arrived, not the moment the sensor sampled. A
/// ROS message carries the sensor's own clock beside it, in `header.stamp`. Reading both is the only
/// way to find out what the recorder's clock is standing in for.
///
/// Three faults, none of which any other check can see, because none of them move a frame timestamp:
///
/// - `AUTONOMY.SENSOR_CLOCK_UNSET` — the stamp is the epoch. A driver that never set it publishes
///   `0.000000000` on every message, so the sensor says nothing about when it sampled and the rig's
///   20 ms sync result is a statement about the recording host's scheduler.
/// - `AUTONOMY.SENSOR_CLOCK_REGRESSION` — the stamp runs backwards while the recorder's clock runs
///   forwards, which is a sensor clock being stepped mid-recording (an NTP correction landing, a
///   device resetting its counter).
/// - `AUTONOMY.SENSOR_CLOCK_OFFSET` — the two clocks disagree by more than the tolerance across
///   *every* message. Read from `min_offset_ns`/`max_offset_ns` together rather than from an average,
///   so a transient buffering spike cannot raise it: the finding says the clocks differ only when the
///   smallest disagreement seen in the whole stream already exceeds the bound.
///
/// The offset rule deliberately does not grade the *spread* between the two bounds. A constant
/// offset is the sensor's pipeline latency and is not a fault; a varying one is recording jitter,
/// which the temporal family already grades from the frame timestamps themselves.
///
/// Scoped to rig episodes, and silent for a source that carries no such stamp — every non-ROS
/// format, whose files record one clock and cannot be asked this question. That silence is reported
/// once as `AUTONOMY.SENSOR_CLOCK_UNREAD` rather than left to read as a pass.
pub struct SensorClock {
    /// How far the sensor's clock may sit from the recorder's before the two stop being one clock,
    /// in nanoseconds.
    pub max_offset_ns: i64,
}

impl Check for SensorClock {
    fn id(&self) -> &'static str {
        "autonomy.sensor-clock"
    }
    fn finding_codes(&self) -> &'static [&'static str] {
        &[
            "AUTONOMY.SENSOR_CLOCK_UNSET",
            "AUTONOMY.SENSOR_CLOCK_REGRESSION",
            "AUTONOMY.SENSOR_CLOCK_OFFSET",
            "AUTONOMY.SENSOR_CLOCK_UNREAD",
        ]
    }

    fn abstention_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.SENSOR_CLOCK_UNREAD"]
    }
    fn title(&self) -> &'static str {
        "Sensor clock"
    }
    fn category(&self) -> Category {
        Category::Autonomy
    }
    fn default_severity(&self) -> Severity {
        Severity::Error
    }
    fn scope(&self) -> Scope {
        Scope::Stream
    }
    fn version(&self) -> &'static str {
        "1"
    }
    fn run(&self, dataset: &Dataset) -> Vec<Finding> {
        let mut findings = Vec::new();
        let mut unread: std::collections::BTreeSet<&str> = Default::default();
        for ep in &dataset.episodes {
            if !is_rig_episode(ep) {
                continue;
            }
            for stream in &ep.streams {
                // The same set `AUTONOMY.RIG_SYNC` compares — every stream that samples the world,
                // cameras included. It is that check's result this one says whether to believe, and
                // it deliberately excludes `/rosout`, `/parameter_events` and a `CameraInfo`
                // channel, none of which have a capture time to stamp.
                if !stream.modality.is_sensor() {
                    continue;
                }
                let Some(h) = &stream.observed_header_stamps else {
                    unread.insert(stream.name.as_str());
                    continue;
                };
                let at = || Location::Stream {
                    episode: ep.index,
                    stream: stream.name.clone(),
                };
                if h.unset > 0 {
                    let all = h.unset == h.message_count;
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            if all {
                                Severity::Error
                            } else {
                                Severity::Warning
                            },
                            at(),
                            "AUTONOMY.SENSOR_CLOCK_UNSET",
                            if all {
                                format!(
                                    "episode {}: stream `{}` stamped none of its {} message(s) — \
                                     every one carries `header.stamp` 0, so this sensor never said \
                                     when it sampled",
                                    ep.index, stream.name, h.message_count
                                )
                            } else {
                                format!(
                                    "episode {}: stream `{}` left `header.stamp` at 0 on {} of its \
                                     {} message(s) — the driver stopped stamping partway through",
                                    ep.index, stream.name, h.unset, h.message_count
                                )
                            },
                        )
                        .with_risk(
                            "The only clock left for this sensor is the recorder's, which times \
                             when a message arrived rather than when the data was captured. Every \
                             cross-sensor result that includes this stream — rig sync, clock skew, \
                             start and end offsets — is then measuring the recording host's \
                             scheduling, and a rig that is genuinely out of sync passes it.",
                        )
                        .with_remedy(
                            "Fix the driver to stamp `header.stamp` from the sensor's own capture \
                             time and re-record. Data already recorded cannot be re-aligned: the \
                             capture times were never written down.",
                        ),
                    );
                }
                if h.regressions > 0 {
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Error,
                            at(),
                            "AUTONOMY.SENSOR_CLOCK_REGRESSION",
                            format!(
                                "episode {}: stream `{}` stamped {} message(s) earlier than the \
                                 message recorded before them — the sensor's clock stepped \
                                 backwards while the recorder's ran forwards",
                                ep.index, stream.name, h.regressions
                            ),
                        )
                        .with_risk(
                            "A clock that jumps backwards mid-recording puts two different capture \
                             times on the same instant. Anything that fuses this sensor with \
                             another, or replays the segment in capture order, silently reorders \
                             the observations across the step.",
                        )
                        .with_remedy(
                            "Find the step in the sensor host's clock discipline (an NTP \
                             correction applied without slewing, a device counter reset) and cut \
                             the affected span, or re-record with the clock disciplined before the \
                             run starts.",
                        ),
                    );
                }
                let stamped = h.message_count.saturating_sub(h.unset);
                // Both bounds have to clear the tolerance on the same side: the *closest* the two
                // clocks came all recording is what says they are different clocks, rather than one
                // clock with a slow message somewhere in it.
                let disagreement = if stamped > 0 && h.min_offset_ns > self.max_offset_ns {
                    Some(h.min_offset_ns)
                } else if stamped > 0 && h.max_offset_ns < -self.max_offset_ns {
                    Some(h.max_offset_ns)
                } else {
                    None
                };
                if let Some(off) = disagreement {
                    let ahead = off < 0;
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Warning,
                            at(),
                            "AUTONOMY.SENSOR_CLOCK_OFFSET",
                            format!(
                                "episode {}: stream `{}` stamped every one of its {} message(s) \
                                 {} the recorder's clock — by at least {:.3}s, tolerance {:.3}s",
                                ep.index,
                                stream.name,
                                stamped,
                                if ahead { "ahead of" } else { "behind" },
                                off.unsigned_abs() as f64 / 1e9,
                                self.max_offset_ns as f64 / 1e9,
                            ),
                        )
                        .with_risk(
                            "The sensor and the recorder are not on one clock, so this stream's \
                             capture times cannot be compared with any other sensor's on this rig. \
                             The frame timestamps hide it — they are all the recorder's — so the \
                             sync checks pass on a rig whose sensors disagree about what time it \
                             is.",
                        )
                        .with_remedy(
                            "Discipline the sensor host to the same time source as the recorder \
                             (PTP or NTP, locked before recording starts) and re-record. If the \
                             offset is a known constant, correct the stamps before training rather \
                             than treating the streams as aligned.",
                        ),
                    );
                }
            }
        }
        // A check that measured nothing must say so, or its silence reads as a pass — the same rule
        // `AUTONOMY.POINT_CLOUD_UNMEASURED` follows. Named by the property, not by a list of formats.
        if !unread.is_empty() {
            let names: Vec<&str> = unread.into_iter().collect();
            let shown = names.iter().take(4).copied().collect::<Vec<_>>().join(", ");
            let listed = match names.len().saturating_sub(4) {
                0 => shown,
                rest => format!("{shown} and {rest} more"),
            };
            findings.push(
                Finding::new(
                    self.id(),
                    Category::Autonomy,
                    Severity::Info,
                    Location::Dataset,
                    "AUTONOMY.SENSOR_CLOCK_UNREAD",
                    format!(
                        "{} stream(s) on this rig that sample the world — cameras included — \
                         record no capture time of their own, so the sensor-clock rules had \
                         nothing to compare the recording's timeline against ({listed})",
                        names.len()
                    ),
                )
                .with_risk(
                    "Nothing in this run can tell you whether these sensors agree with the \
                     recorder about what time it is. Every timing result for them rests on the \
                     recording clock alone, and a clean sync result here is the absence of a \
                     second measurement rather than agreement between two.",
                )
                .with_remedy(
                    "Treat the cross-sensor timing results for these streams as unverified. The \
                     capture time is read from a message's own header, so it is available wherever \
                     a format records one per sample rather than one clock per file.",
                ),
            );
        }
        findings
    }

    /// Withholds every code under a metadata-only ingest.
    ///
    /// Each one is a conclusion about stamps that were read, and a run that did not open the message
    /// bodies read none — so `AUTONOMY.SENSOR_CLOCK_UNREAD` would fire on every rig of every format,
    /// blaming the data for a silence the *request* caused. `COVERAGE.METADATA_ONLY` already says so.
    fn run_in(&self, dataset: &Dataset, context: &CheckContext) -> Vec<Finding> {
        if !context.frames_read {
            return Vec::new();
        }
        self.run(dataset)
    }
}

/// How far a rotation quaternion's norm may sit from 1 before it stops being a rotation.
///
/// A quaternion is a rotation only when it is a *unit* quaternion. The standard
/// quaternion-to-matrix conversion does not renormalize, so a quaternion of norm `n` composes a
/// uniform scale of `n²` into the transform and every point placed through it lands at the wrong
/// distance from the rig — a defect no presence check sees and no downstream tool reports.
///
/// The tolerance sits far from the honest cases and far from the defects, in the wide gap between
/// them. Honest producers are off by rounding: a quaternion serialized at three decimal places is
/// within 2e-4 of unit, and an unnormalized least-squares fit within a few parts in a thousand. The
/// real defect classes miss by tens of percent — a dropped `w` on a 90° rotation leaves a norm of
/// 0.707, a fixed-point quaternion read without its scale factor leaves thousands. 1% separates
/// them with two orders of magnitude to spare on the honest side.
const ROTATION_NORM_TOLERANCE: f64 = 1e-2;

/// How many unusable-calibration sentences are reported before the rest are summarized.
///
/// Each sentence becomes its own `AUTONOMY.CALIBRATION_IMPLAUSIBLE` finding, and every finding
/// reaches the terminal, the JSON, the SARIF *and* the signed certificate. Nothing caps how many
/// transforms or intrinsics a file may declare, and the defects here are the systematic kind — a
/// producer that drops the `w` component drops it on every edge — so "one finding per bad element"
/// is a report size the input file chooses. The overflow is counted and reported, never dropped
/// silently: a bound that stops a check mid-judgement has to reach the verdict.
const MAX_UNUSABLE_REPORTED: usize = 8;

/// Cameras whose intrinsics were computed for an image size the recording is not, as sentences.
///
/// The second of the two silent ways a calibration goes wrong, and until the readers measured image
/// sizes it could only be caught *obliquely*: a principal point outside the declared image is the
/// symptom this leaves when the mismatch is large enough and the optical centre near enough the
/// edge. A 1392x512 calibration applied to a 696x256 recording leaves `cx = 690` comfortably inside
/// the declared image and wrong by a factor of two, so nothing reported it. Both numbers are now in
/// the model — the size the calibration states and the size the frames carry — and the comparison
/// is arithmetic rather than inference.
///
/// Only where the calibration and the stream can be matched **by name**, which is the honest limit:
/// KITTI's intrinsics are keyed by the sensor directory, so `image_02` is `image_02`, while a ROS
/// rig publishes `CameraInfo` on `/camera/front/camera_info` and the image on
/// `/camera/front/image_raw` — pairing those means guessing a namespace convention and accusing
/// whichever camera the guess missed. An unmatched camera is left to
/// `AUTONOMY.CALIBRATION_IMPLAUSIBLE`'s principal-point rule, exactly as before.
///
/// A stream whose own size changed mid-recording is `AUTONOMY.IMAGE_RESIZED`'s to report, and this
/// rule stays quiet when either of the sizes it carried matches the calibration: the defect there is
/// the change, and reporting both would bill one fault twice.
fn calibration_resolution_mismatch(dataset: &Dataset) -> Vec<String> {
    let Some(calibration) = &dataset.calibration else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for k in &calibration.intrinsics {
        // Both dimensions, or no comparison: a calibration that states one of them says nothing
        // about the other, and half a comparison is a guess at the rest.
        let (Some(width), Some(height)) = (k.width, k.height) else {
            continue;
        };
        if width == 0 || height == 0 {
            continue;
        }
        for ep in &dataset.episodes {
            let Some(stream) = ep.streams.iter().find(|s| s.name == k.stream) else {
                continue;
            };
            let Some(dims) = &stream.observed_image_dims else {
                continue;
            };
            // Nothing was measured, or every frame was empty: that is the image family's finding,
            // not a statement about the calibration.
            if dims.message_count == 0 || dims.empty == dims.message_count {
                continue;
            }
            let width = width as u32;
            let height = height as u32;
            let matches = |w: u32, h: u32| w == width && h == height;
            if matches(dims.min_width, dims.min_height) || matches(dims.max_width, dims.max_height)
            {
                continue;
            }
            let recorded = if dims.min_width == dims.max_width && dims.min_height == dims.max_height
            {
                format!("{}×{}", dims.max_width, dims.max_height)
            } else {
                format!(
                    "{}×{} to {}×{}",
                    dims.min_width, dims.min_height, dims.max_width, dims.max_height
                )
            };
            if seen.insert(k.stream.clone()) {
                out.push(format!(
                    "camera `{}` carries intrinsics computed for a {width}×{height} image and \
                     recorded {recorded} — the focal lengths and the principal point are pixel \
                     quantities, so every projection through them is off by the ratio between the \
                     two",
                    k.stream
                ));
            }
        }
    }
    out
}

/// The abstention for a dataset that carries a calibration while falling under the rig threshold.
///
/// The rig rules are gated on [`is_rig_episode`] — three rig-sensor streams across two AV-native
/// modalities — because a bus-only measurement or a manipulation recording is not what they reason
/// about. The gate is right and its silence was not: a drive that falls one stream under it got no
/// calibration judgement and no word that none was made. That is how the whole rig family came to
/// stand down on a KITTI drive, whose published calibration sat beside it unexamined, while the
/// report said nothing at all (the reader fix is in `adapter/kitti.rs`; this is the one that makes
/// the next instance visible instead of silent).
///
/// Narrow on purpose. It fires only on data that is **sensor-rig-shaped and under the bar**: a
/// calibration with something in it, at least one AV-native sensor stream, and no episode over the
/// threshold. An arm recording with a transform tree and no such sensor is not a rig that fell
/// short, and telling it that the rig rules did not run would be noise about something it was never
/// measured for — the same reason `autonomy.sensor-frame-resolution` gates its own abstention.
fn calibration_unjudged(dataset: &Dataset) -> Option<Finding> {
    let calibration = dataset.calibration.as_ref()?;
    if calibration.transforms.is_empty() && calibration.intrinsics.is_empty() {
        return None;
    }
    // The widest rig-sensor stream count any one episode reaches, and the modalities behind it:
    // what the threshold is judged on, reported so a reader can see how far short it fell.
    let (streams, modalities) = dataset
        .episodes
        .iter()
        .map(|ep| {
            let sensors: BTreeSet<&str> = ep
                .streams
                .iter()
                .filter(|s| s.modality.is_rig_sensor())
                .map(|s| s.modality.tag())
                .collect();
            let count = ep
                .streams
                .iter()
                .filter(|s| s.modality.is_rig_sensor())
                .count();
            (count, sensors.len())
        })
        .max()
        .unwrap_or((0, 0));
    if streams == 0 {
        return None;
    }
    Some(
        Finding::new(
            "autonomy.calibration-completeness",
            Category::Autonomy,
            Severity::Info,
            Location::Dataset,
            "AUTONOMY.CALIBRATION_UNCHECKED",
            format!(
                "this dataset carries a calibration ({} transform(s), {} set(s) of camera \
                 intrinsics) and no episode reaches {RIG_SENSOR_THRESHOLD} AV-native rig-sensor \
                 streams (point cloud, IMU, GNSS, CAN signal or ego-pose; a camera is none of \
                 them) across two modalities — the widest is {streams} stream(s) across \
                 {modalities} — so the completeness, plausibility and ambiguity rules had nothing \
                 to judge it on",
                calibration.transforms.len(),
                calibration.intrinsics.len()
            ),
        )
        .with_risk(
            "The calibration in this dataset went ungraded. A clean calibration result here is the \
             absence of a check, not evidence that the sensors can be related to one another — and \
             a rig one stream under the threshold is graded as though it carried no rig at all.",
        )
        .with_remedy(
            "If this is a sensor rig, read the sensors the recording holds: a unit writing \
             position, orientation and inertial measurements is three streams, not one. If it is \
             not a rig, the calibration is still there to be checked by hand.",
        ),
    )
}

/// Every way a dataset's calibration is present and cannot be used, as sentences naming the element.
///
/// Only impossibilities, never implausibilities. A focal length must be positive and finite — the
/// projection divides by it. A principal point must be finite and non-negative — it is a pixel
/// coordinate, and where the source declares the image's size it must be a pixel coordinate *in
/// that image*. A rotation must be an actual rotation — a quaternion whose norm is not 1 is a
/// rotation composed with a scale, and an all-zero one is the uninitialized value rather than a
/// pose. Nothing here judges whether a number is *sensible* for a given camera — a long lens and a
/// strong distortion coefficient are legitimate, and telling sensible from silly would be a guess.
/// The image dimensions are the one exception, and only because the calibration itself states them:
/// where a source declares the image it was computed for, a principal point outside that image is
/// arithmetic with no answer rather than a judgement call.
fn unusable_calibration(dataset: &Dataset) -> Vec<String> {
    let Some(calibration) = &dataset.calibration else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for k in &calibration.intrinsics {
        let positive = |v: f64| v.is_finite() && v > 0.0;
        let pixel = |v: f64| v.is_finite() && v >= 0.0;
        if !positive(k.fx) || !positive(k.fy) {
            out.push(format!(
                "camera `{}` declares a focal length of ({}, {}) — a projection divides by it, so \
                 it must be positive and finite",
                k.stream, k.fx, k.fy
            ));
        } else if !pixel(k.cx) || !pixel(k.cy) {
            out.push(format!(
                "camera `{}` declares a principal point of ({}, {}) — it is a pixel coordinate, so \
                 it must be finite and non-negative",
                k.stream, k.cx, k.cy
            ));
        } else if k.distortion.iter().any(|d| !d.is_finite()) {
            out.push(format!(
                "camera `{}` declares a non-finite distortion coefficient, so undistortion has no \
                 result",
                k.stream
            ));
        } else if let Some(reason) = principal_point_outside_image(k) {
            out.push(reason);
        } else if let Some(reason) = distortion_coefficient_count_wrong(k) {
            out.push(reason);
        }
    }
    for t in &calibration.transforms {
        let q = t.pose.rotation;
        let norm = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
        if t.pose.translation.iter().any(|v| !v.is_finite()) || !norm.is_finite() {
            out.push(format!(
                "the transform `{}` → `{}` holds a non-finite value, so it places nothing",
                t.parent_frame, t.child_frame
            ));
        } else if norm < 1e-6 {
            out.push(format!(
                "the transform `{}` → `{}` carries a zero rotation quaternion, which is not a \
                 rotation — the uninitialized value, not a measured pose",
                t.parent_frame, t.child_frame
            ));
        // `>` rather than `>=`, and no fixture can tell the two apart: for a norm in [1, 2) the
        // difference `norm - 1.0` is an exact multiple of 2⁻⁵², and `ROTATION_NORM_TOLERANCE` (1e-2)
        // is not one — so the comparison is never an equality on any input a producer can write. A
        // mutation sweep flagged it as untested; `tests/checks.rs` pins the behavior either side of
        // the tolerance instead, which is the most a test can say here.
        } else if (norm - 1.0).abs() > ROTATION_NORM_TOLERANCE {
            out.push(format!(
                "the transform `{}` → `{}` carries a rotation quaternion of norm {norm:.4}, not \
                 1 — the standard quaternion-to-matrix conversion turns that into a rotation \
                 scaled by {:.4}, so every point it places is moved the wrong distance from the \
                 rig",
                t.parent_frame,
                t.child_frame,
                norm * norm
            ));
        }
    }
    if out.len() > MAX_UNUSABLE_REPORTED {
        let rest = out.len() - MAX_UNUSABLE_REPORTED;
        out.truncate(MAX_UNUSABLE_REPORTED);
        // Written with a positional argument rather than an inline one: `rustfmt` collapses a
        // single-argument `format!` onto one line and bakes the continuation indentation into the
        // sentence (`tests/report.rs::no_user_facing_message_was_mangled_by_the_formatter`).
        out.push(format!(
            "and {} further calibration element(s) are present and unusable in the same ways — \
             these defects are systematic, so treat this as the whole calibration rather than a \
             list of edges to patch",
            rest
        ));
    }
    out
}

/// Whether a camera's principal point falls outside the image the calibration itself declares — as
/// the sentence naming it, or `None` when it does not or the source never said how big the image is.
///
/// `cx`/`cy` are pixel coordinates in the image the intrinsic matrix was computed for, and a
/// `sensor_msgs/msg/CameraInfo` states that image's `width` and `height` in the same message. So
/// this is arithmetic, not judgement: an optical centre outside the sensor is not a centre. The two
/// ways it happens are both silent — intrinsics calibrated at one resolution and applied to a stream
/// recorded at another (a `cx` of 960 on a 640-wide image), and `cx`/`cy` transposed with `fx`/`fy`
/// when a matrix is copied out by hand.
///
/// Abstains whenever the source did not declare the dimension, rather than assuming one. A camera
/// whose driver publishes `width: 0` says nothing about its image, and reading that silence as a
/// zero-pixel image would flag every unconfigured `CameraInfo` for the wrong reason — the missing
/// intrinsics are already `AUTONOMY.CALIBRATION_IMPLAUSIBLE`'s first rule.
///
/// The boundary is the last valid pixel: a principal point at exactly `width` is off the image, one
/// at `width - 1` is its far edge. An off-centre principal point is legitimate and stays unjudged;
/// only being outside the image at all is reported.
fn principal_point_outside_image(k: &CameraIntrinsics) -> Option<String> {
    let outside = |v: f64, extent: Option<u64>| extent.is_some_and(|e| v >= e as f64);
    if !outside(k.cx, k.width) && !outside(k.cy, k.height) {
        return None;
    }
    // Rendered only from what the source declared, so a camera that states one dimension and not
    // the other reads as the partial statement it is rather than as a guess at the other.
    let dims = match (k.width, k.height) {
        (Some(w), Some(h)) => format!("{w}×{h}"),
        (Some(w), None) => format!("{w} wide"),
        (None, Some(h)) => format!("{h} high"),
        // Unreachable: with neither extent declared the point cannot be outside one, and the
        // early return above has already taken that case. Written as a `None` rather than a panic
        // — a check that reads an untrusted file must not carry an abort in it, however well the
        // argument for its unreachability holds today.
        (None, None) => return None,
    };
    Some(format!(
        "camera `{}` declares a principal point of ({}, {}) outside the {} image it declares — a \
         principal point is a pixel coordinate, so the intrinsics were computed for a different \
         resolution than the one recorded, or `cx`/`cy` were transposed with `fx`/`fy`",
        k.stream, k.cx, k.cy, dims
    ))
}

/// How many coefficients a named distortion model takes, or `None` for a name Veridex does not know.
///
/// The model namespace is open — a driver may publish whatever string it likes, and new models
/// appear — so an unrecognized name yields `None` and the comparison abstains rather than treating
/// "I have not heard of this" as "these disagree". The same rule [`crate::cdm::canonical_codec`]
/// follows for codecs, and for the same reason: a closed table judging an open namespace flags
/// honest data.
fn distortion_coefficient_count(model: &str) -> Option<usize> {
    match model.trim().to_ascii_lowercase().as_str() {
        // k1, k2, t1, t2, k3 — OpenCV's `CALIB_*` default and what almost every ROS driver writes.
        "plumb_bob" | "radtan" | "radial_tangential" => Some(5),
        // k1, k2, p1, p2, k3, k4, k5, k6.
        "rational_polynomial" => Some(8),
        // The fisheye models: k1, k2, k3, k4.
        "equidistant" | "fisheye" | "kannala_brandt" => Some(4),
        _ => None,
    }
}

/// Whether a camera's distortion coefficients disagree in *count* with the model they are declared
/// under — as the sentence naming it, or `None` when they agree, when the model is one Veridex does
/// not know, or when the source declared no coefficients at all.
///
/// The coefficients themselves are never interpreted; their meaning is model-specific and reading it
/// would be a guess. The count is not a guess: `plumb_bob` is five numbers, `rational_polynomial` is
/// eight, the fisheye models are four, and a list of a different length cannot be undistorted under
/// the model it claims. It is what a calibration copied between two models leaves behind, and what a
/// hand-edited YAML with a coefficient deleted leaves behind, and both pass every presence test.
///
/// An **empty** list is not a mismatch. `sensor_msgs/msg/CameraInfo` says an empty `d` means no
/// distortion, so a rectified camera legitimately publishes a model name and no coefficients;
/// reading that as "five expected, zero found" would accuse every rectified stream in a rig.
fn distortion_coefficient_count_wrong(k: &CameraIntrinsics) -> Option<String> {
    let model = k.distortion_model.as_deref()?;
    if k.distortion.is_empty() {
        return None;
    }
    let expected = distortion_coefficient_count(model)?;
    if k.distortion.len() == expected {
        return None;
    }
    Some(format!(
        "camera `{}` declares the `{}` distortion model, which takes {} coefficient(s), but records \
         {} — the coefficients cannot be applied under the model they are declared under, so \
         undistortion has no defined result",
        k.stream,
        model,
        expected,
        k.distortion.len()
    ))
}

/// Every way a dataset's transform tree is present, connected, and still not a tree — as sentences
/// naming the frames.
///
/// [`tf_component_count`] and [`tf_reachable_from_any`] both walk the frame graph **undirected**, which
/// answers "can these two sensors be related at all" and nothing about whether the relation is
/// *unique*. A transform tree is a tree: every frame has exactly one parent, and there are no
/// cycles. Two shapes break that while leaving the graph connected, so every existing calibration
/// check passes on them:
///
/// - **A frame with two parents.** Two nodes both publish a transform for `lidar_top` — one from
///   `base_link`, one from a `velodyne_base` mount — over overlapping time. tf2 warns
///   (`TF_MULTIPLE_PARENT`) and then resolves the chain through whichever edge it latched, so the
///   LiDAR is placed by one of two different poses and neither the log nor the fused output says
///   which.
/// - **A cycle.** `base_link` → `lidar` → `radar` → `base_link` has no root, so there is no frame
///   the rig is expressed in and the composed transform around the loop is not the identity it must
///   be. A cycle is only reported when its edges are all valid at once; a rig that legitimately
///   reverses a parent/child relation in a *later* time window is not a loop, and reporting it as
///   one would flag honest data.
///
/// Only ambiguity, never disagreement in the numbers: two frames related by two chains whose poses
/// differ by a millimetre is a calibration-quality judgment this does not make. The defect here is
/// that the question has more than one answer at all.
fn ambiguous_calibration(dataset: &Dataset) -> Vec<String> {
    let Some(calibration) = &dataset.calibration else {
        return Vec::new();
    };
    let transforms = calibration.transforms.as_slice();
    if transforms.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();

    // A frame with two parents over overlapping validity. Grouped by child so one mis-parented
    // frame is one sentence however many parents claim it.
    let mut by_child: HashMap<&str, Vec<&Transform>> = HashMap::new();
    for t in transforms {
        by_child.entry(&t.child_frame).or_default().push(t);
    }
    let mut multi_parent: Vec<(&str, Vec<&str>)> = Vec::new();
    for (child, edges) in &by_child {
        let conflicting = parents_claiming_at_once(edges);
        if !conflicting.is_empty() {
            multi_parent.push((child, conflicting));
        }
    }
    multi_parent.sort();
    for (child, parents) in multi_parent {
        // Bounded for the same reason the cycle rendering is: two or three claimants is the real
        // defect and naming them is the remedy, but the number of parents a file may name for one
        // frame is the file's choice, and an unbounded list would reach every renderer and the
        // signed certificate. The count is always exact; only the enumeration is trimmed.
        const MAX_NAMED: usize = 8;
        let named = if parents.len() > MAX_NAMED {
            format!(
                "{}, and {} more",
                parents[..MAX_NAMED].join(", "),
                parents.len() - MAX_NAMED
            )
        } else {
            parents.join(", ")
        };
        out.push(format!(
            "frame `{child}` is given {} different parents at the same time ({named}) — its place \
             on the rig depends on which chain a consumer happens to resolve",
            parents.len(),
        ));
    }

    // A directed cycle, all of whose edges are valid at once.
    if let Some(cycle) = tf_directed_cycle(transforms) {
        // A real rig's loop is three or four frames and naming all of them is the whole remedy. The
        // loop's length is the file's choice, though, so the rendering is bounded: a 100k-frame
        // chain closing on itself would otherwise put a megabyte of frame names into one finding
        // message, which every downstream renderer — terminal, JSON, SARIF, the certificate — then
        // carries. The elision says what it dropped rather than trailing off.
        const MAX_NAMED: usize = 8;
        let rendered = if cycle.len() > MAX_NAMED {
            format!(
                "{} → … → {} ({} frames in the loop)",
                cycle[..MAX_NAMED - 1].join(" → "),
                cycle[cycle.len() - 1],
                // The entry frame is repeated at the end to close the loop, so the number of
                // distinct frames is one fewer than the names rendered.
                cycle.len() - 1
            )
        } else {
            cycle.join(" → ")
        };
        out.push(format!(
            "the transform tree contains a cycle ({rendered}) — it has no root frame, so there is \
             nothing the rig is expressed in"
        ));
    }
    out
}

/// The frames of one directed cycle in the transform tree (repeating the entry frame at the end), or
/// `None` when the tree is acyclic. Only cycles whose edges are **pairwise valid at the same time**
/// are returned; a parent/child relation that reverses between disjoint validity windows is a
/// recalibration, not a loop.
fn tf_directed_cycle(transforms: &[Transform]) -> Option<Vec<String>> {
    let mut edges: HashMap<&str, Vec<&Transform>> = HashMap::new();
    let mut frames: BTreeSet<&str> = BTreeSet::new();
    for t in transforms {
        edges.entry(&t.parent_frame).or_default().push(t);
        frames.insert(&t.parent_frame);
        frames.insert(&t.child_frame);
    }

    // Iterative DFS carrying the edge path, so a found cycle can be checked for simultaneity and
    // named. `state`: absent = unvisited, false = on the current path, true = finished.
    let mut state: HashMap<&str, bool> = HashMap::new();
    for &root in &frames {
        if state.contains_key(root) {
            continue;
        }
        let mut path: Vec<&Transform> = Vec::new();
        // (frame, index of the next outgoing edge to try)
        let mut stack: Vec<(&str, usize)> = vec![(root, 0)];
        state.insert(root, false);
        while let Some((frame, next)) = stack.last_mut() {
            let frame = *frame;
            let outgoing = edges.get(frame).map(|v| v.as_slice()).unwrap_or(&[]);
            if *next >= outgoing.len() {
                state.insert(frame, true);
                stack.pop();
                path.pop();
                continue;
            }
            let edge = outgoing[*next];
            *next += 1;
            let child = edge.child_frame.as_str();
            match state.get(child) {
                Some(false) => {
                    // Back edge: the cycle is the path from `child` onward, plus this edge.
                    let start = path
                        .iter()
                        .position(|e| e.parent_frame == child)
                        .unwrap_or(0);
                    let mut loop_edges: Vec<&Transform> = path[start..].to_vec();
                    loop_edges.push(edge);
                    // Intervals on a line that overlap pairwise share a common point, so "every
                    // edge of this loop is valid at once" is exactly `max(start) <= min(end)` — one
                    // linear pass rather than a comparison of every pair. The distinction matters
                    // because a file chooses the loop's length: a chain of 100k mount frames closing
                    // on itself is a legal input, and the pairwise form would spend 5e9 comparisons
                    // on it.
                    let latest_start = loop_edges
                        .iter()
                        .map(|e| e.valid_from.unwrap_or(i64::MIN))
                        .max()
                        .unwrap_or(i64::MIN);
                    let earliest_end = loop_edges
                        .iter()
                        .map(|e| e.valid_to.unwrap_or(i64::MAX))
                        .min()
                        .unwrap_or(i64::MAX);
                    let simultaneous = latest_start <= earliest_end;
                    if simultaneous {
                        let mut names: Vec<String> =
                            loop_edges.iter().map(|e| e.parent_frame.clone()).collect();
                        names.push(child.to_string());
                        return Some(names);
                    }
                }
                Some(true) => {}
                None => {
                    state.insert(child, false);
                    path.push(edge);
                    stack.push((child, 0));
                }
            }
        }
    }
    None
}

/// How many distinct physical cameras an episode carries, or `None` when that cannot be counted.
///
/// A camera is a device, not a topic. One camera is routinely published more than once in a single
/// bag — `image_raw` beside a `compressed` republication, or a rectified stream beside the raw one —
/// and counting topics would report a rig as short of intrinsics because it published its cameras
/// twice. The coordinate frame is what identifies the device: every encoding of one camera's output
/// carries that camera's `frame_id`.
///
/// Returns `None` when any camera stream declares no frame. The count would then be a guess, and
/// guessing high is what produces the accusation this exists to avoid — the undeclared frame is
/// itself already reported, by `AUTONOMY.SENSOR_FRAME_UNDECLARED`.
fn distinct_cameras(ep: &Episode) -> Option<usize> {
    let mut frames: BTreeSet<&str> = BTreeSet::new();
    for stream in ep.streams.iter().filter(|s| s.modality == Modality::Video) {
        frames.insert(stream.frame_id.as_deref()?);
    }
    Some(frames.len())
}

/// The distinct parent frames that claim one child over a *shared* instant, sorted; empty when no
/// two of `edges` name different parents at the same time.
///
/// A sweep over interval endpoints rather than a comparison of every pair. The pairwise form is the
/// obvious one and is quadratic in the number of edges naming a single child — a number the input
/// file chooses, since nothing caps how many transforms a log may carry and an adapter keys them by
/// `(parent, child)`, so a million distinct parents for one frame all survive ingest. That is a
/// hang, not a finding, and on a check meant to protect against a malformed rig it would be reached
/// by exactly the malformed rigs it exists for. This is `O(k log k)` and answers the same question
/// exactly — no sampling, no cap, nothing skipped.
fn parents_claiming_at_once<'a>(edges: &[&'a Transform]) -> Vec<&'a str> {
    // Fast path: one parent can never conflict with itself, whatever its validity ranges.
    let distinct: BTreeSet<&str> = edges.iter().map(|t| t.parent_frame.as_str()).collect();
    if distinct.len() < 2 {
        return Vec::new();
    }
    // Endpoint events: `+1` at the start of a validity range, `-1` just past its end. An open bound
    // is the whole timeline. Ends are ordered before starts at the same instant only if they do not
    // touch — a range ending at `t` and one starting at `t` *do* overlap (both are valid at `t`), so
    // the close event is placed at `t + 1` and starts sort first at equal keys.
    let mut events: Vec<(i64, i8, &str)> = Vec::with_capacity(edges.len() * 2);
    for t in edges {
        let from = t.valid_from.unwrap_or(i64::MIN);
        let to = t.valid_to.unwrap_or(i64::MAX);
        if from > to {
            continue; // an empty range claims nothing
        }
        events.push((from, 1, t.parent_frame.as_str()));
        events.push((to.saturating_add(1), -1, t.parent_frame.as_str()));
    }
    // Closes sort *before* opens at the same key. The close was already pushed one tick past the
    // range's last valid instant, so a close landing on key `t` means the range ended at `t - 1` and
    // genuinely does not meet a range opening at `t`. Ordering it the other way round reports every
    // honest recalibration — two windows that abut — as a frame with two parents.
    events.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then(a.2.cmp(b.2)));

    let mut active: HashMap<&str, usize> = HashMap::new();
    let mut distinct_active = 0usize;
    for (_, delta, parent) in events {
        if delta > 0 {
            let n = active.entry(parent).or_insert(0);
            *n += 1;
            if *n == 1 {
                distinct_active += 1;
            }
            if distinct_active >= 2 {
                // Report every parent that ever claims this child, not only the two that happened to
                // collide first: a reader reconciling the frame needs the full list of claimants.
                return distinct.into_iter().collect();
            }
        } else if let Some(n) = active.get_mut(parent) {
            *n -= 1;
            if *n == 0 {
                active.remove(parent);
                distinct_active -= 1;
            }
        }
    }
    Vec::new()
}

/// The frames reachable from *any* of `starts`, in one walk.
///
/// [`tf_reachable_from_any`] visits a whole connected component per call, so asking it once per camera
/// re-walks the same tree for every camera on the rig — the product of two counts the input file
/// chooses. A multi-source breadth-first walk answers the same question in one pass over the tree.
fn tf_reachable_from_any<'a>(
    transforms: &'a [Transform],
    starts: &BTreeSet<&'a str>,
) -> HashSet<&'a str> {
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut known: HashSet<&str> = HashSet::new();
    for t in transforms {
        adj.entry(&t.parent_frame).or_default().push(&t.child_frame);
        adj.entry(&t.child_frame).or_default().push(&t.parent_frame);
        known.insert(&t.parent_frame);
        known.insert(&t.child_frame);
    }
    let mut seen: HashSet<&str> = HashSet::new();
    let mut stack: Vec<&str> = Vec::new();
    for start in starts {
        // Only frames the tree actually mentions are starting points; a camera stamping a frame the
        // tree never names anchors nothing, exactly as the per-camera form behaved.
        if let Some(&start) = known.get(start) {
            if seen.insert(start) {
                stack.push(start);
            }
        }
    }
    while let Some(frame) = stack.pop() {
        if let Some(neighbors) = adj.get(frame) {
            for &n in neighbors {
                if seen.insert(n) {
                    stack.push(n);
                }
            }
        }
    }
    seen
}

/// A sorted, bounded rendering of a frame list for a finding message.
///
/// A rig has a handful of cameras and naming them is the whole point of the message. How many an
/// input file may declare is not bounded, though, and an unbounded list reaches the terminal, the
/// JSON, the SARIF and the signed certificate — the same reason the ambiguity findings bound theirs.
/// The count stays exact; only the enumeration is trimmed.
fn render_frame_list(frames: &BTreeSet<&str>) -> String {
    const MAX_NAMED: usize = 8;
    if frames.len() <= MAX_NAMED {
        return frames.iter().copied().collect::<Vec<_>>().join(", ");
    }
    format!(
        "{}, and {} more",
        frames
            .iter()
            .copied()
            .take(MAX_NAMED)
            .collect::<Vec<_>>()
            .join(", "),
        frames.len() - MAX_NAMED
    )
}

/// **What a sensor said about its own byte order.** A `sensor_msgs/Image` and a
/// `sensor_msgs/PointCloud2` each carry an `is_bigendian` flag, and it is the one field in the
/// message that says how the bulk blob behind it must be read.
///
/// Almost nothing reads it. `numpy.frombuffer`, most Python bag tooling and PCL's default readers
/// reinterpret the payload in the host's order, which on every machine anyone trains on is
/// little-endian. A big-endian payload decoded that way does not fail: it produces values that are
/// wrong by byte-swapping — a 16-bit depth frame reading 0x0102 where the sensor wrote 0x0201, a
/// point cloud whose coordinates are off by orders of magnitude in a pattern that looks like noise.
/// Nothing else in the dataset differs. The schema, the dimensions, the frame count, the cadence and
/// the byte count are identical to a little-endian recording of the same scene, which is why this
/// has to be read from the declaration rather than inferred from anything else.
///
/// Veridex never opens the blob, so it reports **what the dataset said**, not what the bytes are:
/// `AUTONOMY.BIG_ENDIAN_PAYLOAD` names a stream whose messages all declared big-endian, and
/// `AUTONOMY.MIXED_BYTE_ORDER` names one whose messages disagree with each other — which is the
/// worse fault, because no single rule reads such a stream correctly and a consumer that honors the
/// flag and one that ignores it will each get part of it right.
///
/// Silent on the common case, which is every message declaring little-endian: that is what a ROS
/// driver on any ordinary machine publishes, and a finding there would fire on every honest dataset.
/// Silent too for every schema that carries no such flag, and for a run that did not open the
/// bodies — `autonomy.message-decode` discloses that, and this check says nothing about a stream it
/// could not read.
pub struct DeclaredByteOrder;

impl Check for DeclaredByteOrder {
    fn id(&self) -> &'static str {
        "autonomy.declared-byte-order"
    }
    fn finding_codes(&self) -> &'static [&'static str] {
        &["AUTONOMY.BIG_ENDIAN_PAYLOAD", "AUTONOMY.MIXED_BYTE_ORDER"]
    }
    fn title(&self) -> &'static str {
        "Declared payload byte order"
    }
    fn category(&self) -> Category {
        Category::Autonomy
    }
    fn default_severity(&self) -> Severity {
        Severity::Warning
    }
    fn scope(&self) -> Scope {
        Scope::Stream
    }
    fn version(&self) -> &'static str {
        "1"
    }
    fn run(&self, dataset: &Dataset) -> Vec<Finding> {
        let mut findings = Vec::new();
        for ep in &dataset.episodes {
            for stream in &ep.streams {
                let Some(order) = stream.observed_byte_order else {
                    continue;
                };
                let at = || Location::Stream {
                    episode: ep.index,
                    stream: stream.name.clone(),
                };
                if order.mixed() {
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Error,
                            at(),
                            "AUTONOMY.MIXED_BYTE_ORDER",
                            format!(
                                "episode {}: stream `{}` declares big-endian payload bytes in {} of \
                                 its {} message(s) and little-endian in the rest — the same stream, \
                                 two byte orders",
                                ep.index, stream.name, order.big_endian, order.message_count
                            ),
                        )
                        .with_risk(
                            "No single rule reads this stream correctly. A consumer that honors the \
                             flag decodes every message right and one that ignores it decodes the \
                             little-endian ones right — so the same loader produces a mixture of \
                             correct values and byte-swapped ones, from frames that are otherwise \
                             indistinguishable. It is usually two producers merged into one topic, \
                             or a publisher that set the field from uninitialized memory.",
                        )
                        .with_remedy(
                            "Find where the messages come from: a merged recording needs the two \
                             sources separated, and a publisher that varies the flag per message is \
                             not setting it deliberately. Re-export the stream with one declared \
                             byte order.",
                        ),
                    );
                } else if order.all_big_endian() {
                    findings.push(
                        Finding::new(
                            self.id(),
                            Category::Autonomy,
                            Severity::Warning,
                            at(),
                            "AUTONOMY.BIG_ENDIAN_PAYLOAD",
                            format!(
                                "episode {}: stream `{}` declares big-endian payload bytes in all \
                                 {} of its message(s)",
                                ep.index, stream.name, order.message_count
                            ),
                        )
                        .with_risk(
                            "The flag is the only field that says how the payload must be read, and \
                             almost nothing reads it: `numpy.frombuffer`, most Python bag tooling \
                             and PCL's default readers reinterpret the bytes in the host's order, \
                             which is little-endian on every machine anyone trains on. A big-endian \
                             payload decoded that way does not fail — it yields byte-swapped values, \
                             and the schema, dimensions, frame count and cadence are identical to a \
                             little-endian recording of the same scene.",
                        )
                        .with_remedy(
                            "Check what wrote this stream. A big-endian declaration from a \
                             little-endian host is a publisher bug and the payload is really \
                             little-endian; a genuinely big-endian payload needs either a byte swap \
                             at export or a loader that honors the flag. Veridex reads the \
                             declaration and never the payload, so it cannot tell you which of the \
                             two you have.",
                        ),
                    );
                }
            }
        }
        findings
    }
}

/// Population coefficient of variation (std / mean); 0 for an empty or zero-mean sample.
pub(super) fn coefficient_of_variation(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    if mean <= 0.0 {
        return 0.0;
    }
    let variance = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / values.len() as f64;
    variance.sqrt() / mean
}
