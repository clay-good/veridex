# The mutation sweep

Veridex's thresholds are its product. A check that fires at the wrong number is worse than no
check, so the house instrument for finding an unpinned threshold is a **comparison-flip sweep**:
every `>` becomes `>=`, every `<` becomes `<=`, and back, one at a time, and the test suite is run
against each mutant. A mutant the suite does not notice is a boundary nothing holds in place.

Run it with the script in the session scratch (`sweep_targeted.py`), one worker per shard, each in
its own worktree copy:

```sh
python3 sweep_targeted.py <worktree> <mutants.json> <results.json>
```

## What a survivor means

A survivor is a question, not a verdict. Three answers are legitimate, and telling them apart is the
whole work:

| Class | What it is | What to do |
| --- | --- | --- |
| **A real rule** | The comparison states something a reader or a flag promises, and moving it by one changes an answer someone depends on | Pin it with a test that fails under the mutant, and red-prove that |
| **A cost ceiling** | `MAX_*` and the budgets: a bound far from any honest input, chosen to stop a crafted one | Leave the exact value unpinned. What is worth testing is that **tripping it is reported**, which the budget tests already do |
| **Provably equivalent** | Another invariant makes the flipped case unreachable, or a later clip makes it harmless | Record the argument at the site; do not write a test that cannot fail |

## The sweep of 2026-11-24 — every adapter and decoder

338 comparisons across `crates/veridex-core/src/adapter/`, judged by each file's own format tests
plus the crate's unit tests: **110 killed, 220 survived, 7 did not compile, 1 timed out** (a flipped
loop bound that spins; the harness bounds each mutant at 600 s and records the timeout rather than
counting it a survivor).

The survivors by file — `cdr.rs` 27, `candbc/blf.rs` 23, `mdf4.rs` 22, `hdf5/format.rs` 19,
`zarr/mod.rs` 19, `hdf5/mod.rs` 18, `kitti.rs` 13, `mcap.rs` 13, `zarr/store.rs` 12, `sqlite.rs` 10,
`lerobot.rs` and `rlds.rs` 9 each, the rest fewer — are a map of where the sweep's reach ends, not a
list of defects. Sorted into the three classes above: **67 cost ceilings**, **52 buffer bounds**
(an offset or length comparison whose flipped case needs an input crafted to land exactly on a
buffer's end), and **101 candidate rules**, of which eight were real.

### The eight that were real

| Site | The rule | Pinned by |
| --- | --- | --- |
| `sqlite.rs` `payload_len <= max_local` | A row whose payload is exactly `U - 35` bytes is kept whole on its page | `rosbag2_adapter::a_row_exactly_on_the_local_payload_limit_is_read_from_its_page` |
| `adapter/mod.rs` `size > limit` | `--max-source-bytes N` admits a file of exactly `N` | `source_size::a_file_exactly_at_the_ceiling_is_read_and_one_byte_over_is_refused` |
| `adapter/mod.rs` `*fraction > 1.0` | `--sample-fraction 1.0` is the whole dataset, not one past the range | `sampling::a_fraction_of_exactly_one_is_the_whole_dataset_and_still_says_sample` |
| `kitti.rs` `*w >= 0.0` | `S_0N: 0.0 0.0` states no image size; `Some(0)` would put every principal point outside its own image | `kitti_adapter::a_calibration_that_states_a_zero_image_size_states_no_size` |
| `cdr.rs` `width > 0` | An unconfigured `CameraInfo` of all zeros declares no size, for the same reason | `cdr::tests::an_unconfigured_camera_info_declares_no_image_size` |
| `cdr.rs` `nanosec >= 1_000_000_000` (the **second** one, in `decode_header_seq`) | A ROS 1 sequence is only believed behind a normalized stamp | `cdr::tests::a_ros1_sequence_behind_an_unnormalized_stamp_is_not_believed` |
| `lerobot.rs` `fps <= 0.0` | A declared rate of zero is carried as stated and never used as a divisor | `lerobot_adapter::a_declared_fps_of_zero_cannot_stand_in_for_a_missing_timestamp_column` |
| `mdf4.rs` `bit_offset < 8` | `cn_bit_offset` is the offset *within* a byte, so 0-7; an 8 read literally shifts the field a byte past where the signal sits | `mdf4::tests::a_bit_offset_past_the_byte_is_not_a_channel_this_reader_decodes` |

### Worked arguments for the equivalents

Three representative ones, because the reasoning is the reusable part:

- `rlds.rs` `if shift >= 64` — the varint loop advances `shift` by 7, so it takes the values
  0, 7, … 56, 63, 70 and **never 64**. Flipping to `>` moves the refusal from 64 to 70 across a gap
  no input can land in.
- `sqlite.rs` `reserved >= page_size` — the clause beside it, `page_size - reserved < MIN_PAGE_SIZE`,
  already refuses `reserved == page_size`. Either spelling also keeps the subtraction from
  underflowing, which is the other reason the first clause is there.
- `mdf4.rs` `bits == 0 || bits >= 64` in `sign_extend` — flipped, a 64-bit value takes the shift
  path, where `shift = 64 - bits` is zero and `((value << 0) as i64) >> 0` is the same `value as
  i64` the guard clause returns. The clause is defensive at that end, not load-bearing.
- `zarr/store.rs` `grid[d] * chunks[d] < shape[d]` — flipped, the chunk-grid walk visits one
  position past the array's extent when a dimension is an exact multiple of its chunk size. The
  copy is harmless: `copy_chunk_into_row` clips each extent to `dims[d] - origin[d]`, which is zero
  there, and returns without writing. The `<` is still right — it is the difference between
  loading a chunk that is part of the array and one that is not.

## The same sweep over new code

The rule this project follows for its own changes: every comparison added by a change is swept
before it ships. The November 2026 run over the adapters' and checks' new code (KITTI's image and
OXTS reading, the two new calibration rules, the registry's bounds, the label's cell renderer) found
four comparisons — the others are `==` and `is_empty`, which this sweep does not mutate — and two of
them were rules worth pinning:

| Site | The rule | Pinned by |
| --- | --- | --- |
| `kitti.rs` `*w > 0.0` | `S_0N: 0.0 0.0` states no size | `kitti_adapter::a_calibration_that_states_a_zero_image_size_states_no_size` |
| `label.rs` `out.chars().count() < flattened.chars().count()` | An ellipsis claims text was cut, so a value of exactly 120 characters must not carry one | `certificate::a_label_marks_a_cut_value_and_only_a_cut_one` |

The other two are cost ceilings (`registry.rs`'s 1 MiB record ceiling and the image-header prefix),
where the exact boundary is not a promise and what is tested is that exceeding it is refused.

The December 2026 stretch (declared stream offsets, pack namespaces, the sequence check's silence
classification) added five comparisons. Two were rules worth pinning, and both had survived:

| Site | The rule | Pinned by |
| --- | --- | --- |
| `autonomy.rs` `*d as f64 > Self::SILENCE_PERIODS * median` | A silence is what `TEMPORAL.GAP` reports, which is strictly over three periods, so an exact-3x interval is no silence | `checks::a_silence_is_exactly_what_the_gap_check_reports_and_no_more` |
| `autonomy.rs` `**d as f64 <= Self::SILENCE_PERIODS * median` | An exact-3x interval still belongs to the cadence whose regularity is judged | the same test |

The first flip was masked by the second: the two filters overlap at exactly 3x, so only a stream
with a real silence *and* sparse exact-3x intervals tells them apart (the flip counts each one as
another silence). The other three are not promises. `coefficient_of_variation(&rest) <=
MAX_INTERVAL_CV` matches the outer gate's own boundary at a float CV nothing aims for;
`coefficient_of_variation`'s `mean <= 0.0` is unreachable with a non-empty `rest`, because intervals
are filtered to positive before it; and `stream_offsets_ms`'s one-day ceiling is a sanity bound whose
refusal above it is what is tested.

The mid-December 2026 stretch (recorder pauses kept out of `TEMPORAL.JITTER`, the bare `std_msgs`
float and float-array decoders, and saturation's two-rail exemption) was swept with 13 mutants, a
few of them condition removals rather than flips. Six were killed at once and six were rules worth
pinning:

| Site | The rule | Pinned by |
| --- | --- | --- |
| `temporal.rs` `s.0 <= silence.0` / `s.1 >= silence.1` | A timeline whose first or last frame is the edge of the silence was recording on that side of it, so it witnesses the pause | `checks::a_recorder_pause_does_not_make_every_stream_jitter` |
| `temporal.rs` `intervals.len() < Self::MIN_INTERVALS` (after the pause filter) | Seven intervals left once a pause is out are too few to judge; eight are judged | the same test |
| `statistical.rs` `dims.len() <= 1` | The two-rail exemption is for a single-value channel; a flag inside a vector is graded as a dimension | `mcap_adapter::a_bare_std_msgs_number_is_measured_and_a_mode_flag_is_not_called_clamped` |
| `statistical.rs` `sat.max.fract() == 0.0` | Both rails must be whole numbers: a channel on 0 and 0.5 is clamped, not a flag | the same test |
| `cdr.rs` the `std_msgs/` prefix on `Float64` | `Float64` is read from `std_msgs` only, like `Float32` | the same test |

The thirteenth, `dims > data.len() / 12` in the multi-array decoder, is provably equivalent: each
dimension the loop reads consumes its 12 bytes or fails, so a looser bound cannot run past the body.
The argument is recorded at the site. Separately, a sweep that runs every prefix and 64 byte flips
of each parity fixture through the decoder dispatch
(`rosmsg::tests::every_decoder_survives_a_truncated_or_damaged_body_under_every_type_name`) now
covers the no-panic promise for every message the reader decodes, not only the eight decoders the
older sweep in `cdr.rs` names.

## `semantic.rs` and `video.rs`

The two check files no earlier sweep had covered were swept in December 2026: 18 comparison flips.
Against the targeted tests 10 survived, but that run had left out `tests/video_rollup.rs`. Rerun
against the video tests in full, four more were killed. Of the six survivors, two (both halves of
one guard) were a rule worth pinning:

| Site | The rule | Pinned by |
| --- | --- | --- |
| `video.rs` `df > 0.0` / `of > 0.0` in the fps comparison | A zero rate on either side is not a rate to compare: declared, it is `temporal.rate-validity`'s finding; observed, the file was not measured | `video_rollup::a_zero_rate_on_either_side_is_not_an_fps_mismatch` |

The other four are provably equivalent, with the argument at each site. A frame-count delta that
reaches the rollup is never zero. A zero observed rate makes the frame-gap ratio zero. And the
`episodes`/`readable` counters are created by incrementing them, so they are never zero.

## `structural.rs` and `provenance.rs`

The last two check files without a sweep, in December 2026: 33 comparison flips. All six in
`provenance.rs` were killed. In `structural.rs`, 21 of 27 were killed and six survived. One of the
six sits inside a message string, which the harness cannot tell from code. Two had already been
argued equivalent at their sites (`present_in.len() >= total` and the tracked-pairs ceiling). The
other three were rules worth pinning:

| Site | The rule | Pinned by |
| --- | --- | --- |
| `structural.rs` `missing_count > shown.len()` | When every missing index is listed, the message adds no "(0 more)" | `checks::an_ordinary_index_gap_is_still_reported_exactly` |
| `structural.rs` `distinct < Self::MIN_DISTINCT_FRACTION` | A stream with exactly 80% distinct frames is near-duplicate evidence: the floor is "at least" | `checks::a_stream_exactly_at_the_distinct_floor_is_evidence` |
| `structural.rs` `n.len() > 1` in `carries_a_vector` | With no declared shape, one named dimension is a flag and two are a vector | `checks::one_named_dimension_is_a_flag_and_two_are_a_vector` |

With this, every file under `src/checks/` has been swept at least once.

## The media probes

`media.rs` (the MP4 box walk) and `media/matroska.rs` read video containers straight from the
dataset, and neither the adapter nor the check sweeps reached them. The December 2026 run flipped 36
comparisons: 15 killed, 21 survived. `matroska.rs` had no unit tests of its own, and most of its
survivors traced back to that. Eight were rules (width and height share a row), now pinned:

| Site | The rule | Pinned by |
| --- | --- | --- |
| `matroska.rs` `buf.len() > 8` in `uint` | An EBML unsigned integer may be a full eight bytes | `media::matroska::tests::an_unsigned_integer_is_up_to_eight_bytes` |
| `matroska.rs` `TimestampScale` `*n > 0` | A scale of zero leaves the format's default of 1 ms | `media::matroska::tests::a_timestamp_scale_of_zero_leaves_the_format_default` |
| `matroska.rs` `PixelWidth` / `PixelHeight` `*n > 0` | A zero dimension declares no size, as with KITTI and `CameraInfo` | `media::matroska::tests::a_zero_pixel_dimension_declares_no_size` |
| `matroska.rs` `DefaultDuration` `*ns > 0` | A zero duration is no rate; the rate is measured from the blocks instead of reported as infinite | `media::matroska::tests::a_default_duration_of_zero_is_no_rate_and_the_blocks_are_measured_instead` |
| `matroska.rs` `blocks > 1` in `longest_gap_ns` | One block states no gap | `media::matroska::tests::one_block_states_no_gap` |
| `matroska.rs` `step < 0` | Two blocks on one timestamp are a zero step, not a backwards one, so the track's gaps stay measurable | `media::matroska::tests::two_blocks_on_one_timestamp_still_leave_the_gaps_measurable` |
| `media.rs` `count > 0` in the `stts` walk | A run of zero samples describes no gap | `media::tests::a_run_of_zero_samples_describes_no_gap` |

The other thirteen:

- **Four cost ceilings:** `MAX_MOOV_BYTES`, `MAX_TRACKS`, `MAX_BLOCKS` and `MAX_ELEMENT_BYTES`.
- **Three equivalents in `measured_fps`**, argued at the site.
- **Six buffer bounds**, two of them already argued in `media.rs`'s box walk. In each, the flipped
  case is an element that ends exactly at its buffer's end, or a loop entered once more on an empty
  slice that the next read refuses.

## Two things the harness gets wrong if you let it

**A mutant that does not compile is not a survivor.** `x as f64 <= y` flipped to `x as f64 < y`
does not parse (`f64 <` opens generic arguments), and a harness that greps test output for
`FAILED` reads the compile error as a clean run. That happened in the December 2026 stretch and
reported a killed mutant as a survivor. Build first, judge the test run by its exit code, and write
the flip with the cast parenthesized.

**Three answers, and the third is the common one.** Of the survivors looked at by hand here, the
provably-equivalent class was the largest, and in every case the argument came from somewhere other
than the line itself: an invariant on the loop variable, a clause beside it, a clip downstream. That
is why the triage cannot be done from the survivor list alone.

**A line of text is not a site.** Survivors are reported by source line, and a repeated line is two
different sites: `cdr.rs` has two copies of `nanosec >= 1_000_000_000`, one covered since the
beginning and one that nothing touched. Triage from the mutant's byte offset, not from its line.

**A targeted run under-kills.** Each mutant is judged by the test targets that cover its file, which
is what makes a 338-mutant sweep finish in hours instead of days — but a target list that omits a
test is indistinguishable from a boundary nothing holds. `--test cli` does not compile the binary's
own unit tests, so an earlier CLI sweep reported every one of them as a survivor; the fix was to run
`-p veridex-cli` whole. Before believing a survivor, re-apply its mutant by hand and run the suite.
