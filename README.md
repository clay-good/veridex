# Veridex

[![CI](https://github.com/clay-good/veridex/actions/workflows/ci.yml/badge.svg)](https://github.com/clay-good/veridex/actions/workflows/ci.yml)

**Know if your robot data is safe to train on — in one command.**

Physical-AI teams lose weeks (and models) to bad data: mismatched clocks, corrupted episodes,
and datasets with no record of where they came from. As little as **0.3% poisoned data can
backdoor a policy**, and pooling the wrong data can make your model *worse*. Today there's no
fast, neutral way to check.

Veridex is that check. Point it at a dataset and it tells you — across any format — whether the
data is clean, correctly time-synchronized, and traceable to its origin, then stamps it with a
portable, signed **trust certificate** you can hand to anyone.

```sh
veridex check my-dataset/
```

This is a real run, against the demo recording the [Quickstart](#quickstart) builds — every finding
with its location and message, and the training *risk* and the *remedy* for anything at warning or
error. Trimmed to fit: the terminal also prints the CDM content hash and a per-episode rollup with
the worst episode first, and the nine informational findings are elided here, `--full` adding their
risk and remedy too.

```
Veridex report
  Status:   FAIL   Trust: 76 (C)  [data 81 · provenance 66%]
  Findings: 1 error · 1 warning · 9 info
  By category: provenance 3 · semantic 2 · statistical 2 · structural 2 · temporal 2

Findings:
  [error] TEMPORAL.CLOCK_SKEW  episode 0
      episode 0: streams `/camera/image` (clock `mcap-log`, span 990.0 ms) and `/joint_states` (clock `mcap-log`, span 1200.0 ms) drift by 210.0 ms
      risk:   Clock drift mis-aligns observations and actions: the policy learns to act on stale or future observations.
      remedy: Re-synchronize the streams against a common time base, or record and apply per-stream latency offsets.
  [warning] TEMPORAL.END_OFFSET  episode 0
      episode 0: on clock `mcap-log`, stream `/camera/image` ends 210.0 ms before `/joint_states`
```

## Why it's useful

- **One command, any format.** LeRobot (v2.0/2.1/3.0), RLDS/TFDS (what Open X-Embodiment ships in), HDF5 (what
  robomimic and most lab collectors write), Zarr (what Diffusion Policy and UMI ship in), MCAP,
  ROS 2 rosbag2 (both storage plugins — `.db3` / `.db3.zstd` and the `.mcap` shards Jazzy records by
  default), ROS 1 rosbag (`.bag`, where a great deal of pre-ROS 2 robot data still sits), CAN+DBC
  (candump text, Vector BLF — the binary format most vehicle traffic is recorded in — PCAN-Trace,
  any of them gzipped, classic frames and CAN-FD),
  ASAM MDF/MF4, and KITTI raw (a directory per sensor) all map
  into one Canonical Dataset Model, so you check them the same way — no per-format tooling.
- **Catches the failures that quietly ruin training.** Clock skew across sensors, broken episode
  boundaries, timeline gaps, duplicate frames, a video whose frame count no longer matches the
  actions it is paired with, the teleoperation session that dropped so the robot never moved, an
  episode whose arrays disagree about their own length, a camera whose calibration is present and
  arithmetically impossible, a sensor rig whose transform tree is connected but gives one frame two
  different parents so nothing says where that sensor sits, a mount transform whose rotation
  quaternion is not a unit quaternion so every point it places lands at the wrong distance from the
  rig, the LiDAR whose driver lost its sensor and published ten minutes of perfectly-timed empty
  point clouds,
  the LiDAR beside it whose publisher named the coordinate fields `X`, `Y`, `Z` so no loader can
  read the geometry out of a sweep that is otherwise perfect, the camera beside it that did the same and published a full recording of frames
  declaring no pixels, the camera that changed resolution part-way through so a fixed-input policy
  trains on whatever the loader resampled and the intrinsics fit neither half, the mobile base
  commanded at its speed limit for a whole run, the sensor whose message bodies did not survive the
  recording so every number reported about it was computed from the fifth that did, the vehicle-bus
  signal a mismatched database defines past the end of the frames the bus really carries so it
  decodes from none of them, the fleet measurement whose conditional signals the file itself marks
  invalid — each reported with the *training risk* it creates and a *remedy*.
- **Proves where data came from.** Which sensor, clock, calibration, annotator, license, and
  upstream dataset produced each segment — read out of the dataset itself wherever it says so, and
  it usually does: a `robomimic` file's `env_args` names its robot, a DBC's `BO_` line names the ECU
  that transmitted, an MF4's `##SI` block names the acquisition device, a Hugging Face card names
  its source datasets and annotation creators, and `ros2 bag record --custom-data` puts whatever
  else a team wants on the record. Every one is `known` — extracted, never claimed — and what a
  source does not say stays missing rather than being invented
  ([what each format supplies](docs/checks.md#what-each-format-can-supply)). Then surfaced, scored,
  and emitted two ways: as a signed trust certificate, and as Croissant + W3C PROV documents
  (`veridex provenance --emit`) for tools that speak them. The Croissant carries what Veridex actually extracted — name, license, creator
  *when a person was actually named*, the CDM hash, and every provenance element with its class and
  the **scope** it describes (`dataset`, or the episode it was recorded for — so lineage recorded for
  one episode of a thousand does not read as the dataset's; the PROV document says the same with
  `veridex:partialProvenance`) — and deliberately omits `datePublished`,
  `url` and `version`, which it has no honest value for. A Croissant validator warns about exactly
  those three; it will not warn about anything Veridex made up.
- **A number you can trust and share.** A deterministic 0–100 trust score and A–F grade. Same
  dataset and the same Veridex version always yield the same result — including from inside the
  dataset directory, so a certificate issued anywhere verifies anywhere — and the signed certificate
  verifies **offline**.
- **Never touches your data.** Veridex only reads and reports. It never mutates your dataset: if
  `certify` would default its output into the dataset directory (running it from *inside* one), it
  refuses and asks for `--out` rather than writing there.

## Why it's different

Every major player — Hugging Face/LeRobot, Rerun, LanceDB, NVIDIA — is a *destination* that wants
your data in *their* format. None can be the neutral verifier *across* formats. Veridex takes the
one position an incumbent structurally can't: **Switzerland** — cross-format, and the only one that
also captures **provenance**.

## How it works

```mermaid
flowchart LR
    A[Your dataset<br/>LeRobot · RLDS/TFDS · HDF5 · Zarr · MCAP · rosbag2 · rosbag · CAN+DBC · MF4 · KITTI] --> B[Adapter]
    B --> C[Canonical Dataset Model<br/>one neutral shape]
    C --> D[Validation engine<br/>structural · temporal · statistical · semantic<br/>video · autonomy · provenance checks]
    D --> E[Trust score<br/>0–100 · A–F grade]
    E --> F[Signed certificate<br/>portable · verifiable offline]
    D --> G[Human + JSON report]
```

A single flow: whatever format your data arrives in, an **adapter** maps it into the Canonical
Dataset Model. The **validation engine** runs the same checks over that neutral shape, a **trust
score** summarizes the result, and a **signed certificate** makes it portable — anyone can verify
it later without re-running Veridex. Every check and the findings it can emit are cataloged in
[docs/checks.md](docs/checks.md). Working with an autonomy sensor rig? Start with the
[autonomy quickstart](docs/autonomy-quickstart.md).

```mermaid
sequenceDiagram
    participant You
    participant CLI as veridex
    participant Core as veridex-core
    participant Cert as Certificate

    You->>CLI: veridex check dataset/
    CLI->>Core: load via adapter → CDM
    Core->>Core: run the check catalog (7 families)
    Core-->>CLI: verdict + trust score + report
    CLI-->>You: report (terminal + JSON)

    You->>CLI: veridex certify dataset/ --key issuer.key
    CLI->>Cert: sign verdict
    Cert-->>You: portable trust certificate

    Note over You,Cert: Later, anywhere — no re-check needed
    You->>CLI: veridex verify dataset/ --certificate c.json
    CLI-->>You: ✓ trusted (offline)
```

## Commands

```sh
veridex check      <dataset> [--json | --sarif | --html] [--sample-episodes <n> | --sample-fraction <f> | --metadata-only]  # validate + report
veridex check      hf://org/name --metadata-only                  # check a Hub dataset's manifest, without downloading it
veridex check      --print-config [--config f.toml] [--profile p]  # print the effective config
veridex check      <dataset> --redact                             # a report you can share
veridex check      <dataset> --sarif --out veridex.sarif          # write the report to a file
veridex certify    <dataset> --key issuer.key [--profile world-model-ready]  # issue a signed trust certificate
veridex verify     <dataset> --certificate c.json --key pub.key   # verify offline (issuer required)
veridex provenance <dataset> --emit croissant                     # extract + emit provenance
veridex inspect    <dataset>                                      # summarize the dataset
veridex checks                                                    # list the built-in check catalog
veridex explain TEMPORAL.CLOCK_SKEW                               # what one code in a report means
veridex registry publish --registry ./reg --certificate c.json    # publish a certificate where anyone can look it up
veridex registry lookup  --registry ./reg <hash|dataset>          # has anyone certified these bytes, and does it still stand?
veridex diff       <old.json> <new.json>                         # diff two report JSONs
veridex watch      <dataset> [--interval <secs>] [--iterations <n>]  # re-validate as it records
veridex attest     <dataset> --key producer.key --set clock=ptp   # sign provenance you can vouch for
veridex label      --certificate c.json --key pub.key            # a Markdown label for a dataset card
veridex keygen     issuer                                        # write issuer (secret) + issuer.pub
```

**Exit codes.** `check` and `certify` carry the *verdict*: `0` pass · `10` pass-with-warnings ·
`20` fail · `2` tool-error. Everything else — `inspect`, `provenance`, `label`, `verify`, `checks`,
`diff`, `attest` — exits `0` when it did its own job, whatever the dataset's verdict, and `2` when it
could not. Two consequences worth knowing before scripting them:

- **`certify` writes the certificate and then exits `20` for a failing dataset.** The document is
  issued — a certificate records what is true, and `fail` is a fact like any other — so
  `veridex certify … && upload` silently uploads nothing for exactly the datasets whose certificate
  says the most. Split the two steps, or gate on the exit code deliberately.
- **`verify` exits `0` for a valid certificate that says `fail`.** It is answering "is this document
  genuine and about this data", not "is the data good". A CI gate keying on `verify`'s exit code
  alone passes a failing dataset; read `status` from `--json`.

Built on a Rust core (`veridex-core`) with a `veridex` CLI and a Python package (`import veridex`,
built locally with maturin — not yet published to PyPI) that produce identical verdicts. Pass a
config to Python explicitly (`veridex.check(path, config=open("veridex.toml").read())`) — unlike the
CLI, an import never picks one up from the working directory.

## Install

Neither crate is on crates.io yet — v0.1.0 is the first release — so today the `veridex` binary
comes from this repository. Both paths need a Rust toolchain ([rustup](https://rustup.rs/)) and put
`veridex` on your `PATH`:

```sh
cargo install --git https://github.com/clay-good/veridex veridex-cli   # no clone needed
cargo install --path crates/veridex-cli                                # from a clone
```

Once v0.1.0 ships this becomes `cargo install veridex-cli`; until then that command fails, because
there is nothing there to install. The [Quickstart](#quickstart) below installs nothing and runs out
of a clone with `cargo run`, which is the shorter path if you only want to try the demo.

## Quickstart

```sh
cargo build

# generate a demo MCAP with a synthetic cross-stream clock skew. Append a variant name to write a
# different fault instead — `clean`, `stuck`, `late-start`, or one of the autonomy-rig variants
# `av`, `av-miscalibrated`, `av-ambiguous-tf`, `av-dead-lidar`, `av-dead-camera`, `av-ego-jump`, `av-null-island`,
# `av-truncated-lidar`,
# `av-corrupt-bodies`, `av-split-rig`, `av-unstamped`, `av-uncalibrated-camera`, `av-lossy-camera`,
# `av-no-fix`, `av-mislabelled-cloud`, `av-sick-lidar`, `av-simulated`, `av-big-endian`, `av-railed-gyro`. An unknown variant is refused, never silently
# substituted, and the refusal names the ones it knows.
cargo run -p veridex-demo --example make_demo_mcap -- /tmp/demo.mcap

# validate it — prints a report and exits non-zero on failure
cargo run -p veridex-cli -- check /tmp/demo.mcap

# summarize the Canonical Dataset Model (structure + provenance coverage)
cargo run -p veridex-cli -- inspect /tmp/demo.mcap

# machine-readable output
cargo run -p veridex-cli -- check --json /tmp/demo.mcap

# re-validate a dataset while it is still being recorded (Ctrl-C to stop)
cargo run -p veridex-cli -- watch /tmp/demo.mcap --interval 2

# issue a signed, content-bound trust certificate and verify it offline
cargo run -p veridex-cli -- keygen /tmp/issuer
cargo run -p veridex-cli -- certify /tmp/demo.mcap --key /tmp/issuer --out /tmp/demo.veridex.json
cargo run -p veridex-cli -- verify  /tmp/demo.mcap --certificate /tmp/demo.veridex.json --key /tmp/issuer.pub
```

`check` catches the headline `TEMPORAL.CLOCK_SKEW` (the camera and robot clocks drift 210 ms apart,
which also diverges their tails as `TEMPORAL.END_OFFSET`), reports the training risk and remedy, and
exits `20` (fail). The `late-start` variant instead trips `TEMPORAL.START_OFFSET` — a sensor that
came online late on the shared clock — and the `stuck` variant a frozen camera whose byte-identical
frames trip `STRUCTURAL.STUCK_STREAM`, a freeze the timestamp checks can't see. Exit codes: `0` pass · `10`
pass-with-warnings · `20` fail · `2` tool-error. For CI you can gate on severity (`--fail-on
warning`) or on the trust score directly (`--min-score 80` fails when the score is below 80). A score
gate is a claim about the whole dataset, so it is **refused outright** — loudly, with exit `2` —
over any run that cannot support that claim: `--metadata-only`, a `--sample-episodes` /
`--sample-fraction` run (the episodes it skipped are where the defect would be), or a run narrowed
by config (checks deselected, a severity overridden, or a tolerance *loosened*). The data score starts at
100 and only deducts, so anything that stops a check from measuring *raises* it — each of those is
otherwise one flag away from a green gate on bad data. A profile is not a narrowing and does not
block the gate — `--profile strict` measures at tighter thresholds across the temporal and
statistical families, and `--profile standard` names the defaults so a pipeline records which policy
it ran under. There is deliberately no `lenient`: a profile may only *tighten* a threshold, which measures the data harder than the catalog
asks, so `check --profile world-model-ready --min-score 80` is a valid CI gate. `check --profile
world-model-ready` also prints the per-criterion readiness verdict it judged against; `certify` is
what signs it.

Configuration comes in layers: built-in defaults, then a `veridex.toml`, then the `VERIDEX_*`
environment, then command-line flags — each overriding the last. Every config key has one
environment twin (`VERIDEX_MIN_SCORE`, `VERIDEX_CATEGORIES`, `VERIDEX_TOLERANCE_CLOCK_SKEW_MS`,
`VERIDEX_CONFIG`, `VERIDEX_PROFILE`, …; see [`docs/veridex.toml.example`](docs/veridex.toml.example)),
so a container or CI job can configure a run without writing a file. Values from the environment are
validated exactly as file values are: an out-of-range tolerance, an unknown category, or a
`VERIDEX_TOLERANCE_*` name matching no key is an error, never a setting that quietly does nothing.

`veridex check --print-config` prints the configuration a run would use — every setting's value and
**the layer that set it**: built-in default, `veridex.toml`, environment, policy profile, or flag,
with a note where one overrode another — a `clock_skew_ms` of 20 prints as coming from the profile,
which tightened it from the 50 the file asked for. It reads no dataset, and it validates the config exactly
as a run would, so it is also the cheapest way to check a `veridex.toml` before pointing it at data.
`--json` emits the same document as `veridex.config/1`.

Every report — terminal, JSON, and HTML — now leads with rollups: findings **by category**, the
**worst episodes**, and the **worst streams** (a camera that drifts in forty episodes is one entry,
not forty). `--json` carries the same summaries under `rollups`, so a CI job no longer has to
re-derive from the finding list what the human report was handed.

A regression gate (`veridex diff --fail-on-regression`) refuses a comparison that cannot be made
rather than reading it as an improvement: two reports about different datasets, covering different
amounts of one, one redacted and one not, or produced by **different Veridex versions** — the last
being the one to expect, since a release that adds a check puts findings under "introduced" on a
dataset that did not change. Each fails the gate by name, so the cause is stated rather than inferred
from a finding count.

`--redact` prepares a report to **leave the building**. The dataset identifier, stream and dimension
names, task and label text, and provenance values are replaced with stable placeholders (`stream#1`,
`text#2`),
consistent within one report and meaningless outside it, and the report says so — as a finding, so
the disclosure travels into JSON, SARIF and HTML too. Every measurement stays: a 210 ms drift, a 12σ
outlier, the score, the status, and the CDM content hash, which is what lets whoever holds the data
match the report to it. `certify` refuses it: a certificate attests a dataset by name and hash. So does `diff` — comparing a
redacted report with a plain one compares documents, not runs, and `--fail-on-regression` treats that
mismatch as a regression.

`watch` runs that same check on a **dataset that is still being recorded**. Each tick it fingerprints
the dataset's files (names, sizes, modification times — nothing is opened, and a symlink out of the
dataset is never followed), and re-validates only when something moved. The first pass prints the
full report; after that it prints just what changed — findings introduced, findings resolved, and how
the trust score moved — so a long recording stays readable. A half-written shard is an ordinary
moment in a recording, not a reason to quit: the read error is printed and the watch continues. Bound
it with `--iterations <n>` to make it a CI step (the exit code is the last completed validation's,
under the same `--fail-on` threshold as `check`), or use `--json` for one JSON document per line as
the recording proceeds. Like every other command, it only reads: nothing is written to the dataset.

Most of what provenance means is not in the file — no format records who operated the robot, which
calibration was in force, or what upstream a merge drew from — and Veridex will not infer any of it.
`veridex attest` lets the producer **sign for it**, bound to the dataset's content hash and signed
with their own key; `check --attestation` and `certify --attestation` apply what verifies, raising
provenance coverage and saying in the report that a signature — not the data — is why. Nothing
attested enters the CDM, so the content hash still describes the data and nothing else. See
[docs/trust-chain.md](docs/trust-chain.md).

`veridex label` renders a certificate as the form a person actually meets it in: a compact Markdown
**trust label** — grade, score, findings by family, provenance coverage, the bound hash, who issued
it — to paste into a dataset card or a PR. It renders only from a certificate that verifies, and a
label made without a trusted issuer key says so *in the label*, because that caveat has to survive
being pasted somewhere else.

Running it in CI: [docs/ci-recipes.md](docs/ci-recipes.md) has the GitHub Actions and GitLab
recipes, including uploading `--sarif` to the Security tab and gating on a *regression* rather than
on pre-existing findings.

Drop a [`veridex.toml`](docs/veridex.toml.example) in your repo (or pass `--config`) to select
categories, disable checks, override per-check severities, tune numeric tolerances (clock-skew,
rate, gap, jitter, start-offset, end-offset, episode-duration, saturation, outlier sigma, rig
sequence-drop, ego max speed), and set the failure
threshold — the effective config is recorded in every
verdict, and unknown keys, check ids, or invalid tolerances are rejected, not silently ignored.


## Going further

| If you want to | Read |
| --- | --- |
| See it read LeRobot, RLDS/TFDS, HDF5, Zarr, MCAP, rosbag2, ROS 1 rosbag, CAN+DBC, MF4 | [docs/formats.md](docs/formats.md) |
| Sign, verify, and share a verdict — including producer attestation | [docs/trust-chain.md](docs/trust-chain.md) |
| Check a dataset too large to read in full, and what that costs | [docs/partial-runs.md](docs/partial-runs.md) |
| Run it in CI (GitHub Actions, GitLab, SARIF upload, regression gating) | [docs/ci-recipes.md](docs/ci-recipes.md) |
| Know exactly what each check looks for | [docs/checks.md](docs/checks.md) |
| Judge a rig against a policy profile | [docs/profiles.md](docs/profiles.md) |
| Understand the 0–100 score | [docs/rubric-v1.md](docs/rubric-v1.md) |
| See how the thresholds are held in place (and where that reach ends) | [docs/mutation-sweep.md](docs/mutation-sweep.md) |
| Configure it | [docs/veridex.toml.example](docs/veridex.toml.example) |

## Python

The same core is available from Python (build it locally with maturin — see below; `veridex-data`
is not yet published to PyPI), with
verdicts identical to the CLI:

```python
import veridex, json
report = json.loads(veridex.check("my-dataset.mcap"))
print(report["trust_score"]["grade"], report["verdict"]["status"])

# the same sampling the CLI offers; the report carries coverage: {"kind": "sample", ...}
sampled = json.loads(veridex.check("my-dataset/", sample_fraction=0.1, sample_seed=7))
print(sampled["verdict"]["coverage"])

# and the same manifest-only check; coverage: {"kind": "metadata_only", ...}
manifest = json.loads(veridex.check("my-dataset/", metadata_only=True))
print(manifest["verdict"]["coverage"])
```

Python mirrors the CLI's *operations* — `check`, `certify`, `verify`, `provenance`, `inspect`, `diff`,
`effective_config`, `label`, `attest`, `supersedes`, `overlap`, `audit`, `explain`,
`emit_cdm` / `check_cdm`, and `registry_publish` / `registry_lookup` / `registry_revoke` /
`registry_badge`. A test reads the CLI's own command table and the binding list and fails if a
command has no counterpart, so that claim cannot quietly stop being true.
`watch` is not among them by design: it is a loop around `check`, not an operation, and a Python
caller already owns their own loop.

**Your own checks, in Python.** A lab's house rule does not need a Rust crate: a
[check-pack](docs/checks.md#check-packs) can be written here, and runs beside the built-in catalog
under the same accountability a Rust pack has.

```python
pack = veridex.CheckPack("mylab", "1.0.0")          # api_version defaults to veridex.PLUGIN_API_VERSION
pack.add_check(
    id="mylab/gripper-recorded",                     # every id sits under the pack's name
    title="The gripper stream is present",
    category="structural",
    severity="error",
    codes=["MYLAB.NO_GRIPPER"],                      # a finding code it does not declare is an error
    run=lambda cdm: [] if "gripper" in cdm else [
        {"code": "MYLAB.NO_GRIPPER", "message": "no gripper stream in this recording"}
    ],
)
report = json.loads(veridex.check_with_packs("my-dataset/", [pack]))
print(report["verdict"]["packs"])                    # [{'name': 'mylab', 'version': '1.0.0'}]
catalog = json.loads(veridex.catalog_with_packs([pack]))  # the catalog that run executes, before it runs
cert = veridex.certify("my-dataset/", secret_key_hex, packs=[pack])  # its certificate names the pack
```

The callable is handed the CDM as a JSON string and returns findings. A pack is *added* to the
catalog, never substituted for it; the verdict records each pack's name and version, and that record
is inside the result content hash, so a run under a larger catalog is a different result and says so
rather than looking like a disagreement about the data. A check that raises, returns something else,
or emits a code it did not declare is recorded as **errored** — the run continues and the verdict
says that check failed to run, which is the one thing a plugin surface must never turn into "found
nothing". Two packs under one name are refused with a `ValueError` naming it, whether or not their
ids collide. `veridex.PLUGIN_API_VERSION` is the contract a pack declares; an incompatible major is
refused rather than partially loaded.

Build the extension locally with [maturin](https://github.com/PyO3/maturin):
`maturin develop -m crates/veridex-py/Cargo.toml`.

## Releasing

`veridex-core` and `veridex-cli` publish to crates.io and `veridex-data` to PyPI, in that order —
each depends on the one before it. The checklist, the ordering constraint, and what the published
crate excludes are in [docs/releasing.md](docs/releasing.md). Nothing has shipped yet; v0.1.0 is the
first.

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md) covers the parts of this codebase you cannot infer from reading
it: what the tests enforce, and where a change has to reach that the compiler will not point at —
adding a check, adding a configurable threshold, adding a field to the CDM.

## Build & test

```sh
cargo build            # build the workspace
cargo test             # unit + property + integration tests
cargo clippy --all-targets
```

## Status

**Early implementation, runs end-to-end.** Against a full [OpenSpec](openspec/) design, this is what
is in and tested. All **84** requirements across the twelve capability specs are built, and that is
checked rather than claimed: [docs/spec-coverage.md](docs/spec-coverage.md) maps every requirement to
the code that implements it and a test that fails if it stops working, and three guards in
`tests/spec_coverage.rs` hold the map complete (a requirement with no row fails the build), current
(a row naming a requirement no spec declares fails too) and honest (every path and test name must
exist). One half-requirement is recorded as a decision beside it in the spec: deciding whether a
*face* is in frame would mean decoding pixels, which this tool's design refuses, so the privacy
requirement is built for the data Veridex does read — recorded personal data and imagery carried
without a record of consent — and the pixel question is kept as a stated limit. The `registry` spec
is built as a **static** registry, a directory any host can serve; the hosted service around it
stays roadmap, and its spec says so.

| Piece | What is in |
|---|---|
| **Canonical Dataset Model** | One neutral shape for every format, with deterministic content hashing |
| **Validation engine + check catalog** | Structural, temporal, statistical, semantic, **video**, provenance and **autonomy** families — including the headline `TEMPORAL.CLOCK_SKEW`, cross-episode dtype/shape consistency, the teleoperation session that dropped so the robot never moved, and — for the formats that index frames by step rather than by time — whether an episode's arrays even agree on its length. Every check and finding: [docs/checks.md](docs/checks.md) |
| **Sensor-rig checks** | Sixteen checks over an autonomy rig, all cataloged in [docs/checks.md](docs/checks.md#autonomy--is-the-sensor-rig-internally-consistent) — this row is a summary, not the list. **Time:** rig-wide sync (`AUTONOMY.RIG_SYNC`) and per-sensor message loss — counted from the publisher's own per-message numbering where a source carries one, and estimated from the sensor's cadence where it does not. **Space:** the LiDAR-camera miscalibration a well-formed transform tree hides — a sensor whose own frame is absent from the tree or has no chain to the camera, an ego trajectory recorded for a body frame the tree never names, a tree that is *connected and still not a tree* because some frame has two parents at once, and — on a multi-camera rig — cameras sitting in two disconnected parts of that tree, where every sensor reaches the camera in its own part and nothing can be projected into the other. **Calibration that is present and cannot be used** is an error rather than a pass: the all-zero `CameraInfo` an uncalibrated driver publishes, a rotation quaternion that is not a unit quaternion (so it composes a scale into every placement), a principal point outside the image the calibration itself declares, distortion coefficients that do not fit their declared model. **Data:** a satellite fix outside the possible range or never acquired, a receiver that reported no fix for most of a drive — its own `STATUS_NO_FIX` is the only record of the outage, because those messages still arrive on time and carry no position, so the stream keeps the frame count, cadence and span of a healthy one — a receiver and an ego odometry that disagree about how far the vehicle moved, compared from per-window distances so no position ever reaches a report, and an IMU and an ego odometry that disagree about how far it turned — and a LiDAR whose driver lost its sensor and published well-formed empty point clouds at the right rate, which every other family passes on. A cloud's **record layout** is graded beside its contents, because a `PointCloud2` is a flat byte blob plus a declared record and that record is the only thing that says where in a point a coordinate sits: a sweep full of points whose fields are named `X`, `Y`, `Z` rather than `x`, `y`, `z`, one carrying no coordinate fields at all, one declaring a datatype no consumer can size, and one naming a field twice so two tools read different columns of it, each pass every other check in the catalog — and the same fault on the modality a policy is usually trained on: a camera publishing zero-sized frames, or one that changed resolution part-way through the recording, which shifts the training distribution without failing anything. **Bodies that did not survive the recording:** each of these decoders is strict on purpose — it reads a value only once the message's own invariants prove it is the message it claims to be — and the bodies that fail leave behind a frame with a timestamp, a schema and a frame, so a stream whose bodies were four fifths cut short by the recording is summarized from the fifth that survived and graded on it. **What the rig said about itself:** a ROS driver publishes its own state and the aggregator beside it republishes the rig's, so a recording made while a sensor was failing usually carries the driver's own `ERROR` on a topic beside the data — the component kept publishing, so every other check passes on frames its own driver had given up on, and until now nothing read the one place that said so. A CAN bus carried as a ROS topic is graded the same way: the controller's own error frames, published on the topic beside the traffic, are the bus saying it was failing. A battery's `BatteryState` is read the same way: its own `power_supply_health` verdict is graded, and its readings are measured. **Two clocks, not one:** a bag times a message by when the recorder received it, while the sensor states when it *sampled* in the message's own header — so a sensor that never stamped its data, one whose clock steps backwards, or one that never disciplined to the recorder's clock leaves every sync result measuring the recording host rather than the rig. **And what a sensor said about its own byte order:** an `Image` and a `PointCloud2` each declare `is_bigendian`, the one field that says how the bulk blob must be read — and almost nothing reads it, so a big-endian payload decoded in the host's order yields byte-swapped values while the schema, the dimensions, the frame count and the cadence are those of a little-endian recording of the same scene. Each of these is judged only where the source states enough to judge it, and says so where it does not |
| **Video/media checks** | Read an `.mp4` or `.mkv`/`.webm` container's headers — never a pixel — and catch the missing, unparseable, desynced, or re-encoded video behind a camera stream. Also the one video fault an average cannot express: a camera that **stalled mid-recording**. Frames per second is frames over elapsed time, so a camera that froze for half a second in a twenty-second clip holds exactly as many frames as the episode has rows and still divides out to within two percent of its declared rate. `VIDEO.FRAME_GAP` reads the longest interval the container's own per-frame timing recorded — an MP4's `stts`, a Matroska's block timestamps — because a loader pairs frame *i* with row *i* by index and not by time, so the frames the camera never delivered are closed up rather than skipped and every pair after the gap is off |
| **Trust score** | The v1 rubric, the `standard` / `strict` threshold profiles, and the `world-model-ready` readiness profile |
| **Reporting** | Terminal, JSON, SARIF 2.1.0 and self-contained HTML, each with rollups by category, episode and stream, and each shareable through `--redact` |
| **Adapters** | LeRobot v2.0/2.1/3.0, RLDS/TFDS, HDF5, Zarr, MCAP, ROS 2 rosbag2, ROS 1 rosbag, CAN+DBC (candump, Vector BLF and PCAN-Trace; classic and FD), ASAM MDF/MF4, KITTI raw (a **directory per sensor** — the layout the KITTI dev kit publishes and the shape a great many hand-rolled autonomy rigs copied from it, with the per-sensor `timestamps.txt` as the manifest, the point count read from each sweep's own length, a transform tree built from the calibration text files beside the drive, and the OXTS row read as all three records it holds: the position, the pose and the IMU, which is what makes a drive a rig episode the calibration rules actually run on) — with a passing cross-format neutrality gate (the same logical dataset yields equivalent CDMs as LeRobot v3 and as MCAP, and as rosbag2 and as MCAP) |
| **Provenance** | Per-format extraction into the six scored elements — see [what each format can supply](docs/checks.md#what-each-format-can-supply) — with one curated key table shared by every source that carries free-form metadata, so `sensor` means the same thing in an MCAP record, a rosbag2 `custom_data` entry, an HDF5 attribute, a Zarr `.zattrs` and an MF4 header comment's `<common_properties>` — the place CANape, INCA and the fleet loggers write what a run was, and the reason an MF4 reads 4/6 rather than 1/6. Read **per episode** where a source records it that way: an HDF5 or Zarr collection pooled from several sessions states its license, operator and lineage per episode group, so a merged file is reported as the several sources it is rather than as one. The recorded license is **read**, not merely counted: `provenance.license-compatibility` says what an SPDX identifier or a Hub card's slug permits a derived dataset to do — non-commercial, no-derivatives, share-alike — and refuses a pool whose sources' terms cannot all be satisfied at once, because training data is a derived work of every source in it. Informational by design (a license is a fact about the data, not a defect in it), and never legal advice. Plus scenario-dimension coverage and scenario/map/sim reference extraction (OpenSCENARIO / OpenDRIVE / OSI / simulator, version read from the referenced sidecar's own ASAM header), emitted as Croissant + W3C PROV |
| **Certificates** | Ed25519 signing with offline verification (tamper and transplant rejection), **supersession** — `veridex supersedes` relates two certificates for one dataset from the keys that signed them, the bytes each is bound to and when each was issued, so a team holding two valid documents can tell which describes the dataset now, and a release gate can ask in one command. A supersession is never a revocation: the superseded certificate stays true about the bytes it was issued over, and keeps verifying — and **producer attestation** — provenance a producer signs for, bound to the dataset's content hash and disclosed by the key that signed it. Findings are named **by code**, not only by family, because a family count cannot tell a check that measured nothing from one that measured something wrong; the trust label carries the same in a `Could not measure` row |
| **CLI** | `check`, `inspect`, `checks`, `certify`, `verify`, `supersedes`, `overlap`, `provenance`, `keygen`, `diff`, `watch`, `label`, `attest`, plus `check --print-config` and `check --redact`. `veridex <command> --help` shows just that command's options and its real argument shape, derived from the same table the parser enforces — see the [Quickstart](#quickstart) |
| **Python bindings** | `import veridex`, exposing `check`/`check_sarif`/`check_html`/`inspect`/`content_hash`/`catalog`/`provenance`/`diff`/`keygen`/`certify`/`verify`/`effective_config`/`label`/`attest`/`version` over the same core pipeline, with a CLI⇄Python parity test run in CI |
| **Check-packs** | A third party can register a named, versioned set of its own checks (`EngineBuilder::register_pack`) — a fleet's cadence rule, a site's frame budget — and **the verdict accounts for it**. Its checks are addressed under its own name (`mylab/house-rule`), the report and the JSON state which packs ran at what version, that record is part of the result content hash, and a certificate issued from such a run names them, because an offline reader cannot re-run Veridex to discover that "pass" was a pass under a catalog somebody extended. A run that loads no pack is unchanged in every respect, down to the result hash |
| **Pooling** | `veridex overlap a/ b/ c/` answers the one question checking a dataset cannot: which episodes two of them both contain. Every check looks inside one dataset, so a recording exported twice arrives through two sources with both reports clean and the pooled corpus smaller than its episode count says. Two answers, because one is stronger than the other: an **exact** group (byte-for-byte the same recording, from the content signature the duplicate check already uses) and a **re-export** (the same recording with its statistics recomputed or its video re-encoded, found as the share of an episode's frames two of them hold in common, at the same threshold the within-dataset near-duplicate check uses). The episodes nobody can fingerprint are excluded and counted rather than matched, a fingerprint more than one of its own episodes holds is not evidence, and either kind of sharing exits 20 — see [docs/pooling.md](docs/pooling.md) |
| **Bounded runs** | `--deadline <secs>` bounds a run in wall-clock time, the read included — where nearly all of the time goes. A read that stops is refused rather than reported (the episodes it never reached are not a sample, they are wherever it stopped); a run stopped during the checks keeps what it found and marks itself three ways: a `COVERAGE.CANCELLED` **warning** so it can never present as a clean pass, a `cancelled` block in the JSON, and a refusal from `certify` — and it hashes differently from the complete run. `--progress` reports each check on stderr, so a piped `--json` run can still be watched |
| **Checking again without reading again** | `check --emit-cdm <file>` saves the Canonical Dataset Model a read built; `check --cdm <file>` validates it. For the hash the model names the verdict is **identical** to a full read's — the model is the whole of what a read computes — plus one informational finding saying the dataset was not opened. Re-running the catalog after an upgrade or a moved threshold is then free on a corpus that costs hours to read. A cache from another CDM encoding is refused, a cache that no longer hashes to the hash it states does not load, and `certify` takes none: a certificate is a claim about a dataset, and the issuer should have read it at least once |
| **Issuance log** | `certify --audit-log <file>` and `verify --audit-log <file>` append to a hash-chained, append-only record: what happened, to which dataset and content hash, with which key, and the outcome as it was reported — a verification that *failed* included, because how often a certificate failed to check out is the question an auditor is asking. Every entry names the hash of the one before it, and an issuance is signed by the same key that signed the certificate, so rewriting a past entry into a consistent history needs the secret key. `veridex audit <file>` walks the chain: **0** intact, **20** broken or not the head you pinned (`--expect-head`), **2** not a log at all. `--certificate <c.json>` asks the question a consumer holding a certificate has instead — does the issuer's own record name **this document**? — matched by digest, so "not this document, but entries for the same dataset" is reported as its own answer rather than as a match. What it cannot prove, printed every time rather than left to be assumed: entries dropped from the *end* are undetectable from inside the file, which is what pinning or publishing the head is for — see [docs/trust-chain.md](docs/trust-chain.md#the-issuance-log) |
| **Registry** | `veridex registry publish|lookup|revoke|badge --registry <dir>` — a **static** registry, which is a directory: `index.json` plus one record per dataset content hash, publishable by copying it to any static host. It answers the question offline verification cannot: has anyone certified *these bytes*, and is that certificate still the issuer's current word? A record carries the signed certificate verbatim, publication verifies it first with the same function `verify` calls, revocation records the issuer's withdrawal beside a certificate that still verifies, and publishing a newer certificate for one dataset supersedes the older record rather than overwriting it. `lookup` exits 0 current · 20 superseded or revoked · 2 nothing published. Nothing in `check`, `certify` or `verify` reads a registry, which a test asserts — see [docs/trust-chain.md](docs/trust-chain.md#publishing-certificates-where-anyone-can-look-them-up) |
| **Partial runs** | `--sample-episodes` / `--sample-fraction`, resolved before any data is read, and `--metadata-only`, which checks what a dataset says about itself without opening a data file. Both are reported as partial coverage everywhere they could be mistaken for a full check, with the frame-dependent checks abstaining rather than misfiring |

Two things the adapters do that are easy to miss, because both are about what a run did *not* read.
**rosbag2 reads both storage plugins** — the `sqlite3` one, plain or zstd-compressed, through
Veridex's own bounds-checked SQLite reader, and the `mcap` one `ros2 bag record` writes by default
from Jazzy on — so which plugin a team picked does not change the verdict. And **data a run did not
read is disclosed rather than passed over**: a rosbag2 recording short of its own `metadata.yaml`
message total or carrying a message on an undeclared topic, an MCAP short of the total in the summary
section it writes about itself, an HDF5 file's `/mask` split group or anything else holding rows
beside the episodes, CAN traffic on an id the `.dbc` never defines. Each raises a warning in the
verdict, because a clean result over the part that was read is not a clean result over the dataset.

Nine formats support `--metadata-only`, each reading the thing that describes the dataset without
being it:
LeRobot's `meta/`, a rosbag2's `metadata.yaml`, a TFDS export's `dataset_info.json` +
`features.json`, a Zarr store's `.zarray`/`.zattrs` and episode boundaries, the summary section an
MCAP writes at the end of itself, an HDF5 file's group tree and array headers, an MF4's block header
tree — which names every channel and its raster without opening or decompressing a data block — and
a **ROS 1 rosbag**'s index section, the connection list and per-chunk message counts a finished
`rosbag record` writes at the end and its header points at, and a **KITTI raw** drive's per-sensor
`timestamps.txt`, which states the sensor inventory and the sample count each manifest declares. One test
holds them to the invariant the mode rests on: the same episodes, streams, datatypes and shapes a
full read finds, minus the frames. CAN+DBC is a stream of frames with nothing in front of it, and is
refused by name.

The same check runs against the **Hugging Face Hub** without downloading anything
(`veridex check hf://org/name --metadata-only`, LeRobot or RLDS/TFDS, with a TFDS version directory
named in the reference). It fetches only the manifest, over HTTPS to the Hub's own hosts, with no
credentials sent and a fixed file list a server cannot enlarge, and it records the **commit** the
Hub served — so the run names particular bytes rather than a branch that moves, is re-runnable by
pinning that commit, and is refused outright if the repository moves part-way through the read. A
remote source without `--metadata-only` is refused by name: Veridex validates, it does not
download.

What Veridex does **not** tell you, stated plainly because silence would read as a pass: it never
decodes a pixel or a point, so it says nothing about the *content* of your imagery — no face
detection in the pictures, and no *perceptual* duplicate detection. (It does read the dataset's own
text: `provenance.personal-data` flags a recorded email address, telephone number or recorder home
path, and reports camera streams carried with no record of consent or redaction. That is the half of
the privacy question answerable without interpreting pixels, and it is where most accidentally
published personal data sits.) It does catch exact duplicate episodes and
**partial** copies (`STRUCTURAL.NEAR_DUPLICATE_EPISODE` — a re-upload with its tail trimmed, an
episode contained in a longer one), because those share frames byte-for-byte; a re-encoded or
noise-perturbed copy shares no bytes and is out of reach without decoding. Where a stream carries no
frame fingerprint at all — a LeRobot video feature, whose pixels live in `.mp4` files outside the
Parquet — that stream is left out of the comparison and **named in the finding**, rather than
excluding the whole episode: requiring every stream to be hashed meant one video feature disabled
exact duplicate detection across an entire corpus, which is the ordinary shape of a real one. Every limit, and every
check's own abstention rules, are recorded in [docs/checks.md](docs/checks.md).

And where a check *could not run at all*, the report says so rather than staying quiet. A source that
records no wall clock, one whose values Veridex never interprets, one whose frames carry no content
fingerprint, one whose video is not laid out per episode, one whose video states no per-frame timing
this reader can follow, one that offers no two streams on a shared
clock for the alignment checks to compare, one whose LiDAR carries no per-message point count, one
whose satellite receiver was never decoded, one with no transform tree to resolve a sensor through,
and one that holds **too few episodes** for the seven checks that answer by comparing episodes
against each other — which is every MCAP file and every bare rosbag2 recording, since those are one
episode by construction — each produces an informational finding naming what had nothing to measure.
Twenty-three checks in the catalog raise one; each declares which of its codes mean *"I could not measure"*
rather than *"I measured this and it is wrong"*, `veridex checks` marks them, and the full set is in
[docs/checks.md](docs/checks.md).

Those findings travel into the JSON, the SARIF and the HTML — and into the **certificate**, which
names its findings *by code* for exactly this reason: a family count cannot tell an abstention from a
fault. The trust label carries them in a `Could not measure` row, because a grade earned over checks
that could not measure is a different grade and a reader of a dataset card cannot re-run Veridex to
find out. The alternative is what this
tool exists to prevent: a recording whose actuator is pinned at its rail scoring `data 100` with no
statistical findings, over a certificate listing all five statistical checks as run with nothing
skipped. (That example was a CAN log, and neither a CAN log nor an MF4
measurement abstains any more — a DBC decodes each frame into named signal values, an MF4 applies its
conversion to each sample, and Veridex measures both. Nor does a robot arm or an IMU recorded to an
MCAP or to a bag of either ROS generation: a `sensor_msgs/msg/JointState`, a `sensor_msgs/msg/Imu`, the
`geometry_msgs/msg/Twist` a mobile base is driven by, the `Wrench` its gripper feels, and the
one-scalar readings beside them (`Temperature`, `Range`, …), and the bare `std_msgs` floats and float
arrays vehicle telemetry is published as (a speed, a steering angle, a `[speed, steering]` drive
command) carry nothing but their measurements, so those are read and summarized per dimension. The abstention remains for every
other container payload — the imagery, the point clouds — which Veridex fingerprints without
interpreting.)

Start with [openspec/project.md](openspec/project.md) for the design, or track progress in
[openspec/changes/bootstrap-veridex-mvp/tasks.md](openspec/changes/bootstrap-veridex-mvp/tasks.md).

## Relationship to Invariant

Veridex is a separate product from [Invariant](https://github.com/clay-good/invariant), a runtime
command-validation firewall — different lifecycle stage (training-time vs. runtime), different
users. Veridex follows Invariant's signed-verdict pattern rather than reinventing one, but keeps its
own signing module and does not share a crate: a Veridex certificate is a detached **Ed25519**
signature over domain-separated JSON, deliberately not a COSE or JWS envelope. The decision, and the
one limitation it carries, are recorded as design
[D6a](openspec/changes/bootstrap-veridex-mvp/design.md).

## License

MIT — see [LICENSE](LICENSE).
