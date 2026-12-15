//! One dispatch from a serialized ROS message body to the CDM, shared by every reader that carries
//! ROS messages: the MCAP adapter, both rosbag2 storage plugins, and the ROS 1 bag reader.
//!
//! It existed twice before this module — inline in the MCAP adapter's ingest loop, and as
//! `rosbag2::decode_body` — two hand-written chains over the same list of message types. A decoder
//! added to one and missed in the other is a stream measured through one container and merely
//! fingerprinted through the other: the same rig grading differently because of how it was
//! recorded, which is the one thing a cross-format verifier must not do. There is one chain now,
//! and the encoding a body is in is a parameter of it rather than a reason to write it again.

use std::collections::BTreeMap;

use crate::cdm::{CameraIntrinsics, EgoPose, PointField, Transform};

use super::cdr::Encoding;

/// Everything one message body can contribute to, borrowed field by field.
///
/// Some of it belongs to the stream the message was recorded on (its point layout, its measured
/// values) and some to the recording as a whole (the rig's calibration, the ego trajectory), and
/// the two live in different places in every caller. Borrowing each one separately is what lets a
/// single dispatch write to both without the callers having to hold them in one structure.
pub(crate) struct BodyTargets<'a> {
    /// Per-point field layout, from the first `PointCloud2` on this stream that decoded.
    pub point_fields: &'a mut Option<Vec<PointField>>,
    pub point_counts: &'a mut super::cdr::PointCountAccum,
    /// What the rig's components said about their own health, from a `DiagnosticArray`.
    pub diagnostics: &'a mut super::cdr::DiagnosticAccum,
    pub image_dims: &'a mut super::cdr::ImageDimAccum,
    /// What the stream's messages declared about the byte order of their own payload — the `Image`
    /// and `PointCloud2` `is_bigendian` flag, which says how the bulk blob must be read.
    pub byte_order: &'a mut super::cdr::ByteOrderAccum,
    pub fix_availability: &'a mut super::cdr::FixAvailabilityAccum,
    /// Per-window travel from the same `NavSatFix` bodies — distances, never positions.
    pub gnss_travel: &'a mut super::cdr::GnssTravelAccum,
    /// Per-window rotation from the same stream's `Imu` bodies.
    pub imu_rotation: &'a mut super::cdr::ImuRotationAccum,
    pub values: &'a mut super::stats::StreamValues,
    /// The ego trajectory, kept apart per odometry topic until the recording has been read.
    pub ego: &'a mut EgoSources,
    pub intrinsics: &'a mut BTreeMap<String, CameraIntrinsics>,
    pub transforms: &'a mut BTreeMap<(String, String), Transform>,
    pub moved_frames: &'a mut super::cdr::MovingFrames,
}

/// The ego trajectory as the recording's odometry topics gave it, one account per topic.
///
/// A rig commonly publishes more than one `Odometry`: the wheel odometry in `odom`, a localizer's
/// fused estimate in `map`, an INS's own solution, a GNSS position recast as odometry. Each is the
/// vehicle's motion, but in its own frame and from its own origin. Pooled into one list and sorted
/// by time they interleave, and the trajectory jumps between them on every other sample: one real
/// shuttle bag read that way "moved" at 64,000 km/s and "turned" 24,000 degrees in ten seconds.
/// The CDM holds one trajectory, so one account is kept whole and the others are disclosed.
#[derive(Debug, Default)]
pub(crate) struct EgoSources {
    /// Per topic: its poses in arrival order, and the body frame its first message named.
    by_topic: BTreeMap<String, EgoAccount>,
}

/// One odometry topic's poses, and the body frame its first message named.
type EgoAccount = (Vec<EgoPose>, Option<String>);

impl EgoSources {
    pub(crate) fn push(&mut self, topic: &str, pose: EgoPose, frame: Option<String>) {
        let (poses, first_frame) = self.by_topic.entry(topic.to_string()).or_default();
        poses.push(pose);
        if first_frame.is_none() {
            *first_frame = frame;
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.by_topic.is_empty()
    }

    /// The trajectory, ordered by time; the body frame it is of; and, when other odometry topics
    /// were set aside, the note that says which.
    ///
    /// The trajectory is what relates the vehicle to the sensors mounted on it, so an account of a
    /// body the rig's transform tree names (`transforms`, as parent→child edges) is preferred. Among
    /// those, or among all when none is, the topic with the most poses is kept — the densest account
    /// of the motion — and a tie goes to the first topic by name, so the choice does not depend on
    /// the order the recording was read in.
    pub(crate) fn finish<'t>(
        self,
        transforms: impl IntoIterator<Item = &'t (String, String)>,
    ) -> (
        Option<Vec<EgoPose>>,
        Option<String>,
        Option<super::UnmappedField>,
    ) {
        let mut sources: Vec<(String, EgoAccount)> = self.by_topic.into_iter().collect();
        let named: std::collections::BTreeSet<&str> = transforms
            .into_iter()
            .flat_map(|(parent, child)| [parent.as_str(), child.as_str()])
            .collect();
        let placed = |frame: &Option<String>| frame.as_deref().is_some_and(|f| named.contains(f));
        // Stable over a list already in name order, so equal keys keep their name order.
        sources.sort_by(|a, b| {
            placed(&b.1 .1)
                .cmp(&placed(&a.1 .1))
                .then(b.1 .0.len().cmp(&a.1 .0.len()))
        });
        let mut sources = sources.into_iter();
        let Some((kept, (mut poses, frame))) = sources.next() else {
            return (None, None, None);
        };
        poses.sort_by_key(|p| p.ts);
        let others: Vec<String> = sources
            .map(|(topic, (p, _))| format!("`{topic}` ({} poses)", p.len()))
            .collect();
        let note = (!others.is_empty()).then(|| super::UnmappedField {
            source_path: "Odometry".into(),
            note: format!(
                "{} other odometry topic(s) were not read as the ego trajectory: {}. The CDM holds \
                 one trajectory, and accounts from different sources — each in its own frame, from \
                 its own origin — interleaved into it would read as the vehicle jumping between \
                 them. `{kept}` was kept ({} poses{}).",
                others.len(),
                others.join(", "),
                poses.len(),
                match &frame {
                    Some(f) if named.contains(f.as_str()) => {
                        format!(", of `{f}`, which the transform tree places")
                    }
                    _ => String::new(),
                }
            ),
        });
        (Some(poses), frame, note)
    }
}

/// Decode one message body into the autonomy CDM, returning whether the body decoded — or `None`
/// for a schema there is no typed decoder for, whose body nothing tried to read.
///
/// `enc` is the wire encoding the container recorded: CDR for a ROS 2 recording, ROS 1 for a `.bag`.
/// The message types, and everything read out of them, are the same either way.
///
/// The three-way return is what [`super::cdr::BodyDecodeAccum`] records. Each decoder here is
/// strict — it yields a reading only once the body's own invariants prove it is the message it
/// claims to be — and the failures have to be counted, not dropped: everything derived from the
/// bodies is otherwise summarized from whichever ones survived the recording and reported as a
/// property of the stream.
pub(crate) fn decode_body(
    t: &mut BodyTargets<'_>,
    enc: Encoding,
    ros_type: &str,
    topic: &str,
    data: &[u8],
    ts: i64,
) -> Option<bool> {
    // The rig reporting on itself, rather than on the world. Tried first because a diagnostics
    // topic's name says nothing about its schema (`/diagnostics`, `/diagnostics_agg`, and whatever
    // a team called theirs), so only the schema identifies it.
    if super::mcap::schema_is(ros_type, "DiagnosticArray") {
        return match super::cdr::decode_diagnostic_array(data, enc) {
            Some(statuses) => {
                t.diagnostics.observe(&statuses);
                Some(true)
            }
            None => Some(false),
        };
    }
    // The raw bus, carried as a topic. Its payload means nothing without a database, but its error
    // frames are the controller reporting the bus failing, and they are graded where the rig's
    // other reports about itself are.
    if super::cdr::is_can_frame_schema(ros_type) {
        return match super::cdr::decode_can_frame(data, enc) {
            Some(frame) => {
                t.diagnostics.observe_can_frame(&frame);
                Some(true)
            }
            None => Some(false),
        };
    }
    if super::mcap::schema_is(ros_type, "PointCloud2") {
        if t.point_fields.is_none() {
            *t.point_fields = super::cdr::decode_point_cloud2_fields(data, enc);
        }
        // Per message, unlike the layout above: the layout is a property of the stream and the
        // first message settles it, while whether a sweep held any points is a property of each
        // message and only the messages can settle it.
        match super::cdr::decode_point_cloud2_point_count(data, enc) {
            Some(body) => {
                t.point_counts.observe(body.points);
                t.byte_order.observe(body.big_endian);
                Some(true)
            }
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "Twist")
        || super::mcap::schema_is(ros_type, "TwistStamped")
    {
        // A mobile base's action channel. `/cmd_vel` is to a base what `/joint_states` is to an arm,
        // and a commanded velocity pinned at its rail is exactly what the statistical family exists
        // to catch on an actuator.
        match super::cdr::decode_twist_values(
            data,
            enc,
            super::mcap::schema_is(ros_type, "TwistStamped"),
        ) {
            Some(values) => {
                t.values.push_fixed(&values, &super::cdr::TWIST_DIM_NAMES);
                Some(true)
            }
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "Wrench")
        || super::mcap::schema_is(ros_type, "WrenchStamped")
    {
        // A manipulation recording's contact channel, and the same shape as a `Twist`.
        match super::cdr::decode_wrench_values(
            data,
            enc,
            super::mcap::schema_is(ros_type, "WrenchStamped"),
        ) {
            Some(values) => {
                t.values.push_fixed(&values, &super::cdr::WRENCH_DIM_NAMES);
                Some(true)
            }
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "MagneticField") {
        // The third instrument in the IMU package, and the one heading is estimated from.
        match super::cdr::decode_magnetic_field(data, enc) {
            Some(values) => {
                t.values
                    .push_fixed(&values, &super::cdr::MAGNETIC_FIELD_DIM_NAMES);
                Some(true)
            }
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "PoseStamped")
        || super::mcap::schema_is(ros_type, "PoseWithCovarianceStamped")
    {
        // A localizer's output. Graded as values, never promoted to the ego trajectory: the schema
        // says it is a pose, not whose.
        match super::cdr::decode_pose_values(
            data,
            enc,
            super::mcap::schema_is(ros_type, "PoseWithCovarianceStamped"),
        ) {
            Some(values) => {
                t.values.push_fixed(&values, &super::cdr::POSE_DIM_NAMES);
                Some(true)
            }
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "PointStamped") {
        match super::cdr::decode_point_stamped(data, enc) {
            Some(values) => {
                t.values.push_fixed(&values, &super::cdr::POINT_DIM_NAMES);
                Some(true)
            }
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "BatteryState") {
        // A pack states its own health in its data message, and its readings are what a robot's
        // runtime depends on.
        match super::cdr::decode_battery_state(data, enc) {
            Some(battery) => {
                if let Some(values) = &battery.values {
                    t.values.push_fixed(values, &super::cdr::BATTERY_DIM_NAMES);
                }
                t.diagnostics.observe_battery(&battery);
                Some(true)
            }
            None => Some(false),
        }
    } else if let Some(name) = super::cdr::scalar_measurement_name(ros_type) {
        // Four schemas, one layout: a header, the reading, and its variance.
        match super::cdr::decode_scalar_measurement(data, enc) {
            Some(value) => {
                t.values.push_fixed(&[Some(value)], &[name]);
                Some(true)
            }
            None => Some(false),
        }
    } else if let Some(decoded) = super::cdr::decode_std_float(ros_type, data, enc) {
        // A bare number on a topic: a speed, a steering angle, a battery voltage.
        match decoded {
            Some(value) => {
                t.values.push_fixed(&[Some(value)], &["data"]);
                Some(true)
            }
            None => Some(false),
        }
    } else if let Some(decoded) = super::cdr::decode_std_float_array(ros_type, data, enc) {
        // A vector the message does not name: a drive command's speed and steering, say.
        match decoded {
            Some(values) => {
                if !values.is_empty() && values.len() <= super::cdr::MAX_ARRAY_DIMS {
                    t.values.push_array(&values);
                }
                Some(true)
            }
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "Range") {
        // A reading the rangefinder's own window disowns is "nothing there", not a distance.
        match super::cdr::decode_range_value(data, enc) {
            Some(value) => {
                t.values.push_fixed(&[value], &["range"]);
                Some(true)
            }
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "LaserScan") {
        // A planar scanner's returns feed the same density summary a 3-D cloud's points do: the
        // fault is the same one, and a `LaserScan` is what most mobile robots publish.
        match super::cdr::decode_laser_scan_returns(data, enc) {
            Some(n) => {
                t.point_counts.observe(n);
                Some(true)
            }
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "CompressedImage") {
        // Most real bags record their cameras compressed, and without this a
        // `/camera/image_raw/compressed` topic went unmeasured while the raw topic beside it was
        // graded — the same dead camera caught on one spelling of the topic and not the other.
        // Only the codec's own frame header is read; no pixel is decoded.
        match super::cdr::decode_compressed_image_dimensions(data, enc) {
            Some(Some((w, h))) => {
                t.image_dims.observe(w, h);
                Some(true)
            }
            // A `CompressedImage` in a codec this reader has no header parser for. Nothing was
            // tried, so this is not a body that failed — it is a schema with no decoder, and the
            // image rules abstain on the stream out loud.
            Some(None) => None,
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "Image") {
        // The camera counterpart of the point count above, and there for the same fault: a driver
        // that lost its sensor keeps publishing well-formed frames at its configured rate with no
        // pixels in them. Read from the message's own `height`/`width`; the pixel blob is never
        // opened.
        match super::cdr::decode_image_dimensions(data, enc) {
            Some(body) => {
                t.image_dims.observe(body.width, body.height);
                // What the frame said about its own pixel byte order. Counted here rather than in
                // the dimension accumulator because it is a different kind of fact: the sizes are
                // what the frame holds, the flag is how a consumer must read it.
                t.byte_order.observe(body.big_endian);
                Some(true)
            }
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "CameraInfo") {
        match super::cdr::decode_camera_info(data, enc, topic) {
            Some(ci) => {
                // First successfully-decoded intrinsics per camera topic wins.
                t.intrinsics.entry(topic.to_string()).or_insert(ci);
                Some(true)
            }
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "Odometry") {
        match super::cdr::decode_odometry(data, enc) {
            Some(sample) => {
                t.ego.push(
                    topic,
                    EgoPose {
                        ts,
                        pose: sample.pose,
                    },
                    sample.child_frame,
                );
                // The ego's own velocity, where the message carries it: a vehicle's speed and yaw
                // rate are measurements, and this stream had none to grade.
                if let Some(twist) = sample.twist {
                    t.values.push_fixed(&twist, &super::cdr::TWIST_DIM_NAMES);
                }
                Some(true)
            }
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "JointState") {
        // The one message whose entire payload is the measurement: a handful of joint angles.
        // Measuring them is what lets the statistical family grade an arm recorded to a bag.
        match super::cdr::decode_joint_state(data, enc) {
            Some(sample) => {
                t.values.push_joint_state(sample);
                Some(true)
            }
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "JointTrajectory") {
        // An arm's action channel. Only the first point — the setpoint commanded now — is graded;
        // the rest is the planner's intent, which the robot may never have executed.
        match super::cdr::decode_joint_trajectory(data, enc) {
            Some(setpoint) => {
                if let Some(sample) = setpoint {
                    t.values.push_joint_state(sample);
                }
                Some(true)
            }
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "Imu") {
        // Thirty-seven doubles and no bulk payload: an IMU message is entirely its own
        // measurement. Slots a `-1` covariance declares absent are held out, not read as zeros.
        match super::cdr::decode_imu_values(data, enc) {
            Some(values) => {
                t.imu_rotation.observe(ts, &values);
                t.values.push_fixed(&values, &super::cdr::IMU_DIM_NAMES);
                Some(true)
            }
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "NavSatFix") {
        // The last AV message body that went unread. A GNSS stream was fingerprinted rather than
        // measured, so a receiver frozen at one fix, publishing NaNs, or railed at a coordinate
        // limit reported nothing — while the same faults on the IMU beside it were caught. A
        // message declaring no fix carries fields the driver left behind, not a position.
        match super::cdr::decode_nav_sat_fix(data, enc) {
            Some(sample) => {
                t.fix_availability.observe(&sample);
                t.gnss_travel.observe(ts, &sample);
                if let super::cdr::NavSatSample::Fix(values) = sample {
                    t.values
                        .push_fixed(&values, &super::cdr::NAV_SAT_FIX_DIM_NAMES);
                }
                Some(true)
            }
            None => Some(false),
        }
    } else if super::mcap::schema_is(ros_type, "TFMessage") {
        match super::cdr::decode_tf_message(data, enc) {
            Some(edges) => {
                for edge in edges {
                    super::cdr::insert_transform(t.transforms, t.moved_frames, edge);
                }
                Some(true)
            }
            None => Some(false),
        }
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One field of a ROS message, written independently of how it is encoded.
    ///
    /// The point of the tests below is that a decoder reads the *same message* out of either
    /// encoding, so each fixture is described once and rendered twice. Writing the two by hand would
    /// let a fixture drift into describing two different messages, which is the one way this test
    /// could pass while the claim it guards is false.
    enum F<'a> {
        U8(u8),
        U32(u32),
        F32(f32),
        F64(f64),
        Str(&'a str),
        /// A `std_msgs/Header`: the ROS 1 `seq` where there is one, the stamp, and the frame.
        Header(&'a str),
        /// `n` bytes of payload — a cloud's points, an image's pixels. Never interpreted.
        Bytes(usize),
    }

    /// Render one message in `enc`.
    ///
    /// CDR aligns every primitive to its own size from the start of the body, counts a string's NUL
    /// in its length, and opens with a four-byte encapsulation header. ROS 1 does none of that and
    /// puts a `uint32 seq` in front of every header. Both are written here from the specifications,
    /// not from the reader.
    fn render(fields: &[F], enc: Encoding) -> Vec<u8> {
        let mut buf: Vec<u8> = match enc {
            Encoding::Cdr => vec![0x00, 0x01, 0x00, 0x00],
            Encoding::Ros1 => Vec::new(),
        };
        let origin = buf.len();
        let align = |buf: &mut Vec<u8>, n: usize| {
            if enc == Encoding::Cdr {
                while (buf.len() - origin) % n != 0 {
                    buf.push(0);
                }
            }
        };
        let put = |buf: &mut Vec<u8>, f: &F| match f {
            F::U8(v) => buf.push(*v),
            F::U32(v) => {
                align(buf, 4);
                buf.extend_from_slice(&v.to_le_bytes());
            }
            F::F32(v) => {
                align(buf, 4);
                buf.extend_from_slice(&v.to_le_bytes());
            }
            F::F64(v) => {
                align(buf, 8);
                buf.extend_from_slice(&v.to_le_bytes());
            }
            F::Str(s) => {
                align(buf, 4);
                let len = match enc {
                    Encoding::Cdr => s.len() + 1,
                    Encoding::Ros1 => s.len(),
                };
                buf.extend_from_slice(&(len as u32).to_le_bytes());
                buf.extend_from_slice(s.as_bytes());
                if enc == Encoding::Cdr {
                    buf.push(0);
                }
            }
            F::Header(frame) => {
                if enc == Encoding::Ros1 {
                    buf.extend_from_slice(&7u32.to_le_bytes()); // seq
                }
                align(buf, 4);
                buf.extend_from_slice(&1_767_225_600u32.to_le_bytes()); // stamp.sec
                align(buf, 4);
                buf.extend_from_slice(&250_000_000u32.to_le_bytes()); // stamp.nanosec
                let len = match enc {
                    Encoding::Cdr => frame.len() + 1,
                    Encoding::Ros1 => frame.len(),
                };
                align(buf, 4);
                buf.extend_from_slice(&(len as u32).to_le_bytes());
                buf.extend_from_slice(frame.as_bytes());
                if enc == Encoding::Cdr {
                    buf.push(0);
                }
            }
            F::Bytes(n) => buf.extend(std::iter::repeat_n(0x5au8, *n)),
        };
        for f in fields {
            put(&mut buf, f);
        }
        buf
    }

    /// Everything one body contributed, as text — the comparison the parity assertion makes.
    #[derive(Default)]
    struct Sink {
        point_fields: Option<Vec<PointField>>,
        diagnostics: super::super::cdr::DiagnosticAccum,
        point_counts: super::super::cdr::PointCountAccum,
        image_dims: super::super::cdr::ImageDimAccum,
        byte_order: super::super::cdr::ByteOrderAccum,
        fix_availability: super::super::cdr::FixAvailabilityAccum,
        gnss_travel: super::super::cdr::GnssTravelAccum,
        imu_rotation: super::super::cdr::ImuRotationAccum,
        values: super::super::stats::StreamValues,
        ego: EgoSources,
        intrinsics: BTreeMap<String, CameraIntrinsics>,
        transforms: BTreeMap<(String, String), Transform>,
        moved_frames: super::super::cdr::MovingFrames,
    }

    impl Sink {
        fn decode(&mut self, ros_type: &str, data: &[u8], enc: Encoding) -> Option<bool> {
            decode_body(
                &mut BodyTargets {
                    point_fields: &mut self.point_fields,
                    diagnostics: &mut self.diagnostics,
                    point_counts: &mut self.point_counts,
                    image_dims: &mut self.image_dims,
                    byte_order: &mut self.byte_order,
                    fix_availability: &mut self.fix_availability,
                    gnss_travel: &mut self.gnss_travel,
                    imu_rotation: &mut self.imu_rotation,
                    values: &mut self.values,
                    ego: &mut self.ego,
                    intrinsics: &mut self.intrinsics,
                    transforms: &mut self.transforms,
                    moved_frames: &mut self.moved_frames,
                },
                enc,
                ros_type,
                "/topic",
                data,
                1_767_225_600_250_000_000,
            )
        }

        /// What the body left behind, rendered so two runs can be compared exactly.
        fn summary(self) -> String {
            let measured = self.values.finish();
            let (poses, frame, _) = self.ego.finish(self.transforms.keys());
            format!(
                "fields={:?} points={:?} images={:?} fix={:?} health={:?} values={:?} poses={:?} frame={:?} intrinsics={:?} transforms={:?}",
                self.point_fields,
                self.point_counts.finish(),
                self.image_dims.finish(),
                self.fix_availability.finish(),
                self.diagnostics.finish(),
                measured.map(|(a, names)| (a.stats(), a.dim_stats(), names)),
                poses,
                frame,
                self.intrinsics,
                self.transforms,
            )
        }
    }

    /// A `sensor_msgs/PointCloud2` of one `float32 x` field and `width` points.
    fn point_cloud(width: u32) -> Vec<F<'static>> {
        let mut f = vec![
            F::Header("lidar_top"),
            F::U32(1),
            F::U32(width),
            F::U32(1),
            F::Str("x"),
            F::U32(0),
            F::U8(7),
            F::U32(1),
            F::U8(0),
            F::U32(4),
            F::U32(4 * width),
            F::U32(4 * width),
        ];
        f.push(F::Bytes(4 * width as usize));
        f.push(F::U8(1));
        f
    }

    /// Every message type the dispatch decodes, each as one body described once.
    ///
    /// A schema missing from here is a decoder nothing holds to the parity claim, which is how a
    /// reader that quietly depends on one encoding's field offsets would get in.
    fn fixtures() -> Vec<(&'static str, Vec<F<'static>>)> {
        let covariance = |n: usize| std::iter::repeat_with(|| F::F64(0.0)).take(n);
        vec![
            ("sensor_msgs/PointCloud2", point_cloud(4)),
            (
                "geometry_msgs/Twist",
                vec![
                    F::F64(1.5),
                    F::F64(0.0),
                    F::F64(0.0),
                    F::F64(0.0),
                    F::F64(0.0),
                    F::F64(0.2),
                ],
            ),
            (
                "geometry_msgs/TwistStamped",
                std::iter::once(F::Header("base_link"))
                    .chain([1.5, 0.0, 0.0, 0.0, 0.0, 0.2].map(F::F64))
                    .collect(),
            ),
            (
                "geometry_msgs/Wrench",
                vec![
                    F::F64(3.0),
                    F::F64(0.0),
                    F::F64(-9.0),
                    F::F64(0.0),
                    F::F64(0.1),
                    F::F64(0.0),
                ],
            ),
            (
                "geometry_msgs/WrenchStamped",
                std::iter::once(F::Header("ft_sensor"))
                    .chain([3.0, 0.0, -9.0, 0.0, 0.1, 0.0].map(F::F64))
                    .collect(),
            ),
            (
                "sensor_msgs/MagneticField",
                std::iter::once(F::Header("imu_link"))
                    .chain([2.1e-5, -1.4e-5, 4.6e-5].map(F::F64))
                    .chain(covariance(9))
                    .collect(),
            ),
            (
                "sensor_msgs/Temperature",
                vec![F::Header("probe"), F::F64(21.5), F::F64(0.01)],
            ),
            (
                "sensor_msgs/FluidPressure",
                vec![F::Header("baro"), F::F64(101_325.0), F::F64(1.0)],
            ),
            ("std_msgs/Float32", vec![F::F32(5.25)]),
            ("std_msgs/Float64", vec![F::F64(50.03)]),
            (
                "std_msgs/Float32MultiArray",
                vec![F::U32(0), F::U32(0), F::U32(2), F::F32(3.3), F::F32(-0.05)],
            ),
            (
                // One labelled dimension, so the label's string and the alignment after it are read.
                "std_msgs/Float64MultiArray",
                vec![
                    F::U32(1),
                    F::Str("cmd"),
                    F::U32(2),
                    F::U32(2),
                    F::U32(0),
                    F::U32(2),
                    F::F64(3.3),
                    F::F64(-0.05),
                ],
            ),
            (
                "sensor_msgs/RelativeHumidity",
                vec![F::Header("hygro"), F::F64(0.42), F::F64(0.001)],
            ),
            (
                "sensor_msgs/Illuminance",
                vec![F::Header("lux"), F::F64(350.0), F::F64(4.0)],
            ),
            (
                "sensor_msgs/Range",
                vec![
                    F::Header("sonar"),
                    F::U8(0),
                    F::F32(0.5),
                    F::F32(0.2),
                    F::F32(4.0),
                    F::F32(1.5),
                ],
            ),
            (
                "sensor_msgs/LaserScan",
                vec![
                    F::Header("laser"),
                    F::F32(-1.5),
                    F::F32(1.5),
                    F::F32(0.01),
                    F::F32(0.0),
                    F::F32(0.1),
                    F::F32(0.1),
                    F::F32(30.0),
                    F::U32(3),
                    F::F32(1.0),
                    F::F32(2.0),
                    F::F32(f32::INFINITY),
                    F::U32(0),
                ],
            ),
            (
                // The rig reporting on itself. Two statuses in one array, one of them in `ERROR`
                // with a message and a hardware id, so the parity check covers the whole status
                // record rather than a healthy stub.
                "diagnostic_msgs/DiagnosticArray",
                vec![
                    F::Header("base_link"),
                    F::U32(2),
                    F::U8(0),
                    F::Str("camera_front: Capture"),
                    F::Str(""),
                    F::Str("FLIR-BFS"),
                    F::U32(0),
                    F::U8(2),
                    F::Str("velodyne: Hardware"),
                    F::Str("laser returns stopped"),
                    F::Str("HDL-64E"),
                    F::U32(0),
                ],
            ),
            (
                "sensor_msgs/CompressedImage",
                vec![
                    F::Header("camera_front"),
                    F::Str("rgb8; jpeg compressed bgr8"),
                    F::U32(0),
                ],
            ),
            (
                "sensor_msgs/Image",
                vec![
                    F::Header("camera_front"),
                    F::U32(48),
                    F::U32(64),
                    F::Str("rgb8"),
                    F::U8(0),
                    F::U32(192),
                    F::U32(192 * 48),
                    F::Bytes(192 * 48),
                ],
            ),
            (
                "sensor_msgs/CameraInfo",
                std::iter::once(F::Header("camera_front"))
                    .chain([F::U32(48), F::U32(64), F::Str("plumb_bob"), F::U32(5)])
                    .chain(covariance(5))
                    .chain([640.0, 0.0, 32.0, 0.0, 640.0, 24.0, 0.0, 0.0, 1.0].map(F::F64))
                    .collect(),
            ),
            (
                "nav_msgs/Odometry",
                std::iter::once(F::Header("odom"))
                    .chain([F::Str("base_link")])
                    .chain([2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0].map(F::F64))
                    .chain(covariance(36))
                    .chain([1.5, 0.0, 0.0, 0.0, 0.0, 0.05].map(F::F64))
                    .collect(),
            ),
            (
                "sensor_msgs/JointState",
                vec![
                    F::Header("base_link"),
                    F::U32(2),
                    F::Str("head_pan"),
                    F::Str("head_tilt"),
                    F::U32(2),
                    F::F64(0.4),
                    F::F64(-0.2),
                    F::U32(0),
                    F::U32(0),
                ],
            ),
            (
                "sensor_msgs/Imu",
                std::iter::once(F::Header("imu_link"))
                    .chain([0.0, 0.0, 0.0, 1.0].map(F::F64))
                    .chain(covariance(9))
                    .chain([0.1, 0.2, 0.3].map(F::F64))
                    .chain(covariance(9))
                    .chain([0.0, 0.0, 9.81].map(F::F64))
                    .chain(covariance(9))
                    .collect(),
            ),
            (
                "sensor_msgs/NavSatFix",
                vec![
                    F::Header("gnss"),
                    F::U8(0),
                    F::U8(0),
                    F::U8(1),
                    F::F64(37.4),
                    F::F64(-122.1),
                    F::F64(30.0),
                ],
            ),
            (
                "trajectory_msgs/JointTrajectory",
                vec![
                    F::Header("base_link"),
                    F::U32(2),
                    F::Str("shoulder"),
                    F::Str("elbow"),
                    F::U32(1),
                    F::U32(2),
                    F::F64(0.4),
                    F::F64(-0.2),
                    F::U32(0),
                    F::U32(0),
                    F::U32(0),
                    F::U32(0),
                    F::U32(500_000_000),
                ],
            ),
            (
                "geometry_msgs/PoseStamped",
                std::iter::once(F::Header("map"))
                    .chain([12.0, -3.5, 0.0, 0.0, 0.0, 0.38, 0.92].map(F::F64))
                    .collect(),
            ),
            (
                "geometry_msgs/PoseWithCovarianceStamped",
                std::iter::once(F::Header("map"))
                    .chain([12.0, -3.5, 0.0, 0.0, 0.0, 0.38, 0.92].map(F::F64))
                    .chain(covariance(36))
                    .collect(),
            ),
            (
                "geometry_msgs/PointStamped",
                std::iter::once(F::Header("map"))
                    .chain([4.0, 1.0, 0.5].map(F::F64))
                    .collect(),
            ),
            (
                "sensor_msgs/BatteryState",
                std::iter::once(F::Header("base_link"))
                    .chain([24.1, 31.0, -2.5, 8.0, 10.0, 10.0, 0.8].map(F::F32))
                    .chain([F::U8(2), F::U8(2), F::U8(2), F::U8(1)])
                    .chain([F::U32(2), F::F32(4.02), F::F32(4.01)])
                    .chain([F::U32(0), F::Str("rear bay"), F::Str("SN-42")])
                    .collect(),
            ),
            (
                "can_msgs/Frame",
                vec![
                    F::Header("can0"),
                    F::U32(0x0c4),
                    F::U8(0),
                    F::U8(0),
                    F::U8(0),
                    F::U8(8),
                    F::Bytes(8),
                ],
            ),
            (
                "tf2_msgs/TFMessage",
                std::iter::once(F::U32(1))
                    .chain([F::Header("base_link"), F::Str("lidar_top")])
                    .chain([0.0, 0.0, 1.6, 0.0, 0.0, 0.0, 1.0].map(F::F64))
                    .collect(),
            ),
        ]
    }

    #[test]
    fn every_message_reads_the_same_in_both_encodings() {
        // The neutrality claim at the level it is actually made: which generation of ROS recorded a
        // rig must not change what Veridex sees on it. A decoder that reached a field through one
        // encoding's offsets would pass every test written against that encoding alone.
        for (ros_type, fields) in fixtures() {
            let mut as_cdr = Sink::default();
            let cdr = as_cdr.decode(ros_type, &render(&fields, Encoding::Cdr), Encoding::Cdr);
            let mut as_ros1 = Sink::default();
            let ros1 = as_ros1.decode(ros_type, &render(&fields, Encoding::Ros1), Encoding::Ros1);

            assert_eq!(
                cdr, ros1,
                "{ros_type}: the two encodings disagree about whether the body decoded"
            );
            assert_eq!(
                cdr,
                Some(true),
                "{ros_type}: the fixture does not decode at all, so it proves nothing"
            );
            assert_eq!(
                as_cdr.summary(),
                as_ros1.summary(),
                "{ros_type}: the same message yields a different CDM depending on its encoding"
            );
        }
    }

    #[test]
    fn every_decoder_survives_a_truncated_or_damaged_body_under_every_type_name() {
        // A topic's schema name is content too, so any decoder can be handed any body, cut short by a
        // half-written file or with a byte flipped in a length or count. The sweep in `cdr.rs` covers
        // eight decoders by name; this one goes through the dispatch, so it covers every message the
        // reader decodes, including each one added after it. It asserts only that nothing panics:
        // what a damaged body decodes *to* is each decoder's own test.
        let fixtures = fixtures();
        let types: Vec<&str> = fixtures.iter().map(|(t, _)| *t).collect();
        for (_, fields) in &fixtures {
            for enc in [Encoding::Cdr, Encoding::Ros1] {
                let body = render(fields, enc);
                let mut damaged: Vec<Vec<u8>> =
                    (0..=body.len()).map(|cut| body[..cut].to_vec()).collect();
                // A fixed linear congruential generator, so a failure is reproducible from the index.
                let mut state = 0x5eed_u64;
                for _ in 0..64 {
                    state = state
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1);
                    let mut b = body.clone();
                    if !b.is_empty() {
                        let at = (state >> 33) as usize % b.len();
                        b[at] ^= ((state >> 20) & 0xFF) as u8 | 1;
                    }
                    damaged.push(b);
                }
                for b in &damaged {
                    for ros_type in &types {
                        let mut sink = Sink::default();
                        sink.decode(ros_type, b, enc);
                        let _ = sink.summary();
                    }
                }
            }
        }
    }

    #[test]
    fn a_body_in_the_other_encoding_is_not_read_as_a_reading() {
        // The other half of the claim: the encodings really are different, so reading a body the
        // wrong way must not quietly produce the right answer. Where a wrong read still decodes —
        // a run of doubles satisfies few invariants — it must at least not agree with the truth.
        for (ros_type, fields) in fixtures() {
            let mut truth = Sink::default();
            truth.decode(ros_type, &render(&fields, Encoding::Ros1), Encoding::Ros1);
            let truth = truth.summary();

            let mut wrong = Sink::default();
            wrong.decode(ros_type, &render(&fields, Encoding::Ros1), Encoding::Cdr);
            assert_ne!(
                wrong.summary(),
                truth,
                "{ros_type}: a ROS 1 body read as CDR produced the right answer, so this fixture \
                 cannot tell the two encodings apart — give it a frame name whose length forces \
                 CDR padding"
            );
        }
    }
}
