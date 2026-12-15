# The formats, one at a time

The claim behind Veridex is that one command reads eight formats into one shape and runs the same
checks over all of them. This page is that claim, demonstrated one format at a time: what each adapter
reads, what it refuses to guess, and what it will not pretend to know.

Every example runs against a fixture or a generated demo in this repository, so you can follow it
without a dataset of your own. The general shape is always the same:

```sh
veridex check <dataset>
```

The same command works on a LeRobot dataset — proof of the cross-format claim. Both layouts are
read: **v3.0**, which packs many episodes into each Parquet and MP4, and **v2.0/2.1**, which writes
one of each per episode and is what most datasets published to date are. The difference is where the
bytes sit, not what they mean — the episode a row belongs to is the `episode_index` column either
way — so the same checks run over both. v2.1 keeps its statistics per episode in
`meta/episodes_stats.jsonl` rather than one dataset-wide `meta/stats.json`, and Veridex reads them
there; a run that looked only for the dataset-wide file would report a dataset that ships statistics
as shipping none, and silently skip every stored-vs-observed comparison. Generate a demo
one (its second episode carries an out-of-order timestamp) and check it the same way:

```sh
# generate a demo LeRobot v3 dataset; append `clean`, `truncated`, `boundary`, `jitter`, `wrong-fps`,
# `invalid-fps`, `short-episode`, `frozen-episode`, `duplicate`, `near-duplicate`, `saturated`, `spike`, `nan`,
# `stale-stats`, `corrupt-stats`, `confusable-keys`, `multi-joint`, `video`, `video-desync`, `video-missing`, `video-reencoded`, or
# `noncommercial-card`
cargo run -p veridex-demo --example make_demo_lerobot -- /tmp/demo-lerobot
cargo run -p veridex-cli -- check /tmp/demo-lerobot   # fires TEMPORAL.NON_MONOTONIC, exits 20
```

The `truncated` variant writes a dataset whose manifest declares more frames than were exported —
a realistic interrupted upload — and `check` catches it as `STRUCTURAL.FRAME_COUNT_MISMATCH`. The
`boundary` variant leaves the frames intact but corrupts one episode's declared `length` in
`meta/episodes.jsonl` — the lerobot#4143 failure, where wrong cumulative boundaries silently load
frames under the wrong episode — and `check` catches the declared-vs-actual disagreement as
`STRUCTURAL.EPISODE_BOUNDARY`. The
`jitter` variant spaces one episode's frames unevenly so its mean rate still looks right, and
`check` flags the irregular timeline as `TEMPORAL.JITTER`. The `short-episode` variant records five
episodes where one was cut short right after it began, and `check` flags it against the dataset
median as `TEMPORAL.EPISODE_DURATION_OUTLIER`. The `duplicate` variant re-uploads an episode
byte-for-byte, and `check` catches it as `STRUCTURAL.DUPLICATE_EPISODE` — Veridex fingerprints each
feature cell's bytes into a per-frame content hash, so the duplicate is proven by content, not
guessed from matching timestamps. The `saturated` variant pins the feature values exactly at their
maximum for most of the episode — a clamped actuator against its stop — and `check` flags it as
`STATISTICAL.SATURATED` from the values it recomputes as it fingerprints them. The `spike` variant
jumps a single frame far off the baseline — a sensor glitch or unit error — and `check` flags it as
`STATISTICAL.OUTLIER`, provably a rare value by Chebyshev's inequality. The `nan` variant writes one
NaN feature value, and its `meta/stats.json` skips it the way a real exporter's `numpy.nanmin` does —
so the stored summary agrees with itself and is blind, and only the recompute over the real cells
sees it, flagged as `STATISTICAL.NON_FINITE_OBSERVED`. The `stale-stats` variant ships the summary a
team exported before re-recording: a stored `[min, max]` that no longer contains the values beside
it, which every other check passes over, flagged as `STATISTICAL.STATS_STALE`. The
`multi-joint` variant is a 3-DoF `action` whose gripper (dimension 2) saturates while the arm joints
sweep freely; `check` flags `STATISTICAL.SATURATED` and **names the dimension** — the value-based
checks scan every joint, not just element 0, which is where real robot data hides its problems. Every
variant also ships a Hugging Face-style dataset card (`README.md`), so `veridex inspect` surfaces the
extracted `license` as covered provenance rather than a `PROVENANCE.MISSING_LICENSE` gap.

**The manifest and the data are reconciled in both directions.** `meta/info.json` lists the features
and the Parquet holds the columns, and the two can disagree either way. A column the manifest never
declared becomes no stream, so its values go unread. A feature the manifest declares and the Parquet
does not hold is the mirror image, and the more misleading of the two: a stream used to be built for
it with a frame at every row timestamp and no values at all, which invents a populated sensor out of
a missing one — every structural and temporal check passed on it, and the statistical family's
abstention read as a gap in Veridex rather than in the data. A manifest promising a force-torque
sensor the Parquet never held passed with a perfect `data 100`. Its stream is now **empty**, which is
what it is (`STRUCTURAL.EMPTY_STREAM`, an error, and the same answer the RLDS reader has always given
a feature absent from a record), and both directions of the disagreement are disclosed as **unread
sources**, which is what reaches the verdict:

```
#   [warning] COVERAGE.SOURCE_UNREAD  dataset
#       1 source(s) the dataset declares were not read (feature `observation.wrist_image`), so
#       every result below speaks for the part that was
```

That is deliberately *not* an "omitted" note. Omissions are what Veridex chooses not to read — video
pixels, feature array payloads — and filing a missing feature there tells a reader Veridex declined
to look at data the dataset does not contain.

**A video feature is not a missing one.** LeRobot stores a camera's pixels in `videos/`, so a video
feature has no Parquet column *by design* and the rows carry only its timeline. The rule above
excludes them — read literally it would fail almost every real dataset — and a video file that is
genuinely absent or unreadable stays the video family's finding, which names the path it looked for.

The card is read for more than the license. Two other standard Hub fields answer provenance
questions outright: `source_datasets` says which dataset this one was derived from
(`provenance.upstream`) and `annotations_creators` says who produced its annotations
(`provenance.annotator`). Both are extracted as `known` — read out of the card, not claimed by
whoever handed the data over. The Hub's two "none" values are deliberately *not* extracted:
`original` means derived from nothing and `no-annotation` means nobody annotated it, and both answer
the question the same way a missing element already does, so counting them as coverage would raise
the score of a dataset that named no source and no annotator. A card that carries only a license has
the report say only that — a mapped field is a statement that the run read something.

Four more variants add a real camera feature backed by `.mp4` files, because a video dataset is two
artifacts that nothing reconciles — a manifest and a data table on one side, a container on the
other, paired by frame index and never checked against each other. `video` is the clean baseline;
`video-desync` gives episode 1 a video three frames short of its rows (`VIDEO.FRAME_COUNT_MISMATCH`
— every pair past the shorter one is an action against an image from a different moment);
`video-missing` never uploads that file (`VIDEO.MEDIA_MISSING`); and `video-reencoded` ships 320x240
video against a declared 640x480 (`VIDEO.RESOLUTION_MISMATCH`, charged once for the stream rather
than once per episode). Veridex reads the container's **headers only** — it never decodes a pixel —
and it compares the codec across the names for one encoder, so a manifest saying `h264` against a
container stamped `avc1` is not reported as a mismatch.

**MP4 and Matroska, chosen by the bytes.** Both container families a robot dataset ships video in are
read: the ISO base media formats (`.mp4`, `.m4v`, `.mov`) and Matroska with its WebM subset (`.mkv`,
`.webm`) — what an `ffmpeg` pipeline writes when it is not asked for MP4. Which one a file is is
decided by its **magic bytes**, not its extension, so a converter that muxed Matroska into a `.mp4`
produces a dataset whose frames are still counted.

A Matroska need not state a frame rate either: `DefaultDuration` is optional, and a variable-rate
file carries none. Where it is absent the rate is **measured** from the block timestamps — the same
quantity the MP4 path reports, frames over the media time they span — so the rate check runs on such
a file instead of comparing nothing. A recording of one frame spans no time and yields no rate at
all, rather than a number invented out of a single timestamp.

A Matroska carries no sample table: nothing in it states how many frames it holds. So the count is
taken the only way the format allows, by walking the cluster tree and reading each block's *header* —
payloads are seeked over, never read, and a laced block counts the frames it laces rather than one.
Where that walk cannot be completed — a live-muxed file whose clusters declare no size — the frame
count is **absent** rather than zero, and everything the `Tracks` element stated is still reported. A
zero would be a frame-count mismatch against every episode of an honest recording, which is a claim
about the data made out of a limit of the reader.

It works on an **RLDS/TFDS** dataset too — the layout Open X-Embodiment and most TFDS-published
robot datasets ship in, and the third format behind the same command:

```sh
# generate a demo RLDS dataset in the TFDS layout; append `truncated`, `desynced`, or `corrupt`
cargo run -p veridex-demo --example make_demo_rlds -- /tmp/demo-rlds
cargo run -p veridex-cli -- check /tmp/demo-rlds
```

RLDS stores one episode per TFRecord, with every step's values concatenated into a single
`tf.train.Example` — so an episode's step count is never written down, it is *derived* by dividing
each feature's list length by the element size `features.json` declares. Veridex does that division
for every step feature and requires the answers to agree. The `desynced` variant makes them
disagree (19 camera images against 20 actions) and is refused by name, rather than mapped into a
19-step episode that would read as sound. The `truncated` variant declares four episodes in its
shard lengths and ships three (`STRUCTURAL.EPISODE_COUNT_MISMATCH`), and `corrupt` flips one bit
inside a record — only the TFRecord CRC-32C notices, and Veridex verifies it on every record rather
than parsing past it.

One honesty note this format forces: **RLDS records no wall clock.** There is no per-step timestamp
in it, so Veridex stamps frames with their step index, records in the CDM that those timestamps are
an index rather than measured time, and never invents a rate. The checks that need measured time —
rate, gap, jitter, clock skew, start/end offset, episode duration — then skip those streams instead
of grading a dataset against a period Veridex made up.

They *say* they skipped, which is the part that matters. A step index is flawlessly monotonic,
perfectly regular, and identical across every stream of an episode, so a check that graded it would
pass — and a clean temporal result is exactly what a report and a signed certificate carry forward,
where it reads as "these sensors were synchronized." So a run over such a dataset emits
`TEMPORAL.UNMEASURED_CLOCK`, and it travels: into the JSON, the SARIF, the HTML, and the
certificate's findings summary. A passing verdict on an RLDS dataset means the structure and the
content are sound, and that nobody measured the timing.

It works on an **HDF5** file too — what `robomimic`, MimicGen, RoboTurk, and most hand-rolled lab
collectors write, and the fourth format behind the same command:

```sh
# a real h5py-written robomimic-layout file, committed as a test fixture
cargo run -p veridex-cli -- check crates/veridex-core/tests/fixtures/hdf5/robomimic_small.h5
```

The mapping is the file's own structure: a **group of arrays is an episode** (`/data/demo_0`), every
array under it is a **stream** (`actions`, `obs/agentview_image`, nested paths included), and an
array's first dimension is that stream's frame count. Types and shapes come from the file — a
`float32 [T, 7]` action stream stays exactly that — and the attributes a collector writes become
metadata, provenance, and the counts a check can test against (`num_samples` per episode, `/data`'s
`total` frames). Values are read, so the statistical checks are live: a gripper pinned at its limit,
a NaN buried in joint 6, or a lone 250x spike is caught **per dimension** and named. Veridex reads the HDF5 container directly, with no libhdf5 dependency: superblocks
v0–v3, old- and new-style groups, contiguous, compact, and chunked storage, and the `deflate`,
`shuffle`, and `fletcher32` filters. A structure it does not read is named rather than skipped past.

The file's own account of what recorded it is read too. `robomimic`, MimicGen and the robosuite
tooling all write one root attribute, `env_args`, whose `env_kwargs.robots` names the robot the
trajectories were recorded on — which is exactly what `provenance.sensor` asks. It is extracted as
`known`, out of the file rather than claimed by whoever handed it over. A blob that names no robot
(the short `env_name`-only form) has nothing extracted and nothing claimed: the report does not list
the mapping either, because a mapped field is a statement that the run read something.

A merged collection is read as one. Demos pooled from several sessions, sites or labs into one file
state per group where that episode came from and under what terms, and each group's own attributes
resolve through the same curated key table as the root's — so a file recording `apache-2.0` for one
demo and `cc-by-nc-4.0` for the next is reported as two sources rather than as one, and
`provenance.license-compatibility` says that the non-commercial one governs the pool. Where a group
names what it was derived from, that is its `upstream`; the group's path inside the file stands in
only where it names nothing. A Zarr store laid out as one group per episode is read the same way,
from each group's own `.zattrs`.

An HDF5 file is usually more than its episodes, and the report says so. `robomimic` writes a `/mask`
group of filter keys beside `/data`; collectors park reward tables and raw logs at the root the same
way. None of that sits under an episode group, so none of it is read — and anything there holding
rows is disclosed as `COVERAGE.SOURCE_UNREAD`, a warning in the verdict rather than a note only
`inspect` prints, because a clean result over the episodes is not a clean result over the file. An
object with no rows under it — an empty group, a scalar array, a zero-row array, a committed
datatype — is named as unmapped instead: there is nothing there to have read.

HDF5 records no clock either, so the same honesty rule applies: frames carry a step index, and the
temporal checks abstain and say so. A file that *does* record time gets measured time — but only if
it also declares its units (a `units` attribute on the timestamp array). Whether a bare `time`
column is seconds or nanoseconds is not something Veridex will guess: guess wrong and every rate,
duration, and skew verdict derived from it is fiction.

And on a **Zarr** store — the replay-buffer layout Diffusion Policy, UMI, and the tooling around them
ship in, and the fifth format behind the same command:

```sh
cargo run -p veridex-cli -- check crates/veridex-core/tests/fixtures/zarr/dp_replay.zarr
```

A replay buffer is one flat array per key with every episode concatenated end to end, and the episode
boundaries kept beside it in `meta/episode_ends`. Those boundaries *are* the episode structure:
`[4, 10]` means episode 0 is rows 0..4 and episode 1 is rows 4..10, and Veridex slices every `data/`
array accordingly. Rows past the last boundary belong to no episode, and the report says so rather
than attaching them to the last one — an off-by-one in a replay buffer is exactly the corruption this
tool exists to catch, and a boundary that runs backwards or past the end of the arrays it indexes is
refused outright.

**The rate a store declares about itself.** A Zarr store's `.zattrs` is free-form, and `fps` is what
LeRobot, UMI and Diffusion Policy write there — `control_freq` is robomimic's name for the same
quantity. Veridex reads those as the stream's declared rate, from the **episode group's own**
attributes where a group-per-episode store has them and from the root otherwise. That is what makes a
merged store checkable: a dataset pooling 20 Hz demos with 30 Hz ones states that per group, and the
per-group declaration is the only record of it (`TEMPORAL.RATE_INCONSISTENT`). An attribute outside
that short list of names, or one whose value is not a number, is **not** a declared rate — a rate
guessed from an attribute is a claim Veridex made up, and every temporal result would then be
measured against it. A value that *is* a number but not a usable rate (zero, negative) is carried
through as declared, because a store with corrupt timing metadata must not look like one that states
nothing (`TEMPORAL.INVALID_RATE`).

Zarr's chunks are plain files, so there is no index to trust — but there is a codec to get right, and
a compressed array read through the wrong one does not fail, it yields plausible numbers. Veridex
reads `zlib`, `gzip`, `zstd`, `lz4`, and `blosc` (with `lz4`, `zstd`, or `zlib` inside it, byte
shuffle included), and refuses anything else by name with what to re-save it as. Every codec is tested
by decoding the same values through all of them and requiring identical bytes.


And on a **ROS 2 rosbag2** recording — what a ROS 2 robot writes by default, and the format most
existing robot logs are sitting in:

```sh
# a bag directory: metadata.yaml beside its .db3, written by real SQLite as a test fixture
cargo run -p veridex-cli -- check crates/veridex-core/tests/fixtures/rosbag2/clean_rig

# or the one .db3 on its own, when that is all you were handed
cargo run -p veridex-cli -- inspect crates/veridex-core/tests/fixtures/rosbag2/bare.db3
```

A topic's recorded QoS is read for one thing: whether it declares **transient-local** (latched)
durability — published once and retained for late subscribers, which is how every ROS 2 stack
publishes `/tf_static`. A latched stream is exempt from the four checks that ask whether streams
cover the same window (`STRUCTURAL.SINGLE_FRAME_STREAM`, `TEMPORAL.START_OFFSET`,
`TEMPORAL.END_OFFSET`, `TEMPORAL.CLOCK_SKEW`), because it is not trying to. Read conservatively:
only the four unambiguous spellings rosbag2 has written across bag versions count, two publishers
disagreeing count for nothing, and nothing is inferred from the frames — a latched topic and a
sensor that fired once and died are identical in the data.

rosbag2's `sqlite3` storage plugin keeps the recording in two tables: `topics` (one row per recorded
topic) and `messages` (one row per message, with its receive timestamp and its serialized body). Each
topic becomes a stream, each message a frame on the bag's single log clock, and the ROS type names
the modality. The AV message *headers* are CDR-decoded exactly as they are from MCAP — rosbag2's
other storage plugin — so a `PointCloud2` supplies the per-point field layout **and its own point
count**, a `LaserScan` the returns that measured something (the ones inside the scanner's own
`[range_min, range_max]`, which is how REP 117 says a driver reports nothing there), an `Image` the
size its frames declared — and a `CompressedImage` the same size, read out of the JPEG or PNG frame
header inside the payload, because most real bags record their cameras compressed and the dead camera
has to be caught on both spellings of the topic — `CameraInfo` the intrinsics **plus the image dimensions they were computed
for and the distortion model they belong to**, `TFMessage` the transform tree, and `Odometry` the ego
trajectory **and the ego velocity behind it** — a vehicle's speed and yaw rate, which sit past the
pose's 36-element covariance. The bulk payload — the points, the pixels — is fingerprinted, never
decoded.

A rig often publishes more than one `Odometry`: the INS's own solution, a localizer's estimate in
`map`, a GNSS position recast as odometry, the wheel odometry. Each is the vehicle's motion in its own
frame and from its own origin, so they are never pooled into one trajectory. One topic is kept: one
whose body frame the recording's transform tree names, since that is the body the sensors can be
related to, and among those (or among all, when the tree names none) the one with the most poses.
Ties go to the first topic by name. The others are listed in an `Odometry` coverage note with their
pose counts.

One message type is read for what it says about the **rig** rather than about the world. A ROS driver
written with `diagnostic_updater` publishes its own state, and the `diagnostic_aggregator` beside it
republishes the whole rig's, so a recording made while a sensor was failing usually carries the
driver's own `ERROR` on a `diagnostic_msgs/msg/DiagnosticArray` topic, beside the data, at the time.
Veridex summarizes those statuses per component and `autonomy.reported-health` grades them — the
sensor kept publishing, so every other check passes on frames its own driver had given up on. The
topic is typed `diagnostics` rather than as a sensor, so it is never compared against one: a health
channel observes the rig, and a rig-sync result over it would report a synchronized rig as drifting.
A channel drawn for a viewer is typed by schema as `visualization`, which is not a sensor either.
That covers anything in `visualization_msgs`, and Foxglove's `ImageMarkerArray`,
`ImageAnnotations` and scene types. Converters file a camera's overlays under the camera's own topic
(`/CAM_FRONT/image_markers_lidar`), and typing them by the word "image" made them cameras.

A standard message type settles its own modality: `Image` and `CompressedImage` are cameras,
`PointCloud2` and `LaserScan` point clouds, `Imu`, `NavSatFix` and `Odometry` what they say, and
`can_msgs/Frame` the CAN bus, whatever namespace their topic sits under. Any other type is read from
its schema name and the topic's **last** segment only. The namespace names the device, not the data:
`/imu/nav_sat_fix` is a satellite fix, and a SICK driver's `/lidar_safety/sick_lms_1xx/lferec` is a
status message, not a point cloud.

Two things a converted recording does differently are read for what they are. If **one counter
numbers every message in the file**, no number repeats across channels. Each channel's gaps then
belong to the other channels, so the counter is disclosed (as an unmapped `message.sequence`)
rather than graded per sensor. A `/tf` edge from a world frame (`map`, `odom`, `world`, `earth`)
that moves is the vehicle being localized. When odometry already supplies the ego trajectory, that
edge is disclosed as a second account of the drive, not as rig geometry left unread. It is also
left out of the calibration: its first pose is where the vehicle stood when recording began, not
where a sensor is mounted, so a bag whose only transform is its localization has no transform tree.

Every header-first message also supplies its `header.stamp` — the time the **sensor** says it
sampled, as distinct from the log time the **recorder** wrote it at, which is the only clock a bag's
frame timestamps carry. Both are read, and `autonomy.sensor-clock` compares them: without the second
one, every sync result on a bag is a measurement of the recording host rather than of the rig.

The exceptions are the messages that carry nothing *but* the measurement, and they are what let the
statistical family grade a bag at all: a `sensor_msgs/msg/JointState` (a handful of joint angles, and the velocity and **effort** beside them where the driver publishes those), a
`sensor_msgs/msg/Imu` (thirty-seven doubles with no bulk blob among them), a
`geometry_msgs/msg/Twist` and a `geometry_msgs/msg/Wrench` and their stamped forms (six components
each), a `sensor_msgs/msg/MagneticField` (the third instrument in the IMU package, and the one heading is
estimated from), and the one-scalar `sensor_msgs` readings — `Temperature`, `FluidPressure`,
`RelativeHumidity`, `Illuminance` and `Range`, a bare `std_msgs/msg/Float32` or `Float64` (graded
as `data`: the type vehicle telemetry is most often published as, and read only from `std_msgs`, with
the body exactly the one value), a `std_msgs/msg/Float32MultiArray` or `Float64MultiArray`
(graded element by element as `data[0]`, `data[1]`, …, since the message names none of them; a topic
whose arrays change width is not summarized and the run says so, and an array wider than 64 elements
is bulk data rather than a vector, so it is decoded but not graded), a localizer's `geometry_msgs/msg/PoseStamped`,
`PoseWithCovarianceStamped` and `PointStamped` (graded as values, never taken as the ego
trajectory: the schema says it is a pose, not whose), a `sensor_msgs/msg/BatteryState`'s
voltage, temperature, current, charge and percentage, and a `trajectory_msgs/msg/JointTrajectory`'s
**first point** — the setpoint an arm is commanded to now, graded as its action channel the way
`/cmd_vel` is a base's (the later points are the planner's intent, which the robot may never have
executed, so they are not graded). Every one is read and summarized per dimension,
exactly as LeRobot's or HDF5's values are, and named by what it is (`linear.x`, `force.z`,
`temperature`) so a finding says which quantity is wrong. Without them, an arm whose elbow sat pinned
against its stop, an accelerometer railed at ±16 g, a mobile base commanded at its speed limit for a
whole run and a force/torque sensor clipped through every contact episode all scored a clean
`data 100` with every statistical check listed as run. `/cmd_vel` is to a base what `/joint_states`
is to an arm: the action channel, and the one a saturated actuator shows up on.

An `Odometry`'s twist is measured like any other value, so a speed pinned at a limiter, stuck at a
constant or gone NaN is caught on the ego stream — which carried a trajectory and nothing gradable
before. A body that ends at the pose is still a pose that was read: the velocity is optional, and
nothing is invented by stopping there.

A `JointState`'s three arrays — `position`, `velocity`, `effort` — are each either empty or one per
joint. Positions keep the joints' own names, so a recording that reports only positions (the common
case) is summarized exactly as it was before the other two were read; velocities and efforts are
appended behind them as `<joint>.velocity` and `<joint>.effort` where the message carries them.
`effort` is the one that says an arm is *pushing against something*: a gripper stalled on an object
holds a constant position and a railed effort, so the position beside it looks like a joint at rest.

A `Range` reading outside the rangefinder's **own** `[min_range, max_range]` is held out rather than
summarized. That is how a sonar or IR sensor reports "nothing there" — the same convention a
`LaserScan` uses — so recording it as a distance would report a beam that saw nothing as a
measurement, and a probe that saw nothing all run as a perfectly steady one.

A `Twist` and a `Wrench` have no invariants of their own to prove a body is one — six doubles are six
doubles, and any value they hold is legal, a NaN in a velocity command included, which is a fault to
report rather than a parse failure. Their *length* is the invariant instead: a body carrying more
than its own padding past those six is not one of them, and reading it would summarize whatever else
it is as a velocity command. The one-scalar readings are held to the same rule.

An IMU field whose `covariance[0]` is `-1` is one the driver declares it does **not** provide, and
ROS leaves it zero-filled; those slots are held out rather than summarized, because reporting them
would accuse a bare gyro of having an orientation frozen at the origin. A `JointState` topic that
publishes more than one joint *set* is refused outright and disclosed as unread coverage: the message
pairs `position[i]` with `name[i]` only within one message, so accumulating across a reordering would
report a statistic for a joint that does not exist. Every other topic's payload
stays opaque and says so, through `STATISTICAL.UNMEASURED_VALUES`. The same is true of a plain MCAP
file.

Three things it will not do. **Columns are bound by name**, from each table's own `CREATE TABLE`
statement, because rosbag2 has added columns across bag versions and reading position 3 because that
is where `serialization_format` used to sit would report a type-description hash as a serialization
format. **A message on a topic the `topics` table never declares** is not filed under an invented
stream and not dropped in silence — it is disclosed as unread coverage, because a bag with half its
rows unattributed must not produce the verdict an intact one does. And **`relative_file_paths` is
content, so it is never followed out of the bag**: the `.db3` files read are the ones in the bag
directory, and a manifest entry naming a path with a directory component, or naming a shard that is
not there, is recorded as unread.

`ros2 bag record --custom-data k=v` writes a `custom_data` map into `metadata.yaml`, and that is
where a ROS 2 team records what a bag is *of*. Veridex reads it: well-known keys (`sensor`,
`license`, `time_source`, `calibration_id`, the rig-lineage ones) become typed provenance through the
same table an MCAP `Metadata` record uses, and everything else is carried as metadata rather than
promoted — guessing at what an unknown key means is how a verifier starts inventing lineage.

The manifest's `message_count` is reconciled against what the recording actually yielded. A recorder
killed mid-flush leaves a `.db3` short of the total `metadata.yaml` closed with, and the shortfall is
reported as unread coverage rather than read as a complete bag:

```sh
cargo run -p veridex-cli -- check crates/veridex-core/tests/fixtures/rosbag2/interrupted
#   [warning] COVERAGE.SOURCE_UNREAD — 1 source(s) the dataset declares were not read
#             (metadata.yaml message_count), so every result below speaks for the part that was

cargo run -p veridex-cli -- inspect crates/veridex-core/tests/fixtures/rosbag2/interrupted
#   UNREAD: metadata.yaml message_count (the manifest declares 401 message(s) but 361 were
#           read — 40 are missing from the bag's .db3 file(s))
```

That total is deliberately *not* mapped to the CDM's declared frame count: it counts every topic's
messages, while that field is what each of an episode's streams should hold, and comparing the two
would fail a sound bag. A bare `.db3` has no manifest at all, so there is nothing to reconcile
against and no recording distribution to record — and `inspect` says exactly that rather than
leaving you to assume it was checked.

A bag that is **still being recorded** is read too, which is what makes `veridex watch` useful on
one: point it at the directory while the robot is driving and each tick re-validates what has landed.
rosbag2 writes `metadata.yaml` when the recorder *closes*, so a bag in progress is a directory with a
growing `.db3` and nothing else — and Veridex says what the missing manifest would have supplied
rather than assuming it. If SQLite is running in WAL mode, the `.db3-wal` beside the shard holds
committed messages the shard itself does not carry; Veridex reads the shard's own pages and does not
replay a write-ahead log, so those messages are disclosed as unread coverage rather than quietly
missed:

```sh
cargo run -p veridex-cli -- watch crates/veridex-core/tests/fixtures/rosbag2/recording --iterations 1
#   COVERAGE.SOURCE_UNREAD — recording_0.db3-wal: a SQLite write-ahead log sits beside this
#   shard, holding transactions the `.db3` itself does not carry
```

A **split** recording — `ros2 bag record --max-bag-size`, which rolls a long bag into
`bag_0.db3` … `bag_11.db3` — is read as one recording, in the order it was written. That order is
not name order: a lexicographic sort puts `_10` and `_11` ahead of `_2`, and since frames keep the
order their shards were read in (reordering them would hide the out-of-order timestamps this tool
exists to find), a sound twelve-shard bag came back with two `TEMPORAL.NON_MONOTONIC` errors. Shards
are ordered by their number, then by the order the manifest lists them — the bag's own record of how
it wrote them. Taking an ordering from the manifest follows no path: only the files already found in
the bag directory are ever opened.

A bag recorded through the **MCAP storage plugin** — what `ros2 bag record` writes by default from
Jazzy on — is read as the bag it is, not as a loose file: point Veridex at the bag *directory* and it
reads every `.mcap` shard in the order the manifest lists them, then reconciles the result against
the bag's own `message_count` exactly as it does for `sqlite3`. Which plugin a team picked does not
change what Veridex sees: an MCAP channel carries what the `topics` table carries — topic name,
schema, encoding, and the publisher's QoS — so the same recording through either plugin yields the
same streams, modalities, timestamps and rig calibration. What the storage does change is what the
report *names*: an MCAP-backed bag's mapped fields speak of channels and log times, never of SQLite
tables the bag does not have.

One thing the plugin genuinely does change: an MCAP message carries the `sequence` its publisher set,
and a `messages` row does not. Where the numbering is present, `AUTONOMY.SEQUENCE_DROPPED` **counts**
the messages that were published and never reached the file; where it is not — a `.db3` shard, or a
publisher that left the field at 0 — the same check falls back to estimating the loss from the
sensor's own cadence, which needs a cadence to exist and cannot see losses scattered one message at a
time. The same recording is therefore graded more precisely through the MCAP plugin, and the finding
says which of the two answered.

The manifest is required for a directory of `.mcap` files, and only for that case. A directory
holding a `.db3` is unambiguously one bag; a directory of `.mcap` files could as easily be a folder
someone dropped three unrelated recordings into, and reading those as one bag would concatenate three
timelines into one episode and report the seams as defects. `metadata.yaml` is what makes the
directory a bag. A bag still being recorded has not written one yet — point Veridex at the `.mcap`
file itself, which the MCAP adapter reads. A directory holding both `.db3` and `.mcap` shards is
refused: one recording uses one plugin, and whichever half was picked, the other half's messages
would go unread while the verdict named the directory.

A bag recorded with `--compression-mode file --compression-format zstd` — which is how any
recording large enough to care about is stored — is read directly. rosbag2 compresses the finished
shard to `<shard>.db3.zstd` and deletes the original; Veridex unpacks it under the same
decompression budget that bounds every other container here, and bounded *during* the read rather
than charged after it, so a bomb is stopped instead of billed for once the memory is gone. The same
recording compressed and uncompressed produces identical streams, frames and content hashes; only
the dataset's name differs. Per-*message* compression is refused by name: those tables are plain, so
the bag would read — and every frame's fingerprint would be of a zstd frame rather than the message,
and no AV header would decode, so a full rig would come back with no point fields, no calibration
and no ego trajectory. A wrong answer is worse than a refusal.

The SQLite reader is Veridex's own, hand-written and bounds-checked for the same reason the HDF5 and
Zarr readers are: a `.db3` is an untrusted file, and a general-purpose database engine will follow a
page chain a corrupt header points into with allocations no ingest budget can charge. This one
refuses a page outside the file, refuses a b-tree or overflow chain that revisits a page, and caps
the payload it will assemble before the bytes are copied. It is tested against fixtures written by
Python's own `sqlite3` — a reader proven only against a writer from the same repository proves the
two agree with each other, not that either matches the format.

And on a **ROS 1 rosbag** (`.bag`) — where a large share of the world's robot data still sits. Every
lab that recorded before ROS 2, every fleet that has not migrated, and every public dataset shipped as
`.bag` was, until this reader, a dataset Veridex refused at ingest: no report, no score, no
certificate. That is the one failure a cross-format verifier cannot have, because the whole claim is
that *which* format a team chose does not change whether their data can be checked.

A bag is recognized by its `#ROSBAG V2.0` line rather than by its extension, so a file named `.bag`
that is something else is left to whichever reader really owns it. Point Veridex at a **directory**
and every bag in it is read as **one recording** — which is what `rosbag record --split` writes for
any session long enough to care about, and reading its parts separately would give each one its own
verdict, its own score, its own certificate, and every cross-episode check a single episode to
compare. The parts are ordered the way the recorder wrote them (`session_9.bag` before
`session_10.bag`), and streams are matched by **topic name**, because a connection id is a per-file
handle that different parts hand to different topics. Past that line it is a record
stream — `header_len | header | data_len | data`, with the header a run of `name=value` fields, one
of which names the record's kind. Connection records give each topic and its ROS message type;
message records give a connection, a timestamp on the recorder's clock, and the serialized body. The
type goes through the same modality classifier the two ROS 2 readers use, so **a rig recorded to a
`.bag` types the way the same rig recorded to an MCAP does** — a `sensor_msgs/PointCloud2` is a
point-cloud stream in either.

Uncompressed, **lz4** and **bz2** chunks are all read — which is `rosbag record`,
`rosbag record --lz4`, and `rosbag compress`, whose default is bz2 and which is therefore how most
archived ROS 1 data is stored. Each compressed chunk is charged to the run's decompression budget by
the size it *declares*, before a decompressor sees a byte, and the read is then capped one byte past
that: a chunk whose stream keeps producing — a bomb, or a corrupt chunk — is stopped at a size the
file cannot choose, and disclosed as unread rather than trusted. A chunk in any other compression is
disclosed the same way rather than skipped in silence: the messages are in the file and nobody read
them, so the run says so and the verdict carries `COVERAGE.SOURCE_UNREAD`. A message naming a
connection the bag never declared is reported the same way, because the topic and type those frames
belong to are unknown and attributing them to a stream anyway would invent one.

Message **bodies** are decoded, so a `.bag` reaches every family a rosbag2 recording does: a
`PointCloud2`'s point layout and per-sweep return count, an `Image`'s or `CompressedImage`'s
dimensions, a `CameraInfo`'s intrinsics and a `TFMessage`'s transform tree into `dataset.calibration`,
an `Odometry`'s pose into the episode's ego trajectory, and the messages whose whole payload is their
measurement — `JointState`, `Imu`, `NavSatFix`, `Twist`, `Wrench`, `Range`, the one-reading
scalars and a bare `std_msgs` float or float array — into the observed values the statistical family grades. The bulk payload (the pixels, the
points) is still only fingerprinted, and a message type with no typed decoder is fingerprinted whole,
which the run says out loud.

Two common types are left undecoded on purpose. A `sensor_msgs/msg/Joy`'s trigger axes rest at ±1
when released, so grading them would call every gamepad clamped. And a `std_msgs` integer (`Int32`
and its kin) usually holds a gear, a mode or an error code: a category, not a measurement. A gear
that sits in first for most of a drive is not a saturated channel. Both are fingerprinted, and
their topics are named among the streams the statistical family could not measure.

ROS 1 serialization puts the same fields in the same order as CDR, but it is not the same encoding:
there is no four-byte encapsulation header, there is no alignment padding between primitives, and
every `std_msgs/Header` carries a `seq` counter that ROS 2's does not. All three are handled in one
place — the encoding is a parameter of the reader — so **there is a single dispatch from a ROS
message to the CDM**, shared by the MCAP adapter, both rosbag2 storage plugins and this one. A
decoder added for one container is a decoder every container gets.

That `seq` is worth its own line: it is the publisher's own count of what it sent, and a hole in it
is the one direct evidence of a message that never reached the recorder — everything else in a
recording is what arrived. ROS 2 dropped the field, so a `.bag` answers a question the same rig
recorded to a `.db3` cannot.

A bag that has been *finished* also carries an index section — every connection again, plus one
chunk-info record per chunk with its time span and per-connection message counts — and the header
points at it. So `veridex check --metadata-only` inventories a bag without unpacking a single chunk:
the topics, their ROS types and how many messages each carries, out of a 40 GB archive in the time it
takes to seek. A bag whose writer never finished names no index, and is refused rather than
inventoried from whatever its first chunk happens to declare.

There is a demo bag, so none of this has to be taken on trust:

```sh
# a seven-topic rig recording: LiDAR, camera + CameraInfo, IMU, odometry, joint states, /tf_static
cargo run -p veridex-demo --example make_demo_rosbag1 -- /tmp/rig.bag
cargo run -p veridex-cli -- check /tmp/rig.bag
cargo run -p veridex-cli -- provenance /tmp/rig.bag   # `calibration` — recorded in-band, not claimed
cargo run -p veridex-cli -- check /tmp/rig.bag --metadata-only   # the inventory, from the index alone
```

It passes — the only warning is the `license` no bag records — with the rig's transform tree and camera intrinsics decoded out of the
recording's own `/tf_static` and `CameraInfo` messages, an ego trajectory out of `/odom`, and the
IMU, joint states and ego velocity measured per dimension. The second variant is the case only a
ROS 1 bag can answer:

```sh
cargo run -p veridex-demo --example make_demo_rosbag1 -- /tmp/lossy.bag lossy-camera
cargo run -p veridex-cli -- check /tmp/lossy.bag
```

The camera's transport dropped one message in five. The survivors keep the times they were published
at, so the timeline holds no trace of the loss — every rate, gap, jitter and sync check passes, on
both bags, identically. The two reports differ by exactly one finding,
`AUTONOMY.SEQUENCE_DROPPED`, counted from the publisher's own `header.seq`.

And on a **CAN + DBC** log — raw vehicle-bus traffic, which on its own is opaque bytes. The `.dbc` is
the signal database that gives those bytes meaning, so Veridex ingests the two together: point it at a
directory holding one `.dbc` and one or more candump logs, and it decodes each frame per the database
into one stream per named signal. Both DBC byte orders are read — little-endian (Intel, `@1`) and
big-endian (Motorola, `@0`) — with factor and offset applied and signed signals sign-extended.

Nothing needs generating; the whole demo is two text files:

```sh
mkdir -p /tmp/can-demo && cd /tmp/can-demo
cat > vehicle.dbc <<'DBC'
VERSION ""

BO_ 291 EngineData: 8 ECU
 SG_ EngineRPM : 0|16@1+ (0.25,0) [0|16383.75] "rpm" Vector__XXX
 SG_ VehicleSpeed : 16|16@1+ (0.01,0) [0|655.35] "km/h" Vector__XXX
DBC
cat > drive.log <<'LOG'
(1709294400.000000) can0 123#7017B80B00000000
(1709294400.010000) can0 123#7A17BC0B00000000
(1709294400.020000) can0 4A2#DEADBEEF
(1709294400.030000) can0 123#8D17C40B00000000
LOG
cd -
cargo run -p veridex-cli -- inspect /tmp/can-demo
```

The decoded signals become ordinary streams — measured, not just fingerprinted — so the statistical
family grades a CAN channel exactly as it grades a LeRobot feature:

```
#   · episode 0 — 2 stream(s), 6 frame(s), 0.030s
#       EngineData.EngineRPM [can-signal] — 3 frame(s), clock `can`, float64
#       EngineData.VehicleSpeed [can-signal] — 3 frame(s), clock `can`, float64
#   coverage notes:
#       UNREAD:   can id 0x4a2 (1 frame(s) with no DBC message definition (coverage gap))
#       omitted:  CAN frames are one continuous timeline; no episode segmentation
```

**The database says whose traffic this is.** Every `BO_` line names the ECU that transmits that
message, so the nodes behind the frames the log actually carried become `provenance.sensor` — read
out of the database, not claimed by whoever handed the log over. Only nodes that actually
transmitted: a message the database declares but that never appears on the wire attributes nothing,
and `Vector__XXX`, the DBC's way of writing "no node specified", names nobody.

**The one timing claim a database makes.** A `.dbc` describes a bus's signals, and almost all of
that is layout — bit positions, widths, scaling, ranges. One attribute is a statement about *time*:
`BA_ "GenMsgCycleTime" BO_ <id> <ms>` is how often an ECU is specified to send a message. Veridex
reads it as the stream's declared rate, which is what every other format states in its manifest, so a
message specified at 20 ms and arriving every 10 ms is `TEMPORAL.RATE` and one that stops arriving
is `TEMPORAL.GAP`. Without it a bus log could only be graded against itself: the cadence was whatever
the log happened to contain, and a node transmitting at the wrong rate — or two nodes answering one
id — produced no finding at all. An attribute this reader cannot use is not a statement about the
bus and becomes no declared rate: a different attribute name, a cycle of zero or less, a value that
is not a number, or an id the database does not define.

**One log, more than one bus.** A vehicle has several CAN buses and `candump -l can0 can1` writes
them all to one file — and a CAN id is per-bus: id `0x100` is one message on the powertrain bus and
something else entirely on the chassis bus. Decoded by id alone, two buses' frames land in the same
signal stream and its values and statistics blend two unrelated physical quantities. So when a log
carries more than one interface, streams are named `<interface>:<Message>.<Signal>` and the buses
stay apart; a single-bus log — which is nearly every log — keeps the names it has always had. Which
bus the `.dbc` describes is not something the log or the database says, so that is disclosed rather
than guessed: every frame from a bus the database does not describe was decoded from the wrong
definitions and is a plausible number rather than a measurement. Disclosed as a **fidelity** note
(`unmapped`), not as an unread source — every frame on every bus was read, and claiming otherwise
would tell a reader the verdict "speaks for the part that was" over a dataset none of which was
skipped.

**A partial DBC is the failure mode worth naming.** Bus traffic on an id the database never defines
decodes into nothing, and so does a log line that is not a candump frame — and a run that passed over
that silently would read as a clean, certifiable verdict over whichever fraction of the bus the `.dbc`
happened to cover. Both are traffic that was there and went into no stream, so both are disclosed as
unread and raise a warning:

```
#   [warning] COVERAGE.SOURCE_UNREAD  dataset
#       1 source(s) the dataset declares were not read (can id 0x4a2), so every result below speaks
#       for the part that was
```

**Vector BLF is read, not only candump.** Almost no vehicle CAN is logged as candump text: CANoe,
CANalyzer, CANape and every Vector interface write **BLF**, and a `.blf` beside a `.dbc` used to
ingest to nothing at all — "no CAN log found alongside the .dbc", no report, no score. Both kinds of
log are read now, and a directory holding both is **one recording**: the frames merge, sort by
timestamp, and every signal decode, statistic, declared-range check and ECU provenance extraction
below applies to a BLF unchanged.

Which reader a log gets is decided by its **first bytes**, not its extension, so a BLF saved as
`.log` is still read as a BLF. Compressed and uncompressed containers both read, an object split
across two containers is reassembled rather than dropped, and a container declaring an expansion
past the run's decompression budget is refused **on the declaration**, before a byte of it is
unpacked. A BLF names its bus by channel number, so its streams are keyed `channel1:` where a
candump log's are keyed `can0:` — the file does not say which Linux interface a Vector channel is,
and inventing the correspondence would merge two buses that nothing says are the same one.

What a BLF holds and this reader does not decode is named rather than skipped: object types it
does not know, a container in an unknown compression, and **remote-transmission frames** — an RTR
frame requests data and carries none, so decoding signals out of its eight bytes would put a run
of fabricated zeros into the streams the checks then grade.

**CAN-FD is read, on both kinds of log.** A modern vehicle bus runs FD, and a frame carrying up to
64 bytes is where the signals a classic frame had no room for now live. `can-utils` writes such a
frame as `<id>##<flags><data>` — one character different from a classic line — and a BLF writes it
as a `CanFdMessage` or a `CanFdMessage64`. All three are decoded, and the FD flags are read as
what they are: how the frame was *transmitted*, which changes nothing about the signals a DBC
decodes out of it.

Two details a reader gets wrong quietly. An FD frame's **DLC is a code, not a length** — 9 through
15 mean 12, 16, 20, 24, 32, 48 and 64 bytes — so the payload's real extent comes from the object's
own valid-byte count; trusting the code keeps 13 bytes of a 48-byte frame and every signal past
them simply produces no sample. And a `CanFdMessage64` keeps its data **after** its header rather
than inline, so reading it at the inline offset yields forty bytes of header fields decoded as
though they were bus traffic.

Reading those payloads also required fixing the signal decoder itself: it assembled a
little-endian signal from the frame's **first eight bytes**, which is the same answer for a
classic frame and no answer at all beyond one. Every signal an FD database places past bit 63 —
the entire reason the bus carries 64 bytes — decoded to nothing, and a signal that decodes from no
frame has no stream, so nothing in the verdict said it was missing.

**PCAN-Trace and gzipped logs are read too.** A PEAK `.trc` is what PCAN-View and the PEAK driver
stack write, and a `.log.gz` is what a fleet's log rotation leaves behind. Both are read now, so
the four ways a team is likely to hold CAN — candump text, Vector BLF, PCAN-Trace, and any of them
gzipped — reach the same signals.

Five `.trc` layouts are in the wild and all are handled: versions 1.0, 1.1 and 1.3 put their
fields in fixed columns, while 2.0 and 2.1 declare their own order in a `;$COLUMNS=` line and are
read from that rather than from an assumed position. The `;$STARTTIME=` OLE automation date is
read too, so a trace lands on the same wall clock a candump log does. A trace records more than
bus traffic — bus load, error frames, adapter status — and those lines are **declined and
disclosed** rather than pushed through the DBC, as are remote frames, which request data and carry
none.

**A recording this reader cannot decode is not an absent one.** Most automotive CAN is logged in
binary, and a session recorded with more than one tool leaves a PEAK `.trc`, an ASAM `.mf4`, or a
gzipped candump beside the logs Veridex reads. It **names each of those as unread coverage**, so a
verdict built from a fraction of the bus says so rather than describing the directory as though it
held only what was read. What is deliberately
*not* named is anything that is not a recording — a README beside the data is not data, and filing
it here would make every honest directory report a hole.

A demo drive is a command away, recorded the way a vehicle actually logs one:

```sh
# a demo CAN drive as a Vector BLF: 10 s at 100 Hz on channel 1, CAN-FD frames 24 bytes wide in
# zlib containers, with a `.dbc` beside it. Append `railed-wheel` for a front-left wheel-speed
# sensor pinned at its rail for seven frames in ten — a signal that lives past byte eight, so it
# is a finding only a reader that read the whole FD payload can produce. Append `off-cycle` for a
# database that specifies a 20 ms cycle while the bus sends every 10 ms — a timing claim the drive
# does not meet, which is a finding only because the `.dbc`'s own `GenMsgCycleTime` is read.
cargo run -p veridex-demo --example make_demo_candbc -- /tmp/can-drive
veridex check /tmp/can-drive
```

**A database written for the wrong variant is the same gap seen from the other side.** The DBC can
also define a signal the bus's frames are too short to carry — bits 48–63 of a message whose frames
arrive four bytes long, which is what happens when the database comes from a different trim of the
same vehicle. Every frame is skipped for that signal, so it produces no stream at all: the report
named neither the signal nor its absence, and a log whose declared signals were a third missing
passed with a perfect data score. Those signals are now named the same way an undefined id is, worst
first, and separated by which fault they are — a signal carried by *none* of its message's frames is
a different thing from one that missed a few:

```
#   [warning] COVERAGE.SOURCE_UNREAD  dataset
#       1 source(s) the dataset declares were not read (dbc signal EngineData.WheelSpeedLE), so
#       every result below speaks for the part that was
```

Multiplexed signals are excluded from the rule: appearing in only some frames of their message is
what a multiplexed signal *is*, and reporting that would be a finding about honest data.

Past eight undefined ids — or eight short signals — the remainder is counted rather than listed —
still disclosed, in a sentence a person can read. A CAN log is one continuous timeline with no
episode boundaries and nothing that describes it in front of the frames, so it segments into a single
episode and `--metadata-only` is refused by name rather than answered with a guess.

And on an **ASAM MDF/MF4** measurement — the format every automotive fleet logger and CAN/vehicle-bus
recorder writes, and the one an autonomy team's vehicle-dynamics data arrives in. An MF4 is not a
directory of files but a linked graph of typed blocks: a header chains data groups, each holding a
channel group — sometimes several — whose channels describe fixed-offset fields inside every record
of one data block.
Veridex walks that graph with its own bounds-checked reader, takes each channel group's **time
master** as the timeline, applies each channel's `##CC` conversion, and emits one stream per measured
channel.

```sh
# a demo measurement: ~4 s at 100 Hz, records deflated into ##DZ chunks behind an ##HL header
# list — how a logger actually writes one. Append `clean`, `gap`, or `uncompressed`.
cargo run -p veridex-demo --example make_demo_mf4 -- /tmp/drive.mf4
cargo run -p veridex-cli -- check /tmp/drive.mf4   # fires STATISTICAL.SATURATED
```

```
#   [warning] STATISTICAL.SATURATED  episode 0 · stream `steering_angle`
#       stream `steering_angle`: 75% of values sit exactly at its maximum (2048) — a saturated or
#       clamped channel
```

The point of that finding is that it needs the *values*, not the file's shape: the records had to be
decompressed, untransposed, sliced at the right byte offsets, and run through the channel's `##CC`
conversion before anything could notice the wheel was pinned at its end-stop. Every numeric
conversion MDF defines is applied — linear, rational, the two value-to-value look-up tables,
value-range-to-value, and the algebraic formula a `##CC` type 3 stores as text — because a sensor's
calibration curve is not always a straight line, and reporting the raw count instead grades a
detector count as though it were a temperature. The formula is read by a parser over arithmetic,
parentheses, `X`, and a closed table of functions (`sin`, `sqrt`, `exp`, `log`, `pow`, `min`, `max`
and the rest); a formula written outside that — one calling a function the table does not name, or
referring to a *second* signal as `X2`, whose value a channel conversion has no access to — is
declined whole and disclosed as unread, never evaluated in part — a plausible wrong physical value
is worse than an unevaluated conversion, because nothing downstream can tell it was wrong. An MF4
channel is measured the same way a LeRobot feature is, so the whole statistical family reaches it — a buried
NaN, a 250x spike, a dead constant channel.

**A rig whose frames moved is not read as one that stood still.** A bag's `/tf` topic hands each
edge over as an open-ended transform, once per message, with nothing to bound one sample from the
next — so the reader keeps the first pose of each `(parent, child)` edge and drops the rest. That is
right for the `/tf_static` an unmoving rig republishes unchanged, and wrong for a pan-tilt head, an
articulated trailer or an arm: every result that *places* a sensor is then judged against the
geometry at the start of the log. An edge republished with a **different** pose is disclosed as
unread, naming the edges that moved, rather than being dropped in silence.

A `CompressedImage` in a codec this reader has no header parser for is **untried**, not broken: the
stream carries no measured sizes and `AUTONOMY.IMAGE_UNMEASURED` says so, rather than the frames
being reported as bodies that failed to decode. A frame that names a codec the reader *does* read and
whose header cannot be read all the same is the opposite — a truncated write or a dropped chunk — and
is reported as a body that broke. A payload of zero bytes needs no codec at all to recognize: nothing
compressed is nothing recorded.

**How the records are stored is not what they mean.** A logger deflates its records into `##DZ`
blocks and chains them through a `##DL` data list behind an `##HL` header list, flushing a chunk at a
time as the drive runs; `dz_zip_type` 1 additionally lays the bytes out column-major before deflating,
because like-typed bytes compress far better adjacently. All of that is storage. Generate the same
measurement both ways and the CDM hashes match exactly:

```sh
mkdir -p /tmp/packed /tmp/plain
cargo run -p veridex-demo --example make_demo_mf4 -- /tmp/packed/drive.mf4 clean
cargo run -p veridex-demo --example make_demo_mf4 -- /tmp/plain/drive.mf4  uncompressed
cargo run -p veridex-cli -- check /tmp/packed/drive.mf4 | grep 'CDM hash'
cargo run -p veridex-cli -- check /tmp/plain/drive.mf4  | grep 'CDM hash'   # the same hash
```

(Same *file name*, different directories: the dataset id is part of the hash, so two files named
differently would differ for a reason that has nothing to do with what was read.)

Every length in a compressed block is a claim the file makes about itself, and none of them is
trusted. The declared expansion is charged to the decompression budget before a decompressor is
pointed at the stream, each read is capped at that declared length, and a stream that produces fewer
bytes than it promised is reported rather than decoded — a short buffer would drop the tail of the
measurement in silence. A data list whose elements do not all resolve refuses the whole group, for
the same reason: half a list is not a shorter measurement, it is a misaligned one, because every
record after the missing chunk would be read at the wrong offset.

**An unsorted data group is read too.** A bus logger does not write one raster at a time; it writes
records as the samples arrive, several channel groups interleaved in one block, each record prefixed
with the `cg_record_id` of the group it belongs to. Veridex splits that stream back into one
contiguous stream per group, each at that group's own record length — and gives each its own clock,
because two channel groups are two independent timelines, and sharing one would make the cross-stream
temporal checks report the difference between two rasters as a defect.

A record's length is known only from its id, so an id no channel group claims leaves every later
record at an unknown offset. There is no partial answer to give: the whole group is refused and said
so, because decoding what came before it would silently truncate the measurement while the run still
read as complete.

What is still declined is declined out loud, as **unread** — the data is in the file and nobody read
it, so it raises `COVERAGE.SOURCE_UNREAD` rather than sitting in a note only `inspect` prints: a
`##DZ` holding something other than a `DT` record stream, an undefined zip type, a record id no
channel group claims, a variable-length signal-data group (its records are length-prefixed, not
fixed-stride, so slicing them at a fixed width would read every one at the wrong offset), a group
with no usable time master, a channel whose invalidation bit lies outside the invalidation bytes each
record carries (so its valid samples cannot be told from its invalid ones), a group declaring more
cycles than its block holds, a bit-packed big-endian field, a channel that runs past the end of its
record, a numeric `##CC` conversion left unevaluated. Non-numeric channels, the four text-valued
conversions and the samples the file itself marks invalid are **unmapped** instead, and cost the
reader nothing: a value-to-text conversion turns a code into a string, which a numeric stream has no
shape for, and the raw code is the honest thing to record.

**A sample the file marks invalid is not a measurement.** MDF appends invalidation bytes to each
record and gives a channel a bit in them, which is how a signal that is only present while a
subsystem is awake gets recorded: the samples taken while it slept are there in the record and are
declared invalid. Those bits are evaluated — an invalid sample yields no frame, so nothing summarizes
it and no timing check counts it as a measurement — and the count reaches the report per channel,
because a signal present for a tenth of a drive is summarized over that tenth and a mean and a range
alone do not say so. An invalid *master* value costs the whole record: it cannot be placed in time,
so it contributes no sample to any channel in the group.

**Bit-packed signals are read.** An MF4 carrying bus traffic does not store one signal per byte: a
12-bit pedal position starting three bits into a byte, a 4-bit gear packed above it in the same word,
a 10-bit signed steering angle — that is the ordinary case, not the exotic one. Little-endian integer
channels are decoded at any bit offset and any width up to 64 bits, sign-extended from the *field's*
own width so a negative sample is negative rather than a spike. Big-endian bit-packed fields are the
one exception, and are declined out loud: MDF's bit numbering for a straddling Motorola field is not
the DBC sawtooth, and a wrong reading there is a plausible number rather than a failure.

**The file already names its hardware.** An `##SI` acquisition-source block says which ECU, bus, I/O
device or tool produced a channel group's samples, and a channel may name a finer one of its own.
That is exactly the question `provenance.sensor` asks, so Veridex extracts it — qualified by the bus
or path the file gives, because two ECUs called `Gateway` on different buses are two sources:

```
#       sensor: Powertrain ECU (CAN) [known]
```

`known`, never asserted: it was read out of the measurement, not claimed by whoever handed it over.
A file that names no source claims none — and the report does not list the `##SI` mapping either,
because a mapped field is a statement that this run read something.

**And the file already says what the run was.** The header (`##HD`) links a comment, and that is
where a recorder writes the rest: CANape, INCA and the fleet loggers fill it with an XML
`<common_properties>` list of name/value pairs beside a free-text description. Veridex reads those
and routes each name through the same table every other adapter's free-form metadata goes through,
so `time_source`, `operator`, `license` and their accepted spellings mean the same thing whatever
format they arrive in:

```
#   provenance: 4/6 covered (66% — known 4, asserted 0, unknown 2)
#       license: CC-BY-4.0 [known]
#       sensor: Powertrain ECU (CAN) [known]
#       clock: PTP grandmaster [known]
#       calibration: missing
#       annotator: A. Operator [known]
#       upstream: missing
```

Until this landed, MF4 had the lowest provenance coverage of any format — `1/6` — on files that
stated five of the six, because the one standardized place for them was the one place not read. The
description is kept as metadata rather than guessed into an element: nothing says which of the six a
free-text sentence would be. An element read from a more specific block wins over a comment property
naming the same thing, so a comment cannot talk Veridex out of what the `##SI` blocks actually said.

The comment is file-controlled like everything else here, so it is bounded: at most 64 properties of
512 bytes each, only the five standard XML entities expanded, and a malformed comment yields nothing
rather than a guess.

MF4 records one continuous measurement rather than episodes, and its channels declare no nominal
sample rate — so `inspect` says both out loud rather than letting the checks that need them come back
clean:

```
#   coverage notes:
#       omitted:  episode-segmentation (MF4 records one continuous measurement)
#       omitted:  declared-rate (MF4 channels declare no nominal sample rate)
```

`--metadata-only` reads the `##HD`/`##DG`/`##CG`/`##CN` block tree alone — every channel's name and
raster and the cycle count each group declares — without opening or decompressing a single data
block, which is the cheapest way to inventory a large measurement.

It works on a **KITTI raw** drive too — and on the shape a great many hand-rolled autonomy rigs
copied from it: **one directory per sensor**, each with its own `timestamps.txt` and a `data/` folder
of one file per sample, with the calibration in text files beside the drive.

```sh
# a four-camera, LiDAR and GPS/IMU drive in the published KITTI layout
cargo run -p veridex-demo --example make_demo_kitti -- /tmp/demo-kitti
cargo run -p veridex-cli -- check /tmp/demo-kitti/2011_09_26/2011_09_26_drive_0005_sync

# the same drive with every Velodyne sweep empty, which nothing but the file's own length can see
cargo run -p veridex-demo --example make_demo_kitti -- /tmp/dead-lidar dead-lidar
```

Every fact comes out of the files. **Frames** are the lines of each sensor's own `timestamps.txt`, so
each stream carries the times that sensor was sampled at and the cross-stream checks compare them —
the `unsynced` variant is a LiDAR whose timestamps span two thirds of the others', and
`AUTONOMY.RIG_SYNC` reports it rig-wide — one finding about the rig rather than one per pair, which
is what reading the OXTS unit's three records buys: the drive is over the rig threshold, so the
rig-wide check answers instead of the pairwise `TEMPORAL.CLOCK_SKEW`. **Image sizes** come from each camera sample's own
`IHDR` — a fixed offset behind the PNG signature, so no pixel is decoded and the read is a bounded
prefix whatever the file's size. Without it the four cameras of every drive carried no dimensions at
all and the image rules abstained, which made the dead-camera fault — a stream of well-formed
zero-sized frames at the right cadence — unreportable on this format; the `shrinking-camera` variant
is a camera re-encoded at half size half-way through a drive, which every presence, cadence and
frame-count rule passes and `AUTONOMY.IMAGE_RESIZED` reports. With both sizes in the model — the one
the calibration states and the one the frames carry — the `wrong-resolution` variant is the other
case: `image_02` recorded at half size throughout while `S_02` still states the full one, which no
presence, tree or principal-point rule can see and `AUTONOMY.CALIBRATION_RESOLUTION` reports. **Point counts** come from each
sweep's own length: a KITTI `.bin` is `float32 [x, y, z, reflectance]` per point, so the count is the
file size over sixteen, read from `stat` with no point payload decoded — which is what catches a
drive whose LiDAR recorded nothing. **Calibration** is the real thing: the per-camera intrinsics and
the image size they were computed for from `calib_cam_to_cam.txt`, and the `velo -> cam` and
`imu -> velo` rigid transforms from the other two files, each rotation carried as a quaternion so the
calibration rules can check it. The three cameras hang off camera 0 by the rotation and translation
the calibration records between them, which puts every sensor in one tree for the spatial checks to
resolve through. **GNSS values** are the first three fields of each OXTS row — latitude, longitude,
altitude — summarized per dimension and named by what they are, which is what lets the plausibility
rules grade a drive. And `numsats`, the satellites the receiver tracked, becomes the **fix
availability**: zero of them is the row saying this position was not measured from the sky, so a
drive that lost it under a bridge is reported (`AUTONOMY.GNSS_NO_FIX`) rather than abstained on. The
position is still recorded — unlike a `NavSatFix` whose `STATUS_NO_FIX` disclaims its own
coordinates, an OXTS row reports a blended inertial position and disclaims nothing, and dropping it
would be the reader deciding the row was lying.

The same rows carry the **inertial** half of the OXTS unit, and it is read as two further streams:
`oxts/pose` (roll, pitch, yaw and the forward/left/up velocities) and `oxts/imu` (the vehicle-frame
accelerations and angular rates). That matters beyond the extra numbers. A rig episode is three
rig-sensor streams across two AV-native modalities, and a KITTI drive read for its position alone
carried **two** — so rig-wide sync, calibration completeness, calibration plausibility and
per-sensor frame resolution all stood down on the format those checks were written for, with the
published calibration sitting beside them unexamined. A drive whose `K_0N` principal point came from
a 1920-wide calibration now reports `AUTONOMY.CALIBRATION_IMPLAUSIBLE`; before, it passed.

Every one of the thirty fields `dataformat.txt` defines is either mapped or named as unread, and a
test reads those field numbers back out of the report: the map-frame velocities and the
forward/left/up accelerations and rates (the mapped measurements in another frame), the two accuracy
estimates, and `navstat` with the three mode flags are the ones this reader does not use.

Three things this reader deliberately does not claim.

A KITTI timestamp is a **naive** civil time — `2011-09-26 13:02:25.964389445`, with no offset. It is
read as UTC, which is exact for every interval (rate, gap, jitter, span, cross-sensor drift are all
differences) and is an assumption about the absolute instant alone. The assumption is recorded in the
dataset's metadata rather than left in the reader.

The sensors are **not named by the files**. The rig is famous and the files say nothing about it, so
`provenance.sensor` stays unknown rather than being filled in from what a reader of this format
happens to know. `calib_time`, which the calibration files do state, is read.

A sensor directory this reader has no modality for, a `timestamps.txt` line that is not a timestamp,
and a `data/` folder holding fewer samples than the timestamps state are each **disclosed** rather
than passed over: the frames are the samples the manifest and the directory agree on, and
`COVERAGE.SOURCE_UNREAD` names the difference. A part-uploaded drive must not read as a shorter one.

`--metadata-only` reads the per-sensor `timestamps.txt` and nothing else: the sensor inventory, each
one's modality, and the sample count every manifest states, which is this format's declared episode
length. No sample is opened, and like every other format the run carries **no frames** — so the
temporal family abstains and says so. The sample times are in those manifests and are deliberately
not materialized: a run that emitted them would answer the timing questions while its coverage note
said it had read nothing.

Nothing is read whole into memory. Every sample is an independently addressed file, so a frame's
content fingerprint is streamed through a fixed buffer — the same way the container readers
hold one chunk, page or data group at a time rather than the file.

## Reading a dataset you have not downloaded

One source is not a file at all. `veridex check hf://org/name --metadata-only` reads a dataset's
manifest straight from the Hugging Face Hub — `meta/` and the dataset card, a few hundred
kilobytes — and runs the manifest half of the catalog over it. It is the fastest way to answer "is
this the dataset I think it is, and does it declare what I need" for a repository too large to pull.

Two layouts are read: a **LeRobot** dataset (`meta/info.json` and what sits beside it) and an
**RLDS/TFDS** export (`dataset_info.json` + `features.json`). Which one a repository holds is settled
by asking for each layout's first required file in turn — one request per layout, against a path
fixed in the source. A TFDS export is usually published one version directory deep, so the directory
can be named in the reference: `veridex check hf://org/name/my_dataset/1.0.0 --metadata-only`. It is
named by you and never discovered, because a path the server chose would undo the fixed file list —
and two directories in one repository are two datasets, so the id carries the path.

The list of files requested is fixed in Veridex's source, not discovered from anything the server
returns, so a hostile repository cannot enlarge it. Requests and any redirect they follow are
restricted to the Hub's own hosts over HTTPS. No credential is read from your environment or your
filesystem, so a private dataset answers 401 and is reported as private — forwarding a token you
happen to have to a host you did not name in the command is not a validator's decision to make.

The manifest is staged in a temporary directory and read by the ordinary local adapter, so a remote
check and a local check of the same manifest are the same code reading the same bytes. Nothing is
written outside that directory, and it is removed when the command returns. Two things follow:

- The dataset is identified as `org/name` — the repository, not the temporary directory. A local
  copy of the same dataset is identified by its directory instead, so the two are deliberately
  different datasets to the content hash: one is "this Hub repository", the other "this directory".
- A remote run is a metadata-only run, with every refusal that comes with one. It cannot pass a score
  gate and cannot be certified.

### Which commit was read

`hf://org/name` names a branch, and a branch moves. The commit the Hub actually served the manifest
from is recorded as the dataset's `hub_commit` metadata, so it binds into the content hash and is
printed by `veridex inspect` beside the hash it produced:

```
Dataset: lerobot/pickplace
  format:   lerobot
  CDM hash: 6b1f…
  source:   hf://lerobot/pickplace@main (commit 0c1e9f…)
```

`veridex check` prints the same line as a footer under its report, so the commit sits with the
verdict it produced.

Re-run against that commit — `veridex check hf://org/name@0c1e9f… --metadata-only` — and the read is
pinned to those exact bytes. Two reads of one repository at two commits are two datasets to the
content hash, which is the point: a hash that could not tell them apart would let yesterday's result
stand for today's data.

A manifest is several requests, so a branch can move part-way through one. Veridex refuses a read
whose responses name two different commits rather than stitching half of each into a dataset that
never existed, and the refusal names the commit to pin to. If the Hub names no commit at all, nothing
is recorded and the run says so — an invented commit would be worse than none.

Anything past the manifest is refused rather than downloaded — `veridex check hf://org/name` without
`--metadata-only` says so and names the option that works. Veridex validates; it is not a downloader.
This is also the only network path in the tool: a certificate still verifies with no network at all.


## What no adapter does

None of them decode pixels, and none infer a clock a format does not record. Where a format cannot
express something, the CDM says so and the checks that would have needed it abstain out loud rather
than passing quietly — see [checks.md](checks.md) for the disclosures that carry that.
