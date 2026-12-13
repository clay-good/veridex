//! The `veridex` CLI.
//!
//! All commands are wired end-to-end over `veridex-core`: `check` / `inspect` ingest and validate,
//! `certify` / `verify` / `keygen` handle signed certificates, `provenance` emits Croissant / PROV,
//! `diff` compares two reports, and `watch` re-runs the check as a dataset is recorded. `check`,
//! `certify` and `watch` share the exact `run_check` pipeline the Python bindings use, so their
//! output is identical.
//!
//! Exit codes (documented, CI-friendly):
//! - `0`  pass
//! - `10` pass with warnings
//! - `20` fail (one or more errors)
//! - `2`  tool error (bad usage, unsupported/ambiguous format, ingest failure)

use std::path::PathBuf;
use std::process::ExitCode;

use veridex_core::adapter::{IngestOptions, Sample, Source};
use veridex_core::certificate::{
    sign, verify, Certificate, Issuance, ProvenanceCoverage, ReadinessReport, SignedCertificate,
    SigningKeypair,
};
use veridex_core::engine::Status;

const EXIT_PASS: u8 = 0;
const EXIT_WARN: u8 = 10;
const EXIT_FAIL: u8 = 20;
const EXIT_TOOL_ERROR: u8 = 2;

const COMMANDS: &[(&str, &str)] = &[
    (
        "check",
        "validate a dataset and report findings (--max-frames <n> / --max-decompression-ratio <n> / --max-source-bytes <n> raise the ingest ceilings; --sample-episodes / --sample-fraction check a subset; --deadline <secs> bounds the run in time and --progress reports each check; --print-config prints the effective config instead)",
    ),
    (
        "certify",
        "issue a signed trust certificate (--key <secret>; --profile standard|strict|world-model-ready)",
    ),
    (
        "verify",
        "verify a certificate offline (--certificate <c.json> --key <pub>; --json for machine output)",
    ),
    ("keygen", "generate an Ed25519 issuer keypair"),
    (
        "diff",
        "compare two check reports (--json for machine output)",
    ),
    (
        "overlap",
        "find episodes two or more datasets both contain, before pooling them (--json; reads frames, so no --metadata-only and no sampling)",
    ),
    (
        "provenance",
        "emit extracted provenance (--emit croissant|prov)",
    ),
    (
        "inspect",
        "summarize the Canonical Dataset Model of a dataset",
    ),
    (
        "watch",
        "re-validate a dataset as it is recorded (--interval <secs>, --iterations <n>)",
    ),
    (
        "attest",
        "sign provenance you can vouch for, bound to this dataset (--key <secret> --set key=value)",
    ),
    (
        "label",
        "render a certificate as a Markdown trust label for a dataset card (--certificate <c.json>)",
    ),
    (
        "supersedes",
        "relate two certificates for one dataset: does the later one supersede the earlier (--key <pub>; --json)",
    ),
    (
        "audit",
        "walk an append-only issuance log and say whether its chain is intact (--expect-head <hash>; --certificate <c.json> asks whether that document is recorded; --json)",
    ),
    ("checks", "list the built-in check catalog"),
    (
        "explain",
        "say what one finding code or check id is: the check behind it, whether it is a measurement or an abstention, and where its full entry lives (--json)",
    ),
    (
        "registry",
        "publish, look up, revoke or badge a certificate in a static registry directory (publish|lookup|revoke|badge --registry <dir>; --json)",
    ),
];

/// Parsed command line for the data-consuming commands.
#[derive(Clone)]
struct Args {
    path: Option<String>,
    format: Option<String>,
    json: bool,
    key: Option<String>,
    certificate: Option<String>,
    out: Option<String>,
    timestamp: Option<String>,
    emit: Option<String>,
    fail_on: Option<String>,
    min_score: Option<String>,
    sarif: bool,
    html: bool,
    config: Option<String>,
    force: bool,
    allow_any_issuer: bool,
    /// `--emit-cdm <file>`: save the Canonical Dataset Model this run built.
    emit_cdm: Option<String>,
    /// `--cdm <file>`: validate a saved Canonical Dataset Model instead of reading a dataset.
    cdm: Option<String>,
    /// `--deadline <secs>`: the wall-clock budget for the whole run, ingest included.
    deadline: Option<String>,
    /// `--progress`: report each check as it finishes, on stderr.
    progress: bool,
    max_frames: Option<String>,
    max_decompression_ratio: Option<String>,
    max_source_bytes: Option<String>,
    sample_episodes: Option<String>,
    sample_fraction: Option<String>,
    sample_seed: Option<String>,
    metadata_only: bool,
    profile: Option<String>,
    fail_on_regression: bool,
    interval: Option<String>,
    iterations: Option<String>,
    print_config: bool,
    redact: bool,
    full: bool,
    attestation: Option<String>,
    /// Repeatable `--set key=value` pairs for `attest`, in the order given.
    set: Vec<String>,
    /// `--audit-log <file>`: the append-only issuance log to extend (`certify`, `verify`).
    audit_log: Option<String>,
    /// `--expect-head <hash>`: the chain head `audit` must find, so a log shortened from the end is
    /// caught by the one value the log's holder cannot forge.
    expect_head: Option<String>,
    /// `--registry <dir>`: the static registry directory to publish into or look up in.
    registry: Option<String>,
    /// `--reason <text>`: why a certificate is being revoked, as the issuer words it.
    reason: Option<String>,
    /// Every positional argument, in order. `path` is the first; `diff` takes two.
    positionals: Vec<String>,
}

impl Args {
    /// Whether any sampling flag was given. `certify` refuses these with its own explanation.
    fn any_sampling_flag(&self) -> bool {
        self.sample_episodes.is_some()
            || self.sample_fraction.is_some()
            || self.sample_seed.is_some()
    }

    /// Every flag the parser knows, paired with whether this invocation gave it.
    ///
    /// The single source of truth for [`reject_flags_except`]. Adding a flag to the parser without
    /// adding it here means it is never checked, so the two lists are kept adjacent, and a test
    /// asserts this covers the parser's whole flag set.
    fn given_flags(&self) -> [(&'static str, bool); 38] {
        [
            ("--json", self.json),
            ("--sarif", self.sarif),
            ("--html", self.html),
            ("--force", self.force),
            ("--allow-any-issuer", self.allow_any_issuer),
            ("--fail-on-regression", self.fail_on_regression),
            ("--config", self.config.is_some()),
            ("--format", self.format.is_some()),
            ("--key", self.key.is_some()),
            ("--certificate", self.certificate.is_some()),
            ("--out", self.out.is_some()),
            ("--timestamp", self.timestamp.is_some()),
            ("--emit", self.emit.is_some()),
            ("--fail-on", self.fail_on.is_some()),
            ("--min-score", self.min_score.is_some()),
            ("--profile", self.profile.is_some()),
            ("--emit-cdm", self.emit_cdm.is_some()),
            ("--cdm", self.cdm.is_some()),
            ("--deadline", self.deadline.is_some()),
            ("--progress", self.progress),
            ("--max-frames", self.max_frames.is_some()),
            (
                "--max-decompression-ratio",
                self.max_decompression_ratio.is_some(),
            ),
            ("--max-source-bytes", self.max_source_bytes.is_some()),
            ("--sample-episodes", self.sample_episodes.is_some()),
            ("--sample-fraction", self.sample_fraction.is_some()),
            ("--sample-seed", self.sample_seed.is_some()),
            ("--metadata-only", self.metadata_only),
            ("--interval", self.interval.is_some()),
            ("--iterations", self.iterations.is_some()),
            ("--print-config", self.print_config),
            ("--redact", self.redact),
            ("--full", self.full),
            ("--attestation", self.attestation.is_some()),
            ("--set", !self.set.is_empty()),
            ("--audit-log", self.audit_log.is_some()),
            ("--expect-head", self.expect_head.is_some()),
            ("--registry", self.registry.is_some()),
            ("--reason", self.reason.is_some()),
        ]
    }
}

/// The flags every command that ingests a dataset honors, on top of its own.
const INGEST_FLAGS: &[&str] = &[
    "--format",
    "--max-frames",
    "--max-decompression-ratio",
    "--max-source-bytes",
];

/// The sampling flags, honored only where a partial verdict is meaningful (`check`, `inspect`).
const SAMPLING_FLAGS: &[&str] = &["--sample-episodes", "--sample-fraction", "--sample-seed"];

/// The flags that bound a run in *time* rather than in data, honored wherever a long run happens
/// (`check`, `watch`). `--deadline` stops the run and marks the result incomplete; `--progress`
/// reports each check as it finishes. Both are the front end's: this binary reads the clock and
/// writes to stderr, and the core is handed closures.
const RUN_CONTROL_FLAGS: &[&str] = &["--deadline", "--progress"];

/// The flags that save and re-use the Canonical Dataset Model a run built, so the catalog can be
/// re-run over a dataset without reading it again — nearly all of a run's cost is the read. Honored
/// by `check` alone: `certify` deliberately does not take `--cdm`, because a certificate is a claim
/// about a dataset and the issuer should have read it at least once.
const CDM_CACHE_FLAGS: &[&str] = &["--emit-cdm", "--cdm"];

/// The metadata-only flag, honored alongside sampling wherever a partial verdict is meaningful
/// (`check`, `inspect`). Separate from [`SAMPLING_FLAGS`] because it is a different kind of partial:
/// every episode, none of the data — rather than some episodes, all of their data.
const METADATA_ONLY_FLAG: &[&str] = &["--metadata-only"];

/// Every command's supported flags, and the argument shape its usage line shows.
///
/// One table, read by two things that must never disagree: `reject_flags_except`, which refuses a
/// flag a command does not honor, and `print_command_help`, which lists what it does. They used to
/// be a per-call-site array and a hand-written prose suffix respectively, so the help could claim a
/// flag the parser rejected and nothing would catch it.
const COMMAND_FLAGS: &[(&str, &[&[&str]], &str)] = &[
    (
        "check",
        &[
            &[
                "--json",
                "--sarif",
                "--html",
                "--config",
                "--fail-on",
                "--min-score",
                "--profile",
                "--print-config",
                "--redact",
                "--full",
                "--out",
                "--attestation",
            ],
            INGEST_FLAGS,
            SAMPLING_FLAGS,
            METADATA_ONLY_FLAG,
            RUN_CONTROL_FLAGS,
            CDM_CACHE_FLAGS,
        ],
        "<dataset>",
    ),
    (
        "inspect",
        &[
            &["--json"],
            INGEST_FLAGS,
            SAMPLING_FLAGS,
            METADATA_ONLY_FLAG,
        ],
        "<dataset>",
    ),
    (
        "certify",
        &[
            &[
                "--key",
                "--out",
                "--timestamp",
                "--profile",
                "--config",
                "--attestation",
                "--audit-log",
            ],
            INGEST_FLAGS,
        ],
        "--key <secret> <dataset>",
    ),
    (
        "verify",
        &[
            &[
                "--json",
                "--certificate",
                "--key",
                "--allow-any-issuer",
                "--audit-log",
                "--timestamp",
            ],
            INGEST_FLAGS,
        ],
        "--certificate <cert.json> --key <public> [<dataset>]",
    ),
    (
        "label",
        &[&["--certificate", "--key", "--allow-any-issuer", "--out"]],
        "--certificate <cert.json> --key <public>",
    ),
    (
        "supersedes",
        &[&["--json", "--key", "--allow-any-issuer"]],
        "<earlier.json> <later.json> --key <public>",
    ),
    (
        "overlap",
        &[&["--json", "--format"], INGEST_FLAGS],
        "<dataset-a> <dataset-b> [<dataset-c> …]",
    ),
    (
        "attest",
        &[&["--key", "--set", "--out", "--timestamp"], INGEST_FLAGS],
        "--key <secret> --set <key>=<value> <dataset>",
    ),
    ("keygen", &[&["--force"]], "<output-path>"),
    (
        "provenance",
        &[&["--emit", "--out", "--attestation"], INGEST_FLAGS],
        "<dataset>",
    ),
    (
        "watch",
        &[
            &[
                "--json",
                "--config",
                "--fail-on",
                "--interval",
                "--iterations",
                "--full",
            ],
            INGEST_FLAGS,
        ],
        "<dataset>",
    ),
    (
        "diff",
        &[&["--json", "--fail-on-regression"]],
        "<report-a.json> <report-b.json>",
    ),
    (
        "audit",
        &[&["--json", "--expect-head", "--certificate"]],
        "<audit-log.jsonl>",
    ),
    ("checks", &[&["--json"]], ""),
    ("explain", &[&["--json"]], "<CODE|check-id>"),
    (
        "registry",
        &[&[
            "--json",
            "--registry",
            "--certificate",
            "--reason",
            "--out",
            "--timestamp",
        ]],
        "publish|lookup|revoke|badge --registry <dir> …",
    ),
];

/// The flag groups `command` honors, or nothing for a name that is not a command.
fn supported_flags(command: &str) -> &'static [&'static [&'static str]] {
    COMMAND_FLAGS
        .iter()
        .find(|(name, _, _)| *name == command)
        .map(|(_, groups, _)| *groups)
        .unwrap_or(&[])
}

/// The argument shape `command`'s usage line shows.
fn usage_args(command: &str) -> &'static str {
    COMMAND_FLAGS
        .iter()
        .find(|(name, _, _)| *name == command)
        .map(|(_, _, args)| *args)
        .unwrap_or("<dataset>")
}

/// Parse the shared flag set. Rejects unknown `--`-flags and value-flags whose value is missing or
/// looks like another flag, so a typo can never silently disable a gate (e.g. `--min-scor 90` would
/// otherwise drop the score threshold) nor swallow the next flag as a value (`--key --format`).
fn parse_args(rest: &[String]) -> Result<Args, String> {
    let mut format = None;
    let mut json = false;
    let mut key = None;
    let mut certificate = None;
    let mut out = None;
    let mut timestamp = None;
    let mut audit_log = None;
    let mut expect_head = None;
    let mut registry = None;
    let mut reason = None;
    let mut emit = None;
    let mut fail_on = None;
    let mut min_score = None;
    let mut sarif = false;
    let mut html = false;
    let mut config = None;
    let mut force = false;
    let mut allow_any_issuer = false;
    let mut emit_cdm = None;
    let mut cdm = None;
    let mut deadline = None;
    let mut progress = false;
    let mut max_frames = None;
    let mut max_decompression_ratio = None;
    let mut max_source_bytes = None;
    let mut sample_episodes = None;
    let mut sample_fraction = None;
    let mut sample_seed = None;
    let mut metadata_only = false;
    let mut profile = None;
    let mut fail_on_regression = false;
    let mut interval = None;
    let mut iterations = None;
    let mut print_config = false;
    let mut redact = false;
    let mut full = false;
    let mut attestation = None;
    let mut set: Vec<String> = Vec::new();
    let mut positionals: Vec<String> = Vec::new();
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        // Take the value for a value-flag, rejecting a missing value or one that starts with `-`
        // (which is almost always the next flag, accidentally swallowed).
        let mut value = |flag: &str| -> Result<String, String> {
            match it.next() {
                Some(v) if !v.starts_with('-') => Ok(v.clone()),
                // A negative number is a value the user meant, not the next flag swallowed — and
                // "--max-frames requires a value" pointed at the wrong problem for `--max-frames -5`.
                // It is still rejected, by the parser that knows what the flag accepts.
                Some(v)
                    if v.len() > 1 && v[1..].chars().all(|c| c.is_ascii_digit() || c == '.') =>
                {
                    Ok(v.clone())
                }
                _ => Err(format!("{flag} requires a value")),
            }
        };
        match arg.as_str() {
            "--json" => json = true,
            "--sarif" => sarif = true,
            "--html" => html = true,
            "--force" => force = true,
            "--allow-any-issuer" => allow_any_issuer = true,
            "--fail-on-regression" => fail_on_regression = true,
            "--metadata-only" => metadata_only = true,
            "--progress" => progress = true,
            "--deadline" => deadline = Some(value("--deadline")?),
            "--emit-cdm" => emit_cdm = Some(value("--emit-cdm")?),
            "--cdm" => cdm = Some(value("--cdm")?),
            "--print-config" => print_config = true,
            "--redact" => redact = true,
            "--full" => full = true,
            "--attestation" => attestation = Some(value("--attestation")?),
            // Repeatable: each `--set` adds an element rather than replacing the last.
            "--set" => set.push(value("--set")?),
            "--config" => config = Some(value("--config")?),
            "--format" => format = Some(value("--format")?),
            "--key" => key = Some(value("--key")?),
            "--certificate" => certificate = Some(value("--certificate")?),
            "--out" => out = Some(value("--out")?),
            "--timestamp" => timestamp = Some(value("--timestamp")?),
            "--emit" => emit = Some(value("--emit")?),
            "--fail-on" => fail_on = Some(value("--fail-on")?),
            "--min-score" => min_score = Some(value("--min-score")?),
            "--profile" => profile = Some(value("--profile")?),
            "--max-frames" => max_frames = Some(value("--max-frames")?),
            "--max-decompression-ratio" => {
                max_decompression_ratio = Some(value("--max-decompression-ratio")?)
            }
            "--max-source-bytes" => max_source_bytes = Some(value("--max-source-bytes")?),
            "--sample-episodes" => sample_episodes = Some(value("--sample-episodes")?),
            "--sample-fraction" => sample_fraction = Some(value("--sample-fraction")?),
            "--sample-seed" => sample_seed = Some(value("--sample-seed")?),
            "--audit-log" => audit_log = Some(value("--audit-log")?),
            "--expect-head" => expect_head = Some(value("--expect-head")?),
            "--registry" => registry = Some(value("--registry")?),
            "--reason" => reason = Some(value("--reason")?),
            "--interval" => interval = Some(value("--interval")?),
            "--iterations" => iterations = Some(value("--iterations")?),
            other if other.starts_with('-') => return Err(format!("unknown option `{other}`")),
            other => positionals.push(other.to_string()),
        }
    }
    let path = positionals.first().cloned();
    Ok(Args {
        path,
        format,
        json,
        key,
        certificate,
        out,
        timestamp,
        emit,
        fail_on,
        min_score,
        sarif,
        html,
        config,
        force,
        allow_any_issuer,
        max_frames,
        max_decompression_ratio,
        max_source_bytes,
        sample_episodes,
        sample_fraction,
        sample_seed,
        metadata_only,
        emit_cdm,
        cdm,
        deadline,
        progress,
        profile,
        fail_on_regression,
        interval,
        iterations,
        print_config,
        redact,
        full,
        attestation,
        set,
        audit_log,
        expect_head,
        registry,
        reason,
        positionals,
    })
}

/// Reject every flag the user gave that `command` does not act on.
///
/// The shared parser accepts one flag set for every command, so without this a command silently
/// tolerates flags it has no use for — `inspect --min-score 90` looks like a gate and is not one, and
/// `check --out report.json` looks like it writes a file and does not. Naming the flag is better than
/// ignoring it: the user asked for something that was not going to happen.
///
/// `supported` is an **allow-list**, deliberately. The earlier deny-list form had to be extended by
/// hand every time a flag was added to the parser, and every miss was silent by construction — the
/// failure mode was a flag that did nothing, which is the exact thing this function exists to prevent.
/// Inverted, a flag missing from a command's list is rejected, which is loud and trivially fixed.
/// Reject surplus positional arguments for a command that acts on exactly one.
///
/// The parser was meticulous about flags — unknown ones, unsupported ones, ones missing their value
/// — and then took `positionals.first()` and dropped the rest without a word. The shell makes that
/// an easy mistake to make and an expensive one to miss: `veridex check datasets/*.mcap` expands to
/// several paths, checks only the first, and exits 0 on it while never opening the rest. A CI job
/// reads that as "all my datasets passed". `veridex keygen k1 k2` writes one keypair and silently
/// ignores the second name.
///
/// Same treatment as an unsupported flag, for the same reason: the user asked for something that was
/// not going to happen, and naming it beats ignoring it. `diff` already validated its own two-path
/// form; this is the one-path equivalent.
fn reject_extra_positionals(command: &str, args: &Args, noun: &str) -> Result<(), ExitCode> {
    if args.positionals.len() > 1 {
        eprintln!(
            "veridex: {command} takes one {noun} (got {}: {})",
            args.positionals.len(),
            args.positionals.join(", ")
        );
        return Err(ExitCode::from(EXIT_TOOL_ERROR));
    }
    Ok(())
}

fn reject_flags_except(command: &str, args: &Args) -> Result<(), ExitCode> {
    let supported = supported_flags(command);
    for (flag, given) in args.given_flags() {
        if given && !supported.iter().any(|group| group.contains(&flag)) {
            eprintln!("veridex: {command} does not support {flag}");
            return Err(ExitCode::from(EXIT_TOOL_ERROR));
        }
    }
    Ok(())
}

/// Parse the shared flags or print the error and return a tool-error exit code. Used by every
/// data-consuming command so a bad flag fails loudly and identically everywhere.
fn parse_args_or_exit(rest: &[String]) -> Result<Args, ExitCode> {
    parse_args(rest).map_err(|e| {
        eprintln!("veridex: {e}");
        ExitCode::from(EXIT_TOOL_ERROR)
    })
}

/// Put `SIGPIPE` back to the default disposition Rust's runtime turns off.
///
/// Rust ignores `SIGPIPE` so a write to a closed pipe returns `EPIPE`, and `println!` turns that
/// into a panic -- so `veridex checks | head -5`, or quitting `less` partway through a report,
/// aborted with a Rust backtrace and exit 101. Neither is in the documented `0`/`10`/`20`/`2`
/// contract, and both are ordinary usage. With the default restored the process dies silently on
/// the signal, the way every other command-line tool does.
#[cfg(unix)]
fn restore_default_sigpipe() {
    // SAFETY: `signal` with `SIG_DFL` on `SIGPIPE` is async-signal-safe and is called once, before
    // any thread is spawned or any output is written.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn restore_default_sigpipe() {}

fn main() -> ExitCode {
    restore_default_sigpipe();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `--help` after a subcommand, before the subcommand's own flag allow-list sees it. The usage
    // block lists `--help` under OPTIONS, so `veridex certify --help` reads as supported — and every
    // command rejected it with "unknown option `--help`" and exit 2, because each allow-list names
    // only the flags that command *does* something with. Asking a tool how to use it should not be
    // an error.
    if args.len() > 1 && args[1..].iter().any(|a| a == "--help" || a == "-h") {
        // Just that command's options. Printing the whole tool's help here was the previous fix for
        // `--help` being rejected outright, and it is a wall of flags for eight other commands with
        // the reader left to scan for their own.
        print_command_help(&args[0]);
        return ExitCode::SUCCESS;
    }
    match args.first().map(String::as_str) {
        None | Some("-h") | Some("--help") | Some("help") => {
            print_help();
            ExitCode::SUCCESS
        }
        Some("-V") | Some("--version") | Some("version") => {
            println!("veridex {}", veridex_core::VERSION);
            ExitCode::SUCCESS
        }
        Some("check") => cmd_check(&args[1..]),
        Some("inspect") => cmd_inspect(&args[1..]),
        Some("checks") => cmd_checks(&args[1..]),
        Some("explain") => cmd_explain(&args[1..]),
        Some("certify") => cmd_certify(&args[1..]),
        Some("verify") => cmd_verify(&args[1..]),
        Some("supersedes") => cmd_supersedes(&args[1..]),
        Some("overlap") => cmd_overlap(&args[1..]),
        Some("audit") => cmd_audit(&args[1..]),
        Some("registry") => cmd_registry(&args[1..]),
        Some("keygen") => cmd_keygen(&args[1..]),
        Some("diff") => cmd_diff(&args[1..]),
        Some("watch") => cmd_watch(&args[1..]),
        Some("label") => cmd_label(&args[1..]),
        Some("attest") => cmd_attest(&args[1..]),
        Some("provenance") => cmd_provenance(&args[1..]),
        Some(cmd) => {
            eprintln!("veridex: unknown command `{cmd}`.");
            print_help();
            ExitCode::from(EXIT_TOOL_ERROR)
        }
    }
}

/// The sampling request `args` asks for.
///
/// `--sample-episodes` and `--sample-fraction` are mutually exclusive — accepting both would mean
/// silently picking one, and the user would not know which. `--sample-seed` on its own selects
/// nothing, so it is refused rather than ignored.
fn sample_from(args: &Args) -> Result<Sample, String> {
    match (&args.sample_episodes, &args.sample_fraction) {
        (Some(_), Some(_)) => {
            Err("--sample-episodes and --sample-fraction cannot both be given".into())
        }
        (Some(n), None) => {
            if args.sample_seed.is_some() {
                return Err(
                    "--sample-seed applies to --sample-fraction; --sample-episodes is not a random \
                     draw"
                        .into(),
                );
            }
            let n: u64 = n.parse().map_err(|_| {
                format!("invalid --sample-episodes `{n}` (expected a positive integer)")
            })?;
            Ok(Sample::FirstEpisodes(n))
        }
        (None, Some(f)) => {
            let fraction: f64 = f.parse().map_err(|_| {
                format!("invalid --sample-fraction `{f}` (expected a number in (0, 1])")
            })?;
            let seed: u64 = match &args.sample_seed {
                None => 0,
                Some(s) => s
                    .parse()
                    .map_err(|_| format!("invalid --sample-seed `{s}` (expected an integer)"))?,
            };
            Ok(Sample::Fraction { fraction, seed })
        }
        (None, None) => {
            if args.sample_seed.is_some() {
                return Err("--sample-seed requires --sample-fraction".into());
            }
            Ok(Sample::All)
        }
    }
}

/// The ingest options `args` asks for. `0` removes the ceiling on either budget; anything else must
/// be a positive integer, so a typo can never silently disable a guard.
fn ingest_options(args: &Args) -> Result<IngestOptions, String> {
    /// Parse one budget flag: absent keeps the default, `0` removes the limit.
    fn budget(
        flag: &str,
        given: Option<&str>,
        default: Option<u64>,
    ) -> Result<Option<u64>, String> {
        match given {
            None => Ok(default),
            Some("0") => Ok(None),
            Some(v) => v.parse::<u64>().map(Some).map_err(|_| {
                format!("invalid {flag} `{v}` (expected a positive integer, or 0 for no limit)")
            }),
        }
    }
    let defaults = IngestOptions::default();
    Ok(IngestOptions {
        metadata_only: args.metadata_only,
        sample: sample_from(args)?,
        max_frames: budget(
            "--max-frames",
            args.max_frames.as_deref(),
            defaults.max_frames,
        )?,
        max_decompression_ratio: budget(
            "--max-decompression-ratio",
            args.max_decompression_ratio.as_deref(),
            defaults.max_decompression_ratio,
        )?,
        max_source_bytes: budget(
            "--max-source-bytes",
            args.max_source_bytes.as_deref(),
            defaults.max_source_bytes,
        )?,
        // The deadline is attached by the command that owns the clock, so `inspect` and the others
        // keep the options they always had.
        cancelled: None,
    })
}

/// Read a saved CDM and the fact that it was one, or print why it cannot be used.
///
/// Every refusal here is a case where validating anyway would produce a verdict bound to a hash
/// nothing can reproduce: a file that is not a cache, one written under a different CDM encoding,
/// one whose model no longer hashes to the hash it states.
fn load_cdm_cache(
    path: &str,
) -> Result<(veridex_core::Ingested, Option<veridex_core::CachedInput>), ExitCode> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        eprintln!("veridex: cannot read {path}: {e}");
        ExitCode::from(EXIT_TOOL_ERROR)
    })?;
    let cache = veridex_core::cdm_cache::load(&text).map_err(|e| {
        eprintln!("veridex: {path}: {e}");
        ExitCode::from(EXIT_TOOL_ERROR)
    })?;
    let from = veridex_core::CachedInput {
        veridex_version: cache.veridex_version.clone(),
        cdm_content_hash: cache.cdm_content_hash.clone(),
    };
    Ok((veridex_core::cdm_cache::as_ingested(cache), Some(from)))
}

/// The run's wall-clock budget as a predicate, or `None` when no `--deadline` was given.
///
/// The clock is read here and nowhere in the core: this crate's whole timing surface is one
/// `Instant` taken before the run, exactly as the issuance timestamp is read here rather than in the
/// signing code. The predicate is shared by the ingest and the check loop, so one deadline covers
/// the whole run — almost all of which is the ingest.
fn deadline_from(args: &Args) -> Result<Option<veridex_core::adapter::Cancel>, String> {
    let Some(raw) = &args.deadline else {
        return Ok(None);
    };
    let secs: f64 = raw
        .parse()
        .map_err(|_| format!("invalid --deadline `{raw}` (expected seconds, e.g. 30 or 2.5)"))?;
    if !secs.is_finite() || secs <= 0.0 {
        return Err(format!(
            "invalid --deadline `{raw}` (expected a positive number of seconds)"
        ));
    }
    let started = std::time::Instant::now();
    let budget = std::time::Duration::from_secs_f64(secs);
    Ok(Some(veridex_core::adapter::Cancel::new(move || {
        started.elapsed() >= budget
    })))
}

/// Ingest the dataset named by `args`, autodetecting or honoring `--format`.
/// The source a path argument names: a remote repository when it carries a remote scheme, a local
/// path otherwise.
///
/// Drawn here rather than in the core because the core is handed a `Source`, not a string, and the
/// distinction is about what the *user typed*. A remote source that Veridex cannot read is still
/// refused by name — `veridex_core::adapter` says which of "not a Hub reference", "this build has no
/// remote support", and "a remote read is manifest-only" applies — rather than being read as a
/// relative path that happens not to exist.
fn source_for(path: &str) -> Source {
    const REMOTE_SCHEMES: &[&str] = &["hf://", "http://", "https://", "s3://", "gs://"];
    if REMOTE_SCHEMES.iter().any(|s| path.starts_with(s)) {
        Source::Remote(path.to_string())
    } else {
        Source::Local(PathBuf::from(path))
    }
}

fn ingest(args: &Args) -> Result<veridex_core::Ingested, ExitCode> {
    let Some(path) = &args.path else {
        eprintln!("veridex: missing dataset path");
        return Err(ExitCode::from(EXIT_TOOL_ERROR));
    };
    let source = source_for(path);
    let registry = veridex_core::default_registry();
    let opts = match ingest_options(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("veridex: {e}");
            return Err(ExitCode::from(EXIT_TOOL_ERROR));
        }
    };
    let result = match &args.format {
        Some(fmt) => registry.ingest_as(fmt, &source, &opts),
        None => registry.ingest(&source, &opts),
    };
    result.map_err(|e| report_ingest_error(&registry, &source, &e))
}

/// Print an ingest failure, with a hint when the source is a directory holding things Veridex *can*
/// read.
///
/// The most common first-use mistake is pointing at the folder that holds a dataset rather than at
/// the dataset. `unsupported format: no adapter recognized the source` is correct about the
/// directory and says nothing about the four recordings sitting one level inside it, so a reader who
/// is one `cd` away from working gets a list of eight format names instead.
fn report_ingest_error(
    registry: &veridex_core::AdapterRegistry,
    source: &Source,
    error: &veridex_core::adapter::IngestError,
) -> ExitCode {
    eprintln!("veridex: {error}");
    // A zero-byte file, whatever the adapter made of it. This is what a crashed or killed recorder
    // leaves behind, and every format's parser describes it in that format's own terms — MCAP calls
    // it a record that ended early, which sends a reader hunting for a truncation in a file with no
    // bytes in it. The empty *directory* below already gets this treatment; the file was the case
    // that was missed. Stated before the format-specific hint, because it explains the error rather
    // than qualifying it.
    if let Source::Local(path) = source {
        if std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == 0) {
            eprintln!("       the file is empty (0 bytes)");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    }
    // Two failures deserve a look inside the directory, and for the same reason. `UnsupportedFormat`
    // means no adapter claimed it; a `Parse` failure means one *did* claim it and could not read it
    // — which is what a directory holding a `.dbc` beside an ASAM `.mf4` produces, since the CAN
    // adapter claims any directory with a database in it and then finds no CAN log. Either way the
    // dataset the reader wants may be sitting one level inside, and saying so costs nothing: the
    // list only ever names entries an adapter actually recognizes.
    let worth_looking_inside = matches!(
        error,
        veridex_core::adapter::IngestError::UnsupportedFormat { .. }
            | veridex_core::adapter::IngestError::Parse { .. }
    );
    if let (true, Source::Local(path)) = (worth_looking_inside, source) {
        // A file an adapter recognizes but cannot ingest alone — half of a dataset that takes two
        // files. The error above says nothing was recognized, which is not true of this file, and a
        // reader one `mv` away from working should be told which one.
        for hint in registry.incomplete_hints(source) {
            eprintln!("       {hint}");
        }
        if path.is_dir() {
            let readable = registry.readable_entries(path);
            if readable.is_empty() {
                if std::fs::read_dir(path).is_ok_and(|d| d.count() == 0) {
                    eprintln!("       the directory is empty");
                }
            } else {
                let named: Vec<String> = readable
                    .iter()
                    .map(|(name, format)| format!("{name} ({format})"))
                    .collect();
                eprintln!(
                    "       but {} entr{} inside it {} readable — point Veridex at one of them: {}",
                    readable.len(),
                    if readable.len() == 1 { "y" } else { "ies" },
                    if readable.len() == 1 { "is" } else { "are" },
                    named.join(", ")
                );
            }
        }
    }
    ExitCode::from(EXIT_TOOL_ERROR)
}

/// Parse and range-check a `--min-score` value: an integer 0–100. Returns a human-readable error
/// (without the `veridex:` prefix) on anything else.
fn parse_min_score(v: &str) -> Result<u8, String> {
    match v.parse::<u8>() {
        Ok(n) if n <= 100 => Ok(n),
        _ => Err(format!(
            "invalid --min-score `{v}` (expected an integer 0-100)"
        )),
    }
}

fn cmd_check(rest: &[String]) -> ExitCode {
    let args = match parse_args_or_exit(rest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    // `check` neither signs nor emits: the certificate and provenance flags have no effect here.
    if let Err(code) = reject_flags_except("check", &args) {
        return code;
    }
    if let Err(code) = reject_extra_positionals("check", &args, "dataset path") {
        return code;
    }
    // `--print-config` answers a question about the configuration, not about a dataset: it resolves
    // every layer and prints where each value came from, then exits without ingesting anything.
    if args.print_config {
        return cmd_print_config(&args);
    }
    // One run writes one report. The dispatch below is an if/else chain, so `--json --sarif` emitted
    // SARIF and dropped `--json` without a word -- a CI job doing `check --json --sarif > report.json`
    // silently got the wrong document, and `veridex diff` then rejected it as not a Veridex report.
    // Silently ignoring a flag is exactly what `reject_flags_except` exists to prevent.
    let formats: Vec<&str> = [
        ("--json", args.json),
        ("--sarif", args.sarif),
        ("--html", args.html),
    ]
    .into_iter()
    .filter(|(_, given)| *given)
    .map(|(name, _)| name)
    .collect();
    if formats.len() > 1 {
        eprintln!(
            "veridex: {} cannot be combined; one run writes one report",
            formats.join(" and ")
        );
        return ExitCode::from(EXIT_TOOL_ERROR);
    }
    // `--cdm` validates a saved model in place of a dataset, so it is the one way `check` runs
    // without a path. The combinations that cannot mean anything are refused by name rather than
    // silently ignoring one side: a cache was built by a read whose shape is already recorded in
    // it, so an ingest flag given beside it would be a flag with nothing to act on.
    if args.cdm.is_some() {
        if args.path.is_some() {
            eprintln!(
                "veridex: --cdm validates a saved model instead of a dataset, so it takes no \
                 dataset path (given `{}`)",
                args.path.as_deref().unwrap_or_default()
            );
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
        if args.emit_cdm.is_some() {
            eprintln!("veridex: --emit-cdm writes the model a read built; --cdm reads one back");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
        if args.metadata_only || args.any_sampling_flag() || args.format.is_some() {
            eprintln!(
                "veridex: a saved model already records the read that built it, so --format, \
                 --metadata-only and the sampling flags have nothing to act on with --cdm"
            );
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    } else if args.path.is_none() {
        eprintln!("veridex: missing dataset path, or --cdm <file> to validate a saved model");
        return ExitCode::from(EXIT_TOOL_ERROR);
    }

    // Validate --fail-on up front: an unrecognized value must be an error, never a silent fallback
    // to the default threshold (a `--fail-on warn` typo would otherwise quietly disable strictness).
    if let Some(v) = args.fail_on.as_deref() {
        if v != "error" && v != "warning" {
            eprintln!("veridex: invalid --fail-on `{v}` (expected `error` or `warning`)");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    }

    // Validate --min-score up front: an out-of-range or non-numeric value must be a tool error, not
    // a silently-ignored gate that would let low-scoring data through CI.
    let cli_min_score: Option<u8> = match args.min_score.as_deref().map(parse_min_score) {
        None => None,
        Some(Ok(n)) => Some(n),
        Some(Err(e)) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };

    // Load config from --config, else auto-discover veridex.toml in the cwd.
    let config = match load_config(args.config.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };

    // Reject a config that names checks that don't exist (a typo in disabled_checks or a severity
    // override would otherwise silently no-op), before running anything.
    let engine = match veridex_core::checks::default_engine() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    if let Err(e) = config.validate_check_ids(engine.check_ids()) {
        eprintln!("veridex: {e}");
        return ExitCode::from(EXIT_TOOL_ERROR);
    }

    // A named profile applies its own (tighter) tolerances to the run, exactly as `certify` does.
    // Accepting the flag and ignoring it meant `check --profile world-model-ready` silently judged the
    // data at the looser defaults, and an unknown profile name passed without a word.
    let profile = match profile_name(&args).as_deref() {
        None => None,
        Some(name) => match veridex_core::profile::by_name(name) {
            Some(p) => Some(p),
            None => {
                eprintln!("veridex: {}", profile_error(name));
                return ExitCode::from(EXIT_TOOL_ERROR);
            }
        },
    };

    // The CLI flag overrides the config's min_score (which defaults to no gate).
    let min_score = cli_min_score.or(config.min_score);

    let deadline = match deadline_from(&args) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    let ingest_opts = match ingest_options(&args) {
        Ok(o) => IngestOptions {
            // One deadline covers the whole run: the ingest is where nearly all of a long run's
            // time goes, so a budget that only bound the check loop would almost never fire.
            cancelled: deadline.clone(),
            ..o
        },
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    let registry = veridex_core::default_registry();
    // The thresholds the profile *names* win over the config's: a readiness judgement is only
    // meaningful at those. The ones it does not name stay as the operator configured them — see
    // `Profile::apply_tolerances`, which is why this is not a whole-struct assignment.
    let mut run_config = config.to_run_config();
    if let Some(p) = &profile {
        run_config.tolerances = p.apply_tolerances(run_config.tolerances);
    }
    // An attestation is verified against the dataset's own content hash, which does not exist until
    // the ingest has happened — so the ingest happens here, once, and the verified result is handed
    // to the same pipeline both front ends call.
    //
    // A saved model stands in for that read: everything downstream is the same code, so a cached
    // run renders, gates and scores exactly as the read that saved it did.
    let (ingested, cached) = match &args.cdm {
        Some(file) => match load_cdm_cache(file) {
            Ok(pair) => pair,
            Err(code) => return code,
        },
        None => {
            let source = source_for(args.path.as_deref().unwrap_or_default());
            match ingest_with(&registry, &source, args.format.as_deref(), &ingest_opts) {
                Ok(i) => (i, None),
                Err(code) => return code,
            }
        }
    };
    // `--emit-cdm` saves what this read built, so a later run can validate it without the read.
    // Written before the checks run, so a cancelled or failing run still leaves the model it paid
    // for — the read is the expensive half, and it has already happened.
    if let Some(out) = &args.emit_cdm {
        let cache = veridex_core::cdm_cache::save(&ingested);
        if let Err(e) = std::fs::write(out, veridex_core::cdm_cache::render(&cache)) {
            eprintln!("veridex: cannot write {out}: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
        eprintln!(
            "veridex: wrote the Canonical Dataset Model to {out} (hash {}) — validate it again \
             with `veridex check --cdm {out}`",
            cache.cdm_content_hash
        );
    }
    let (attestation, attested_values) = match &args.attestation {
        None => (None, Vec::new()),
        Some(path) => match load_attestation(path, &ingested.dataset) {
            Ok((signed, producer_key)) => {
                let values = signed
                    .attestation
                    .elements
                    .iter()
                    .map(|e| e.value.clone())
                    .collect();
                let conflicts = veridex_core::conflicts(&ingested.dataset, &signed.attestation)
                    .into_iter()
                    .map(|c| {
                        format!(
                            "{}: recorded `{}` → attested `{}`",
                            c.key, c.recorded, c.attested
                        )
                    })
                    .collect();
                (
                    Some(veridex_core::AppliedAttestation {
                        producer_key,
                        keys: signed
                            .attestation
                            .elements
                            .iter()
                            .map(|e| e.key.clone())
                            .collect(),
                        conflicts,
                    }),
                    values,
                )
            }
            Err(code) => return code,
        },
    };
    // `--progress` goes to stderr, so a `--json` or `--sarif` run can be piped while still showing
    // its progress on a terminal — the report is the stdout contract and nothing else may enter it.
    let progress = |p: veridex_core::RunProgress| {
        eprintln!("checked {}/{} {}", p.completed, p.total, p.check_id);
    };
    let expired = || deadline.as_ref().is_some_and(|d| d.stop());
    let control = veridex_core::RunControl {
        progress: args.progress.then_some(&progress as &dyn Fn(_)),
        cancelled: args
            .deadline
            .is_some()
            .then_some(&expired as &dyn Fn() -> bool),
    };
    let out = veridex_core::check_ingested_cached(
        ingested,
        &run_config,
        attestation.as_ref(),
        control,
        cached,
    );

    // Capture the score before rendering, which consumes `out.trust`.
    let trust_score = out.trust.score;

    // A sound dataset's report is mostly `info` findings — what could not be measured, what
    // provenance is absent — and printing every one of their risk/remedy paragraphs buries the two
    // lines that say whether the data is usable. `--full` restores them; nothing is dropped from any
    // machine-readable output either way.
    let detail = if args.full {
        veridex_core::FindingDetail::Full
    } else {
        veridex_core::FindingDetail::Compact
    };

    // `--redact` is a rendering-time substitution: the run, its verdict, its score, and the exit
    // code below are the unredacted ones. Only what the report *prints* changes, so a shared report
    // and the private one describe the same run — and both carry the same CDM content hash, which
    // is what lets whoever holds the dataset match them.
    let mut redactor = args.redact.then(|| {
        veridex_core::Redactor::for_dataset(&out.ingested.dataset)
            .and_unread_sources(
                out.ingested
                    .report
                    .unread_sources
                    .iter()
                    .map(|u| u.source_path.as_str()),
            )
            // Attested values are not in the CDM, so the redactor cannot find them there — and the
            // conflict finding quotes them.
            .and_attested(attested_values.clone())
    });
    let rendered = match &mut redactor {
        Some(r) => r.redact_verdict(&out.verdict),
        None => out.verdict.clone(),
    };
    // Which dataset the report is about, so `veridex diff` can refuse a comparison of two different
    // ones. Through the same redactor as the verdict: a shared report must not carry the dataset's
    // real name in a field just because it is a new one.
    let reported_dataset_id = match &mut redactor {
        Some(r) => r.redact_text(&out.ingested.dataset.id),
        None => out.ingested.dataset.id.clone(),
    };

    // The readiness verdict, when a profile was named. Rendered for *every* output shape, not only
    // the terminal one: a profile is what the run is "judged against", and a CI consumer -- which
    // is precisely who reads --json, --sarif and --html -- was given the profile's tolerances and
    // none of its criterion verdicts, so the one thing the flag names was unreportable to a machine.
    // Only a readiness profile has criteria to report. A threshold profile (`strict`, `standard`)
    // moves what the run measures at and claims nothing about readiness, so rendering a block for it
    // would print NOT READY about criteria it never had.
    let readiness = profile
        .as_ref()
        .filter(|p| p.judges_readiness())
        .map(|p| ReadinessReport::evaluate(p, &out.verdict, &out.ingested.dataset));

    // `--out` writes the report where the caller asks instead of to stdout. Shell redirection is the
    // obvious alternative and is not equivalent everywhere: PowerShell's `>` writes UTF-16 with a
    // BOM, which is not the JSON or SARIF any consumer will parse.
    let emit = |document: String| -> Result<(), ExitCode> {
        match &args.out {
            None => {
                println!("{document}");
                Ok(())
            }
            Some(path) => match std::fs::write(path, format!("{document}\n")) {
                Ok(()) => {
                    // On stderr, so `--out` composes with a caller that is also reading stdout.
                    eprintln!("wrote {path}");
                    Ok(())
                }
                Err(e) => {
                    eprintln!("veridex: cannot write {path}: {e}");
                    Err(ExitCode::from(EXIT_TOOL_ERROR))
                }
            },
        }
    };
    if args.html {
        if let Err(code) = emit(veridex_core::render_html_with_readiness(
            &rendered,
            Some(out.trust),
            readiness.as_ref(),
        )) {
            return code;
        }
    } else if args.sarif {
        if let Err(code) = emit(
            serde_json::to_string_pretty(&veridex_core::render_sarif_with_readiness(
                &rendered,
                readiness.as_ref(),
            ))
            .expect("sarif serializes"),
        ) {
            return code;
        }
    } else if args.json {
        if let Err(code) = emit(veridex_core::render_json_with_readiness(
            &rendered,
            Some(out.trust),
            readiness.as_ref(),
            Some(&reported_dataset_id),
        )) {
            return code;
        }
    } else {
        print!(
            "{}",
            veridex_core::render_terminal_with(&rendered, Some(out.trust), 10, detail)
        );
        // A footer naming what was actually read. Silent for a local dataset, which is identified
        // by the path the reader typed and cannot change under them between two runs of the same
        // command — unlike a Hub branch, which can.
        if let Some(source) = remote_source(&out.ingested.dataset) {
            println!("  Source:   {source}");
        }
        // `--help` says a profile is what the run is "judged against", and until now `check` only
        // borrowed its tolerances — it printed no criterion verdicts at all, so the one thing the
        // flag names was the one thing it did not report. `certify` renders the same block from the
        // same helper; the difference is that this one is not signed.
        if let Some(readiness) = &readiness {
            print!("\n{}", veridex_core::render_readiness(readiness, "  "));
        }
    }

    // A score gate is a claim about *the dataset*, so it holds only over a run that looked at the
    // whole dataset with the whole catalog. Every way of falling short of that is refused rather
    // than silently honored, because a gate that quietly does nothing is worse than one that is
    // absent — and each of these is one flag or one config line away from a green CI job.
    //
    // The data axis starts at 100 and only deducts, so anything that stops a check from measuring
    // *raises* the score. That is what makes all three of these bypasses rather than inaccuracies.
    if min_score.is_some() {
        let refusal = if !out.verdict.coverage.frames_read() {
            Some(
                "--metadata-only run — its data score is computed over checks that had no data to \
                 measure, so it says nothing about the dataset"
                    .to_string(),
            )
        } else if let veridex_core::engine::CoverageNote::Sample { request, .. } =
            &out.verdict.coverage
        {
            // A sample was previously waved through as "real data, just less of it". It is less of
            // it precisely where it matters: the episodes it skipped are where the defect it is
            // being asked to catch would be. On this repo's own demo dataset — whose generator puts
            // the flaw in episode 1 — a full run fails `--min-score 75` at 69 and
            // `--sample-episodes 1` passes it at 79.
            Some(format!(
                "sampled run ({request}) — the episodes it skipped are exactly where the defect \
                 the gate is meant to catch would be"
            ))
        } else if out.verdict.scope_narrowed() {
            // Includes `categories = []`, which runs no checks at all and scores a clean 100 on the
            // data axis, and a moved tolerance, which passes data the default would have failed.
            Some(
                "narrowed run — checks were deselected, a severity overridden, a threshold \
                 loosened, or a stream offset declared, so the score was earned within that selection and not over the catalog \
                 (see the SCOPE.NARROWED finding)"
                    .to_string(),
            )
        } else {
            None
        };
        if let Some(reason) = refusal {
            eprintln!("veridex: --min-score cannot gate a {reason}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    }

    // A trust score below --min-score fails the run regardless of finding severities, so CI can
    // enforce a minimum score directly. Reported on stderr so it is visible above the exit code.
    if let Some(min) = min_score {
        if trust_score < min {
            eprintln!("veridex: trust score {trust_score} is below the required minimum {min}");
            return ExitCode::from(EXIT_FAIL);
        }
    }

    // Failure threshold: --fail-on overrides the config, which defaults to `error`.
    let fail_on_warning = match args.fail_on.as_deref() {
        Some("warning") => true,
        Some(_) => false,
        None => config.fail_on == veridex_core::FailOn::Warning,
    };
    ExitCode::from(exit_code_for_status(out.verdict.status, fail_on_warning))
}

/// Map a verdict status to a CI exit code under the configured failure threshold: `0` pass, `10`
/// pass-with-warnings, `20` fail. When `fail_on_warning` is set, warnings escalate to the fail code.
/// This is the CI contract, kept as a pure function so it is unit-tested directly.
fn exit_code_for_status(status: Status, fail_on_warning: bool) -> u8 {
    match status {
        Status::Pass => EXIT_PASS,
        Status::PassWithWarnings if fail_on_warning => EXIT_FAIL,
        Status::PassWithWarnings => EXIT_WARN,
        Status::Fail => EXIT_FAIL,
    }
}

/// A loaded configuration: the file's values with the environment merged on top, plus what came
/// from where, so `--print-config` can attribute every value to the layer that set it.
struct LoadedConfig {
    config: veridex_core::CheckConfig,
    /// The config file that was read, if any.
    path: Option<String>,
    /// The `veridex.toml` keys the environment set.
    from_env: std::collections::BTreeSet<String>,
}

/// The message for a `--profile` name that resolves to nothing.
///
/// A name Veridex deliberately does not provide gets the reason rather than "unknown": `lenient` is
/// the one people reach for, and "no such profile" would read as an oversight instead of a refusal.
fn profile_error(name: &str) -> String {
    match veridex_core::profile::refusal_reason(name) {
        Some(reason) => format!("`{name}` is not a profile Veridex provides: {reason}"),
        None => format!(
            "unknown profile `{name}` (known: {})",
            veridex_core::profile::KNOWN_PROFILES.join(", ")
        ),
    }
}

/// The policy profile a run uses: `--profile`, else `VERIDEX_PROFILE`, else none.
///
/// The environment sits under the flag and over the file, and a profile is selected the same way —
/// so a CI image can pin the profile every job is judged against, and a job can still override it.
fn profile_name(args: &Args) -> Option<String> {
    if let Some(name) = &args.profile {
        return Some(name.clone());
    }
    match std::env::var("VERIDEX_PROFILE") {
        Ok(name) if !name.trim().is_empty() => Some(name.trim().to_string()),
        _ => None,
    }
}

/// Load config from an explicit path, or auto-discover `veridex.toml` in the current directory,
/// then merge the `VERIDEX_*` environment over it.
///
/// This is the configuration spec's precedence — defaults, then file, then environment, then the
/// flags each command applies itself. Returns the defaults when there is no file and no
/// environment.
fn load_config(explicit: Option<&str>) -> Result<veridex_core::CheckConfig, String> {
    load_config_layers(explicit).map(|l| l.config)
}

/// [`load_config`], keeping the provenance of each layer.
fn load_config_layers(explicit: Option<&str>) -> Result<LoadedConfig, String> {
    let path = config_path_used(explicit);
    let file = match &path {
        None => veridex_core::CheckConfig::default(),
        Some(p) => {
            let text =
                std::fs::read_to_string(p).map_err(|e| format!("cannot read config {p}: {e}"))?;
            veridex_core::CheckConfig::from_toml(&text).map_err(|e| e.to_string())?
        }
    };
    let (config, from_env) =
        veridex_core::config::env::merge(file, std::env::vars()).map_err(|e| e.to_string())?;
    Ok(LoadedConfig {
        config,
        path,
        from_env,
    })
}

/// `veridex checks` — list the built-in check catalog (id, category, default severity, scope,
/// title), so users can discover what runs without validating a dataset. `--json` emits the
/// structured catalog.
/// `veridex check --print-config` — print the effective merged configuration and exit.
///
/// The configuration spec's precedence is built-in defaults, then the config file, then the
/// command line; `--profile` sits between the file and the flags, and may only tighten. A verdict
/// records the *resolved* numbers, which cannot answer the question people actually ask — why is
/// this threshold 20 ms when my `veridex.toml` says 50? — so each setting is printed with the layer
/// that set it, and with what that layer overrode.
///
/// It reads no dataset, so it takes no path. The config is validated exactly as a run would validate
/// it: an unknown check id or an out-of-range tolerance is an error here too, which makes this the
/// cheapest way to check a `veridex.toml` before pointing it at a dataset.
fn cmd_print_config(args: &Args) -> ExitCode {
    // `--print-config` answers a question about the configuration and reads no data, so every flag
    // that describes a *run over a dataset* would be accepted and do nothing — the failure this
    // CLI's whole allow-list exists to prevent. Refused by name, including a dataset path, which is
    // the most natural thing to type here and the most misleading to ignore.
    for (flag, given) in [
        ("--sample-episodes", args.sample_episodes.is_some()),
        ("--sample-fraction", args.sample_fraction.is_some()),
        ("--sample-seed", args.sample_seed.is_some()),
        ("--metadata-only", args.metadata_only),
        ("--max-frames", args.max_frames.is_some()),
        (
            "--max-decompression-ratio",
            args.max_decompression_ratio.is_some(),
        ),
        ("--max-source-bytes", args.max_source_bytes.is_some()),
        ("--format", args.format.is_some()),
        ("--sarif", args.sarif),
        ("--html", args.html),
        ("--redact", args.redact),
        ("--full", args.full),
        ("--out", args.out.is_some()),
        ("--attestation", args.attestation.is_some()),
    ] {
        if given {
            eprintln!(
                "veridex: --print-config does not support {flag} — it reads no dataset, it prints \
                 the configuration a run would use"
            );
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    }
    if !args.positionals.is_empty() {
        eprintln!(
            "veridex: --print-config takes no dataset path (got {}) — the configuration does not \
             depend on one",
            args.positionals.join(", ")
        );
        return ExitCode::from(EXIT_TOOL_ERROR);
    }

    let loaded = match load_config_layers(args.config.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    let config = loaded.config;
    let engine = match veridex_core::checks::default_engine() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    if let Err(e) = config.validate_check_ids(engine.check_ids()) {
        eprintln!("veridex: {e}");
        return ExitCode::from(EXIT_TOOL_ERROR);
    }
    let profile = match profile_name(args).as_deref() {
        None => None,
        Some(name) => match veridex_core::profile::by_name(name) {
            Some(p) => Some(p),
            None => {
                eprintln!("veridex: {}", profile_error(name));
                return ExitCode::from(EXIT_TOOL_ERROR);
            }
        },
    };
    let cli_min_score = match args.min_score.as_deref().map(parse_min_score) {
        None => None,
        Some(Ok(n)) => Some(n),
        Some(Err(e)) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    let fail_on_flag = match args.fail_on.as_deref() {
        None => None,
        Some("error") => Some(veridex_core::FailOn::Error),
        Some("warning") => Some(veridex_core::FailOn::Warning),
        Some(v) => {
            eprintln!("veridex: invalid --fail-on `{v}` (expected `error` or `warning`)");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };

    let mut tolerances = config.to_run_config().tolerances;
    if let Some(p) = &profile {
        tolerances = p.apply_tolerances(tolerances);
    }
    let inputs = veridex_core::effective::Inputs {
        config_path: loaded.path,
        file: &config,
        from_env: &loaded.from_env,
        profile: profile.as_ref(),
        tolerances,
        fail_on: fail_on_flag.unwrap_or(config.fail_on),
        fail_on_from_flag: fail_on_flag.is_some(),
        min_score: cli_min_score.or(config.min_score),
        min_score_from_flag: cli_min_score.is_some(),
    };
    if args.json {
        println!("{}", veridex_core::render_effective_config_json(&inputs));
    } else {
        print!("{}", veridex_core::render_effective_config(&inputs));
    }
    ExitCode::SUCCESS
}

/// The config file a run reads: the explicit `--config`, else `VERIDEX_CONFIG`, else an
/// auto-discovered `veridex.toml`, else none.
///
/// `VERIDEX_CONFIG` sits where the environment sits in the precedence order — under the flag, over
/// the convention — so a container can point at a config without a flag, and a flag still wins.
fn config_path_used(explicit: Option<&str>) -> Option<String> {
    if let Some(p) = explicit {
        return Some(p.to_string());
    }
    if let Ok(p) = std::env::var("VERIDEX_CONFIG") {
        if !p.trim().is_empty() {
            return Some(p);
        }
    }
    std::path::Path::new("veridex.toml")
        .is_file()
        .then(|| "veridex.toml".to_string())
}

fn cmd_checks(rest: &[String]) -> ExitCode {
    let args = match parse_args_or_exit(rest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    // `checks` reads no dataset and runs nothing; only the output format applies.
    if let Err(code) = reject_flags_except("checks", &args) {
        return code;
    }
    let engine = match veridex_core::checks::default_engine() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    let catalog = engine.catalog();

    if args.json {
        println!("{}", veridex_core::render_catalog_json(&catalog));
        return ExitCode::SUCCESS;
    }

    println!("{} built-in checks:", catalog.len());
    // Size the id column to the longest id so every row aligns regardless of id length.
    let id_w = catalog.iter().map(|c| c.id.len()).max().unwrap_or(0);
    for c in &catalog {
        println!(
            "  {:<id_w$} {:<11} {:<8} {:<8} {}",
            c.id,
            c.category.tag(),
            c.default_severity.tag(),
            c.scope.tag(),
            c.title,
        );
        // The finding codes this check can emit, indented under it. A code marked `†` means the
        // check could not measure, rather than that it measured something wrong — the difference a
        // reader most needs from this listing, since a clean run and an unmeasured one produce the
        // same silence.
        let codes: Vec<String> = c
            .finding_codes
            .iter()
            .map(|code| {
                if c.abstention_codes.contains(code) {
                    format!("{code}†")
                } else {
                    (*code).to_string()
                }
            })
            .collect();
        println!("  {:<id_w$} {}", "", codes.join(", "));
    }
    if catalog.iter().any(|c| !c.abstention_codes.is_empty()) {
        println!();
        println!(
            "† this finding reports that the check could not measure, not that the data is wrong."
        );
    }
    ExitCode::SUCCESS
}

/// Render a stream's declared dtype/shape as a trailing `, <dtype> [<dims>]` note for `inspect`.
/// Empty when the source declares neither (Veridex never infers a schema).
fn describe_schema(dtype: &Option<String>, shape: &Option<Vec<u64>>) -> String {
    let mut parts = Vec::new();
    if let Some(d) = dtype {
        parts.push(d.clone());
    }
    if let Some(s) = shape {
        let dims: Vec<String> = s.iter().map(|d| d.to_string()).collect();
        parts.push(format!("[{}]", dims.join(",")));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(", {}", parts.join(" "))
    }
}

fn cmd_inspect(rest: &[String]) -> ExitCode {
    let args = match parse_args_or_exit(rest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    // `inspect` runs no checks, so nothing about gating, scoring, or signing applies to it.
    if let Err(code) = reject_flags_except("inspect", &args) {
        return code;
    }
    if let Err(code) = reject_extra_positionals("inspect", &args, "dataset path") {
        return code;
    }
    let mut ingested = match ingest(&args) {
        Ok(i) => i,
        Err(code) => return code,
    };
    // Canonicalize before rendering: the content hash treats these collections as sets, so two
    // ingests that hash identically must also render identically.
    ingested.dataset.canonicalize_order();
    let d = &ingested.dataset;

    if args.json {
        // The CDM plus what the ingest covered, rendered by the shared core helper the Python
        // binding calls -- so the two front-ends are byte-identical by construction. A bare CDM
        // dump dropped the coverage caveat the terminal render prints, and those zeros are the
        // request, not the data.
        println!("{}", veridex_core::render_inspect_json(&ingested));
        return ExitCode::SUCCESS;
    }

    // Every name below can come from the dataset's own files — a Zarr `.zattrs` sets the task, the
    // stream names and the clock id — and this is a terminal that interprets escape sequences. See
    // `veridex_core::tty_safe`.
    println!("Dataset: {}", veridex_core::tty_safe(&d.id));
    println!("  format:   {}", ingested.report.format_id);
    println!("  CDM hash: {}", veridex_core::content_hash(d));
    // A remote read is the one source that can change under the reader: `hf://org/name` is a
    // branch, and a branch moves. The commit the Hub served is what makes this run re-runnable, so
    // it is printed beside the hash it produced rather than left only in the CDM.
    if let Some(source) = remote_source(d) {
        println!("  source:   {source}");
    }
    // A sampled inspect describes a subset. Said up front, next to the hash it produced, so the
    // summary below is not read as the shape of the whole dataset.
    match &ingested.report.coverage {
        veridex_core::Coverage::Full => {}
        veridex_core::Coverage::Sample { sample, .. } => {
            println!(
                "  coverage: SAMPLE — {} (this summary covers only the episodes listed below)",
                sample.describe()
            );
        }
        // Without this the listing reads "episode 0 — 2 stream(s), 0 frame(s)" for every episode,
        // which is indistinguishable from a dataset whose episodes are genuinely empty — the exact
        // defect `STRUCTURAL.EMPTY_STREAM` exists to report. The zeros are the request, not the data.
        veridex_core::Coverage::MetadataOnly { .. } => {
            println!(
                "  coverage: METADATA-ONLY — no stream payload was read, so every frame count \
                 below is 0 by request, not by defect"
            );
        }
    }
    println!("  episodes: {}", d.episodes.len());
    for ep in &d.episodes {
        let frames: usize = ep.streams.iter().map(|s| s.frames.len()).sum();
        let span = match ep.duration_ns() {
            Some(ns) => format!(", {:.3}s", ns as f64 / 1e9),
            None => String::new(),
        };
        let task = match &ep.task {
            Some(t) => format!("  task: \"{}\"", veridex_core::tty_safe(t)),
            None => String::new(),
        };
        println!(
            "  · episode {} — {} stream(s), {} frame(s){}{}",
            ep.index,
            ep.streams.len(),
            frames,
            span,
            task
        );
        for s in &ep.streams {
            // A latched stream is exempt from the checks that ask whether a stream covers the
            // recording's window, so a reader who does not see a `SINGLE_FRAME_STREAM` warning
            // against a one-frame topic should be able to see *why* — otherwise the exemption is
            // invisible and reads as a check that failed to run.
            let latched = if s.latched == Some(true) {
                ", latched"
            } else {
                ""
            };
            println!(
                "      {} [{}] — {} frame(s), clock `{}`{}{}",
                veridex_core::tty_safe(&s.name),
                s.modality.tag(),
                s.frames.len(),
                veridex_core::tty_safe(&s.clock_id),
                latched,
                describe_schema(&s.dtype, &s.shape),
            );
        }
    }
    if !ingested.report.unmapped_fields.is_empty()
        || !ingested.report.unread_sources.is_empty()
        || !ingested.report.omitted_fields.is_empty()
    {
        println!("  coverage notes:");
        // Listed first, and under its own label: "unread" means there is data here that was not
        // looked at, which is a hole in the run. "unmapped" means the CDM has no shape for a field,
        // which costs the reader nothing. They shared one label until a dataset with half its
        // shards unread was found to produce a verdict identical to the intact one.
        for u in &ingested.report.unread_sources {
            println!(
                "      UNREAD:   {} ({})",
                veridex_core::tty_safe(&u.source_path),
                veridex_core::tty_safe(&u.note)
            );
        }
        for u in &ingested.report.unmapped_fields {
            println!(
                "      unmapped: {} ({})",
                veridex_core::tty_safe(&u.source_path),
                veridex_core::tty_safe(&u.note)
            );
        }
        for o in &ingested.report.omitted_fields {
            println!("      omitted:  {}", veridex_core::tty_safe(o));
        }
    }
    print!("{}", provenance_summary(d));
    print!("{}", veridex_core::simref::render_references(d));
    print!("{}", veridex_core::scenario::render_coverage(d));
    ExitCode::SUCCESS
}

/// The line naming a remote source and the commit it was read at, or nothing for a local one.
///
/// A remote read is the one source that can change under the reader: `hf://org/name` names a
/// branch, and a branch moves. The commit the Hub served is what makes the run re-runnable, so it
/// is printed beside the hash it produced rather than left only in the CDM. Rendered here rather
/// than in the core report because it describes *where the bytes came from*, which a verdict
/// deliberately does not speak about — a verdict identifies its dataset by content hash alone.
fn remote_source(d: &veridex_core::cdm::Dataset) -> Option<String> {
    let repo = meta(d, "hub_repo")?;
    let revision = meta(d, "hub_revision").unwrap_or("main");
    Some(match meta(d, "hub_commit") {
        Some(commit) => format!("hf://{repo}@{revision} (commit {commit})"),
        None => format!(
            "hf://{repo}@{revision} (the Hub named no commit, so this run identifies only the \
             revision it asked for)"
        ),
    })
}

/// One of the dataset's metadata values by key, if it recorded one.
fn meta<'a>(d: &'a veridex_core::cdm::Dataset, key: &str) -> Option<&'a str> {
    d.metadata
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

/// Render the dataset's provenance coverage: the count known/asserted/unknown (the certificate's 30%
/// axis) followed by each expected element's real value and class, or `missing`. Placeholder values
/// don't count and are shown as missing, matching how the score treats them.
fn provenance_summary(d: &veridex_core::cdm::Dataset) -> String {
    use std::fmt::Write;
    use veridex_core::cdm::ProvenanceClass;
    let cov = veridex_core::ProvenanceCoverage::of(d);
    let mut out = String::new();
    let _ = writeln!(
        out,
        "  provenance: {}/{} covered ({}% — known {}, asserted {}, unknown {})",
        cov.known + cov.asserted,
        cov.total(),
        cov.covered_pct(),
        cov.known,
        cov.asserted,
        cov.unknown,
    );
    /// How many values a single provenance key lists before the remainder is counted. A bus log
    /// names one ECU per node and a merged dataset one upstream per parent; the line stays a
    /// sentence a person can read, and the count says what it left out.
    const MAX_LISTED_VALUES: usize = 4;

    for key in veridex_core::certificate::EXPECTED_PROVENANCE_KEYS {
        // Show the *strongest* covering class for the key (known > asserted), matching how
        // ProvenanceCoverage counts it — a plain `.find()` would show whichever happens to come
        // first, so the displayed `[class]` could disagree with the counted coverage above.
        let class_rank = |c: ProvenanceClass| match c {
            ProvenanceClass::Known => 2,
            ProvenanceClass::Asserted => 1,
            ProvenanceClass::Unknown => 0,
        };
        // Paired with the scope of the record each element came from. An element is only a fact
        // about the whole dataset when a dataset-scoped record supplies it; an episode- or
        // stream-scoped one speaks for that episode alone, and printing it unqualified says the
        // dataset carries lineage when one episode of a thousand does.
        let covering: Vec<(
            &veridex_core::cdm::ProvenanceScope,
            &veridex_core::cdm::ProvenanceElement,
        )> = d
            .provenance
            .iter()
            .flat_map(|r| r.elements.iter().map(move |e| (&r.scope, e)))
            .filter(|(_, e)| {
                e.key == *key && e.class != ProvenanceClass::Unknown && e.has_real_value()
            })
            .collect();
        let Some(strongest) = covering.iter().map(|(_, e)| class_rank(e.class)).max() else {
            let _ = writeln!(out, "      {key}: missing");
            continue;
        };
        // How much of the dataset this key actually describes. Silent when a dataset-scoped record
        // supplies it (that covers everything by construction) or when every episode carries one —
        // the qualifier exists for the gap, not as decoration on a complete answer.
        let mut episodes_covered: std::collections::BTreeSet<u64> = Default::default();
        let mut dataset_scoped = false;
        for (scope, _) in &covering {
            match scope {
                veridex_core::cdm::ProvenanceScope::Dataset => dataset_scoped = true,
                veridex_core::cdm::ProvenanceScope::Episode(i) => {
                    episodes_covered.insert(*i);
                }
                veridex_core::cdm::ProvenanceScope::Stream { episode, .. } => {
                    episodes_covered.insert(*episode);
                }
            }
        }
        let total_episodes = d.episodes.len();
        let partial =
            if !dataset_scoped && total_episodes > 0 && episodes_covered.len() < total_episodes {
                format!(
                    " (recorded for {} of {total_episodes} episode(s))",
                    episodes_covered.len()
                )
            } else {
                String::new()
            };
        // Every value the dataset carries for this key, not the first one. A rig acquired from four
        // devices and a dataset merged from three parents each record several elements, and showing
        // one of them looks like the whole answer.
        let mut values: Vec<&str> = Vec::new();
        for (_, e) in covering
            .iter()
            .filter(|(_, e)| class_rank(e.class) == strongest)
        {
            let value = e.value.as_deref().unwrap_or_default();
            if !values.contains(&value) {
                values.push(value);
            }
        }
        let class = covering
            .iter()
            .find(|(_, e)| class_rank(e.class) == strongest)
            .map(|(_, e)| e.class.tag())
            .unwrap_or_default();
        // The values are the dataset's own text — a license string, a sensor name out of a
        // manifest — on their way to a terminal.
        let shown = values
            .iter()
            .take(MAX_LISTED_VALUES)
            .map(|v| veridex_core::tty_safe(v))
            .collect::<Vec<_>>()
            .join(", ");
        let rest = values.len().saturating_sub(MAX_LISTED_VALUES);
        if rest > 0 {
            let _ = writeln!(
                out,
                "      {key}: {shown} (+{rest} more) [{class}]{partial}"
            );
        } else {
            let _ = writeln!(out, "      {key}: {shown} [{class}]{partial}");
        }
    }
    out
}

/// Where `out_path` would land, if that is inside the dataset directory `source` names.
///
/// `None` when the dataset is a single file (writing beside it is not writing into it), when either
/// path cannot be resolved, or when the output is somewhere else entirely.
fn writes_inside_dataset(source: &str, out_path: &str) -> Option<String> {
    let root = std::path::Path::new(source).canonicalize().ok()?;
    if !root.is_dir() {
        return None;
    }
    let out = std::path::Path::new(out_path);
    // The file does not exist yet, so resolve its parent and rejoin the name.
    let parent = out.parent().filter(|p| !p.as_os_str().is_empty());
    let resolved = match parent {
        Some(p) => p.canonicalize().ok()?,
        None => std::env::current_dir().ok()?,
    };
    resolved
        .starts_with(&root)
        .then(|| resolved.display().to_string())
}

fn cmd_certify(rest: &[String]) -> ExitCode {
    let args = match parse_args_or_exit(rest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    // Sampling gets its own message: "certify does not support --sample-episodes" is true but does
    // not say why, and the why is the whole point — a certificate is a claim about a dataset, and the
    // episodes a sample never read are where the problem it would wave through is.
    if args.any_sampling_flag() {
        eprintln!(
            "veridex: certify does not support sampling — a certificate speaks for the whole \
             dataset, so issue it from a full check"
        );
        return ExitCode::from(EXIT_TOOL_ERROR);
    }
    // Same reasoning, different omission: a metadata-only run never opened the data a certificate
    // would be attesting.
    if args.metadata_only {
        eprintln!(
            "veridex: certify does not support --metadata-only — a certificate speaks for a \
             dataset's data, and a metadata-only run checks only its manifest"
        );
        return ExitCode::from(EXIT_TOOL_ERROR);
    }
    // Otherwise: no report-format flags — `certify` writes a signed document, not a report.
    if let Err(code) = reject_flags_except("certify", &args) {
        return code;
    }
    if let Err(code) = reject_extra_positionals("certify", &args, "dataset path") {
        return code;
    }
    let Some(key_path) = &args.key else {
        eprintln!("veridex: certify requires --key <secret-key-file>");
        return ExitCode::from(EXIT_TOOL_ERROR);
    };
    // Wrapped on read: the key file's plaintext lives to the end of this function otherwise, and
    // is then dropped un-scrubbed into a freed heap allocation.
    let secret = match std::fs::read_to_string(key_path).map(veridex_core::Zeroizing::new) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("veridex: cannot read key {key_path}: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    let Some(keypair) = SigningKeypair::from_secret_hex(&secret) else {
        eprintln!("veridex: {key_path} is not a valid 32-byte hex secret key");
        return ExitCode::from(EXIT_TOOL_ERROR);
    };

    let Some(path) = &args.path else {
        eprintln!("veridex: missing dataset path");
        return ExitCode::from(EXIT_TOOL_ERROR);
    };
    // Resolve a readiness profile if one was requested; an unknown name is a tool error.
    let profile = match &profile_name(&args) {
        None => None,
        Some(name) => match veridex_core::profile::by_name(name) {
            Some(p) => Some(p),
            None => {
                eprintln!("veridex: {}", profile_error(name));
                return ExitCode::from(EXIT_TOOL_ERROR);
            }
        },
    };

    let source = Source::Local(PathBuf::from(path));
    let registry = veridex_core::default_registry();
    let ingest_opts = match ingest_options(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    // Honor the same configuration `check` does — from `--config` or an auto-discovered
    // `veridex.toml`. Ignoring it meant a certificate could disagree with the `check` a user had just
    // run on the same data in the same directory, and that a config naming a nonexistent check was
    // silently accepted here while `check` rejected it.
    let config = match load_config(args.config.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    let engine = match veridex_core::checks::default_engine() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    if let Err(e) = config.validate_check_ids(engine.check_ids()) {
        eprintln!("veridex: {e}");
        return ExitCode::from(EXIT_TOOL_ERROR);
    }
    // A profile applies the tolerances it names (e.g. tighter cross-sensor sync) over the config's —
    // a readiness judgement means nothing at looser thresholds than it names. Thresholds it does not
    // name are left as configured rather than reset to the defaults.
    let mut run_config = config.to_run_config();
    if let Some(p) = &profile {
        run_config.tolerances = p.apply_tolerances(run_config.tolerances);
    }
    let ingested = match ingest_with(&registry, &source, args.format.as_deref(), &ingest_opts) {
        Ok(i) => i,
        Err(code) => return code,
    };
    let attestation = match &args.attestation {
        None => None,
        Some(path) => match applied_attestation(path, &ingested.dataset) {
            Ok(a) => Some(a),
            Err(code) => return code,
        },
    };
    let out = veridex_core::check_ingested(ingested, &run_config, attestation.as_ref());

    // A certificate speaks for a whole dataset. Refuse to mint one from a run that only looked at
    // part of it, rather than issuing a portable claim wider than the evidence behind it.
    if let Err(e) = Certificate::certifiable(&out.verdict) {
        eprintln!("veridex: {e}");
        return ExitCode::from(EXIT_TOOL_ERROR);
    }

    // Timestamp is caller-supplied (the core never reads a clock). Default to unix seconds.
    let timestamp = args.timestamp.clone().unwrap_or_else(issued_timestamp);
    let mut cert = Certificate::build(
        out.ingested.dataset.id.clone(),
        &out.verdict,
        out.trust.clone(),
        // Attestation-aware, or the certificate's coverage block would contradict its own trust
        // score: the score counts an attested element and a block computed from the dataset alone
        // does not. One signed document, two provenance numbers, is a document nobody can act on.
        ProvenanceCoverage::of_with_attested(
            &out.ingested.dataset,
            &attestation
                .as_ref()
                .map(|a| a.keys.clone())
                .unwrap_or_default(),
        ),
        Issuance {
            key_id: keypair.public_hex(),
            timestamp,
        },
    );
    // Attach the per-criterion readiness report when a *readiness* profile was requested (design
    // A4). A threshold profile (`strict`, `standard`) has no criteria, and signing an empty block
    // would attest a readiness judgement nobody made — the tolerances it applied are already in the
    // certificate's effective config, which is what it actually changed.
    // Who asserted what, signed like every other field: provenance coverage is a third of the trust
    // score, and a reader who does not trust the producer key has to be able to see which elements
    // came from it.
    if let Some(applied) = &attestation {
        cert.attestation = Some(veridex_core::certificate::document::AttestationRecord {
            producer_key: applied.producer_key.clone(),
            keys: applied.keys.clone(),
            timestamp: attestation_timestamp(args.attestation.as_deref()),
        });
    }
    if let Some(p) = profile.as_ref().filter(|p| p.judges_readiness()) {
        cert.readiness = Some(ReadinessReport::evaluate(
            p,
            &out.verdict,
            &out.ingested.dataset,
        ));
    }
    let signed = sign(cert, &keypair);

    let out_path = args
        .out
        .clone()
        .unwrap_or_else(|| format!("{}.veridex.json", out.ingested.dataset.id));
    // The default output name is relative, so it lands in the working directory -- which is *inside
    // the dataset* when the user ran `cd my-dataset && veridex certify .`, the most natural way to
    // do it. "Veridex only reads and reports. It never mutates your dataset" is a promise the README
    // makes and the adoption guide repeats, and writing a certificate into the tree breaks it. The
    // CDM hash is unaffected, so nothing is corrupted -- but a promise that holds except when it is
    // inconvenient is not one a user can rely on, so this is refused with the one-flag fix rather
    // than warned about.
    if args.out.is_none() {
        if let Some(inside) = writes_inside_dataset(path, &out_path) {
            eprintln!(
                "veridex: the default certificate path `{out_path}` would be written inside the \
                 dataset at `{inside}`, and Veridex never writes into a dataset. Pass `--out \
                 <path>` to choose somewhere else."
            );
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    }
    let document = match serde_json::to_string_pretty(&signed) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    if let Err(e) = std::fs::write(&out_path, &document) {
        eprintln!("veridex: cannot write {out_path}: {e}");
        return ExitCode::from(EXIT_TOOL_ERROR);
    }
    // The status belongs on this line. The certificate records it honestly and `verify` prints it,
    // but the *issuing* side printed only the grade — so an operator saw "certified … grade D (69)"
    // with no signal that the dataset had failed validation, and `veridex certify … && publish`
    // published on a green exit.
    println!(
        "certified {} — {}, grade {} ({}), bound to {}",
        signed.certificate.dataset_id,
        veridex_core::status_label(signed.certificate.status),
        signed.certificate.trust_score.grade.letter(),
        signed.certificate.trust_score.score,
        &signed.certificate.cdm_content_hash[..16]
    );
    // Per-criterion readiness, when a profile was evaluated — rendered by the shared helper the
    // `verify` side uses, so issuing and verifying report the criteria identically.
    if let Some(r) = &signed.certificate.readiness {
        print!("{}", veridex_core::render_readiness(r, "  "));
    }
    println!("wrote {out_path}");
    // The issuance log, when one was asked for. Written after the certificate, so the log never
    // claims an issuance whose document does not exist, and signed with the same issuer key — a
    // chain alone is only evidence against an attacker who cannot recompute it.
    if let Some(log_path) = &args.audit_log {
        let record = veridex_core::audit::Record {
            action: veridex_core::audit::Action::Issued,
            dataset_id: signed.certificate.dataset_id.clone(),
            cdm_hash: signed.certificate.cdm_content_hash.clone(),
            outcome: veridex_core::status_label(signed.certificate.status).to_string(),
            key_id: signed.public_key.clone(),
            certificate_hash: veridex_core::audit::document_hash(document.as_bytes()),
            timestamp: signed.certificate.issuance.timestamp.clone(),
        };
        match veridex_core::audit::append(std::path::Path::new(log_path), &record, Some(&keypair)) {
            Ok(entry) => println!(
                "logged issuance {} to {log_path} (head {})",
                entry.seq,
                &entry.entry_hash[..16]
            ),
            Err(e) => {
                // A failed log write is a tool error, not a warning: the point of the log is that it
                // is complete, and an issuance missing from it is the case it exists to rule out.
                eprintln!("veridex: cannot append to audit log {log_path}: {e}");
                return ExitCode::from(EXIT_TOOL_ERROR);
            }
        }
    }
    // The certificate is written either way -- a signed record of a failing dataset is exactly as
    // useful as one of a passing dataset, and refusing to issue it would hide the result rather
    // than report it. But the exit code is the part CI reads, and `20` is the documented code for
    // "fail". Returning SUCCESS over a failing verdict made `certify && publish` a green pipeline.
    // `certify` takes no `--fail-on`, so warnings stay warnings: exit `10`, not `20`.
    ExitCode::from(exit_code_for_status(out.verdict.status, false))
}

/// Resolve a `--key` argument to a trusted issuer public key. The argument is either a 64-char hex
/// key given inline, or a path to a file containing one. This is unambiguous: if the value is not
/// itself a 64-char hex string, it is treated as a file path — and a missing/unreadable file is a
/// clear tool error, never silently reinterpreted as a (bogus) key that would fail verification.
fn resolve_public_key(arg: &str) -> Result<String, String> {
    let trimmed = arg.trim();
    if is_hex_key(trimmed) {
        return Ok(trimmed.to_string());
    }
    match std::fs::read_to_string(arg) {
        Ok(s) => {
            let key = s.trim().to_string();
            if is_hex_key(&key) {
                Ok(key)
            } else {
                Err(format!(
                    "key file {arg} does not contain a 64-character hex public key"
                ))
            }
        }
        Err(e) => Err(format!("cannot read key {arg}: {e}")),
    }
}

/// A 64-character lowercase/uppercase hex string, i.e. an Ed25519 public key.
fn is_hex_key(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn cmd_verify(rest: &[String]) -> ExitCode {
    let args = match parse_args_or_exit(rest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    // No sampling: a certificate binds to the whole dataset's hash, so a sampled re-ingest would
    // hash to something else and read as a transplant, which is not what the user asked about.
    if let Err(code) = reject_flags_except("verify", &args) {
        return code;
    }
    if let Err(code) = reject_extra_positionals("verify", &args, "dataset path") {
        return code;
    }
    let Some(cert_path) = &args.certificate else {
        eprintln!("veridex: verify requires --certificate <cert.json>");
        return ExitCode::from(EXIT_TOOL_ERROR);
    };
    let cert_json = match std::fs::read_to_string(cert_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("veridex: cannot read {cert_path}: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    let signed: SignedCertificate = match serde_json::from_str(&cert_json) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("veridex: {cert_path} is not a valid certificate: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };

    // Bind to the presented dataset, if one was given.
    let presented_hash = if args.path.is_some() {
        match ingest(&args) {
            Ok(i) => Some(veridex_core::content_hash(&i.dataset).to_hex()),
            Err(code) => return code,
        }
    } else {
        None
    };

    // A signature only proves the certificate came from *some* key. Without a trusted issuer key,
    // anyone can mint a certificate that says whatever they like about a dataset they hold — and it
    // will verify, because it really is self-consistent and really is bound to that data. So a trust
    // decision is mandatory: name the issuer with `--key`, or say explicitly that you accept any.
    if args.key.is_none() && !args.allow_any_issuer {
        eprintln!(
            "veridex: verify needs a trusted issuer: pass --key <public-key|file>, or \
             --allow-any-issuer to check only that the certificate is internally consistent"
        );
        return ExitCode::from(EXIT_TOOL_ERROR);
    }

    // Optional trusted issuer key: a 64-char hex public key, or a path to a file containing one.
    let expected_issuer = match &args.key {
        Some(k) => match resolve_public_key(k) {
            Ok(key) => Some(key),
            Err(e) => {
                eprintln!("veridex: {e}");
                return ExitCode::from(EXIT_TOOL_ERROR);
            }
        },
        None => None,
    };

    let verification = verify(
        &signed,
        presented_hash.as_deref(),
        expected_issuer.as_deref(),
    );
    // Record the verification *and its outcome*, before deciding what to print. A log that held only
    // the verifications that succeeded would be a worse record than none: the question an auditor
    // asks is how many times a certificate failed to check out, and who kept trying.
    if let Some(log_path) = &args.audit_log {
        let outcome = match &verification {
            Ok(_) if presented_hash.is_some() => "verified".to_string(),
            Ok(_) => "verified (certificate only, no dataset presented)".to_string(),
            Err(e) => format!("failed: {e}"),
        };
        let record = veridex_core::audit::Record {
            action: veridex_core::audit::Action::Verified,
            dataset_id: signed.certificate.dataset_id.clone(),
            cdm_hash: signed.certificate.cdm_content_hash.clone(),
            outcome,
            // The key that was *trusted*, where one was named — not the certificate's own, which is
            // the thing being checked rather than the thing doing the checking.
            key_id: expected_issuer.clone().unwrap_or_default(),
            certificate_hash: veridex_core::audit::document_hash(cert_json.as_bytes()),
            // A verifier holds no signing key, so this entry is unsigned and the timestamp is the
            // verifying machine's. Both facts are visible in the entry rather than implied.
            timestamp: args.timestamp.clone().unwrap_or_else(issued_timestamp),
        };
        if let Err(e) = veridex_core::audit::append(std::path::Path::new(log_path), &record, None) {
            eprintln!("veridex: cannot append to audit log {log_path}: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    }
    match verification {
        Ok(v) => {
            // Everything printed here is covered by the signature that just verified, including the
            // readiness block — a tampered certificate never reaches this branch.
            let issuer_verified = expected_issuer.is_some();
            // Whether the transplant check actually ran. With no dataset path there is nothing to
            // compare the bound hash against, and saying so is the difference between confirming a
            // binding and echoing the certificate's claim about one.
            let dataset_checked = presented_hash.is_some();
            if args.json {
                println!(
                    "{}",
                    veridex_core::verified_json(&signed, &v, issuer_verified, dataset_checked)
                );
            } else {
                print!(
                    "{}",
                    veridex_core::render_verified(&signed, &v, issuer_verified, dataset_checked)
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            // A machine consumer asked for JSON; give it JSON on failure too, or it has nothing to
            // parse and must fall back to scraping stderr.
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({ "verified": false, "error": e.to_string() })
                );
            }
            eprintln!("✗ verification failed: {e}");
            ExitCode::from(EXIT_FAIL)
        }
    }
}

/// `veridex audit` — walk an issuance log and say whether it is intact.
///
/// Three outcomes, three exit codes, because a CI job needs to tell them apart: `0` the chain is
/// intact (and matches `--expect-head`, where one was given), `20` the chain is broken or the head
/// is not the one expected, `2` the file is not a Veridex audit log at all. The third is deliberately
/// not the second: "someone edited your log" and "you passed me the wrong file" are different
/// answers, and a pipeline that treats a typo as evidence of tampering will be ignored within a week.
fn cmd_audit(rest: &[String]) -> ExitCode {
    let args = match parse_args_or_exit(rest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    if let Err(code) = reject_flags_except("audit", &args) {
        return code;
    }
    if let Err(code) = reject_extra_positionals("audit", &args, "audit log path") {
        return code;
    }
    let Some(path) = &args.path else {
        eprintln!("veridex: audit requires an audit log path");
        return ExitCode::from(EXIT_TOOL_ERROR);
    };
    // Streamed, a line at a time: a log's length is not bounded — a long-lived issuance log is the
    // point of the thing — but the memory this gives it is, and the file comes from whoever handed
    // it over.
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("veridex: cannot read {path}: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    let report = match veridex_core::audit::verify_log_reader(std::io::BufReader::new(file)) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("veridex: {path}: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    // A pinned head is the only thing that catches a log shortened from the end, so a mismatch is a
    // failure even when every entry still in the file chains perfectly.
    let head_mismatch = veridex_core::audit::head_mismatch(&report, args.expect_head.as_deref());

    // What this log says about one certificate document, when the caller asked. Matched on the hash
    // of the bytes the issuer wrote: a log entry names a certificate by digest, so the question is
    // about a document rather than about a claim.
    let certificate = match &args.certificate {
        None => None,
        Some(path) => match std::fs::read(path) {
            Ok(bytes) => Some((
                path.clone(),
                veridex_core::audit::certificate_in_log(&report, &bytes),
            )),
            Err(e) => {
                eprintln!("veridex: cannot read {path}: {e}");
                return ExitCode::from(EXIT_TOOL_ERROR);
            }
        },
    };
    // A certificate the log does not record is a failure of the question the caller asked, even on
    // an intact chain: they wanted to know whether this document is in the issuer's own record.
    let unrecorded = matches!(
        certificate.as_ref().map(|(_, r)| r),
        Some(veridex_core::audit::CertificateRecord::Absent)
            | Some(veridex_core::audit::CertificateRecord::SameDatasetOnly { .. })
    );

    if args.json {
        let mut doc: serde_json::Value = serde_json::from_str(
            &veridex_core::audit::render_log_json(&report, args.expect_head.as_deref()),
        )
        .unwrap_or_else(|_| serde_json::json!({}));
        if let Some((_, record)) = &certificate {
            use veridex_core::audit::CertificateRecord::*;
            doc["certificate"] = match record {
                ThisDocument { seqs } => {
                    serde_json::json!({ "recorded": true, "entries": seqs })
                }
                SameDatasetOnly { seqs } => serde_json::json!({
                    "recorded": false,
                    "same_dataset_entries": seqs,
                }),
                Absent => serde_json::json!({ "recorded": false }),
            };
            doc["intact"] =
                serde_json::json!(report.intact() && head_mismatch.is_none() && !unrecorded);
        }
        println!("{doc}");
    } else {
        println!("Veridex audit log — {path}");
        println!(
            "  {} entr{} · {} signed · head {}",
            report.entries.len(),
            if report.entries.len() == 1 {
                "y"
            } else {
                "ies"
            },
            report.signed,
            &report.head[..report.head.len().min(16)]
        );
        for entry in &report.entries {
            println!(
                "  {:>4}  {:<8}  {}  {}  {}",
                entry.seq,
                entry.action.tag(),
                &entry.cdm_hash[..entry.cdm_hash.len().min(12)],
                entry.timestamp,
                entry.outcome
            );
        }
        if let Some((cert_path, record)) = &certificate {
            use veridex_core::audit::CertificateRecord::*;
            match record {
                ThisDocument { seqs } => println!(
                    "  ✓ {cert_path} is recorded in this log (entr{} {})",
                    if seqs.len() == 1 { "y" } else { "ies" },
                    seqs.iter()
                        .map(u64::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                // The distinction worth having: a log that records *an* issuance for this dataset is
                // not a log that records *this document*. Either the certificate was re-issued over
                // the same bytes, or the file has been re-serialized since it was logged — and
                // neither is the same as "the issuer's own record names this document".
                SameDatasetOnly { seqs } => println!(
                    "  ✗ {cert_path} is not recorded in this log, which does hold {} entr{} for \
                     the same dataset ({}) — a certificate re-issued over the same bytes, or this \
                     file re-serialized since it was logged",
                    seqs.len(),
                    if seqs.len() == 1 { "y" } else { "ies" },
                    seqs.iter()
                        .map(u64::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                Absent => println!(
                    "  ✗ {cert_path} is not recorded in this log, and neither is any certificate \
                     for its dataset"
                ),
            }
        }
        match (&report.broken, head_mismatch) {
            (Some(b), _) => println!("  ✗ chain broken: {b}"),
            (None, Some(expected)) => println!(
                "  ✗ head is {} but {} was expected: entries were dropped from the end, or this is \
                 not the log you pinned",
                &report.head[..report.head.len().min(16)],
                &expected[..expected.len().min(16)]
            ),
            (None, None) => {
                println!("  ✓ chain intact");
                // Said every time, because it is the limit a reader will otherwise assume away.
                println!(
                    "  Note: a chain proves no past entry was altered. It cannot prove none was \
                     dropped from the end — pin this head (`--expect-head`) or publish it."
                );
            }
        }
    }
    if report.intact() && head_mismatch.is_none() && !unrecorded {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(EXIT_FAIL)
    }
}

/// `veridex explain <CODE|check-id>` — what one string in a report means.
///
/// A CI log shows a code and nothing else (`TEMPORAL.CLOCK_SKEW  episode 0`), and the reader's next
/// question is which check raised it and whether it is a measurement or an abstention — "I could not
/// measure" and "I measured and it is sound" produce the same silence everywhere else.
/// `veridex checks` answers that by printing the whole catalog; this answers it for one string, which
/// is the form the question actually arrives in.
///
/// Exits 0 when the string is a code or a check id, and 2 when it is neither — a gate that greps a
/// log for codes it does not know should fail rather than report nothing.
fn cmd_explain(rest: &[String]) -> ExitCode {
    let args = match parse_args_or_exit(rest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    if let Err(code) = reject_flags_except("explain", &args) {
        return code;
    }
    if let Err(code) = reject_extra_positionals("explain", &args, "finding code or check id") {
        return code;
    }
    let Some(query) = &args.path else {
        eprintln!("veridex: explain takes a finding code or a check id, e.g. `veridex explain TEMPORAL.CLOCK_SKEW`");
        return ExitCode::from(EXIT_TOOL_ERROR);
    };
    let engine = match veridex_core::checks::default_engine() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    let explained = veridex_core::explain(&engine.catalog(), query);
    if args.json {
        println!("{}", veridex_core::render_explain_json(&explained));
    } else {
        print!("{}", veridex_core::render_explain(&explained));
    }
    match explained {
        veridex_core::Explained::Unknown { .. } => ExitCode::from(EXIT_TOOL_ERROR),
        _ => ExitCode::SUCCESS,
    }
}

/// `veridex registry <publish|lookup|revoke|badge> --registry <dir>` — a static registry, which is
/// a directory.
///
/// A certificate verifies offline and always will. What offline verification cannot answer is the
/// question a *consumer* has when handed a dataset and no document: has anyone certified these
/// bytes, and is that certificate still the issuer's current word on them? Those are lookups, and
/// this is the smallest thing to look in: `index.json` plus one file per content hash, publishable
/// by copying the directory to any static host.
///
/// Exit codes are a gate's: **0** published, or found and current; **20** found but superseded or
/// revoked — a true statement about the bytes and not the issuer's current word, which a release
/// gate should not wave through; **2** nothing published for it, or the path is not a registry.
fn cmd_registry(rest: &[String]) -> ExitCode {
    let args = match parse_args_or_exit(rest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    if let Err(code) = reject_flags_except("registry", &args) {
        return code;
    }
    let Some(registry) = args.registry.as_deref().map(std::path::Path::new) else {
        eprintln!("veridex: registry requires --registry <dir>");
        return ExitCode::from(EXIT_TOOL_ERROR);
    };
    let Some(action) = args.positionals.first().map(String::as_str) else {
        eprintln!("veridex: registry takes an action: publish, lookup, revoke or badge");
        return ExitCode::from(EXIT_TOOL_ERROR);
    };
    // The second positional is the action's argument: a content hash or a dataset id for `lookup`
    // and `revoke`, nothing for `publish` (which reads `--certificate`).
    let target = args.positionals.get(1).cloned();

    /// Read the certificate `--certificate` names, or say why not.
    fn certificate_of(args: &Args) -> Result<veridex_core::SignedCertificate, ExitCode> {
        let Some(path) = &args.certificate else {
            eprintln!("veridex: registry publish requires --certificate <cert.json>");
            return Err(ExitCode::from(EXIT_TOOL_ERROR));
        };
        let text = std::fs::read_to_string(path).map_err(|e| {
            eprintln!("veridex: cannot read {path}: {e}");
            ExitCode::from(EXIT_TOOL_ERROR)
        })?;
        serde_json::from_str(&text).map_err(|e| {
            eprintln!("veridex: {path} is not a valid certificate: {e}");
            ExitCode::from(EXIT_TOOL_ERROR)
        })
    }

    /// Find one record by content hash, or — when the argument is not a hash — by dataset id,
    /// reporting the most recent certificate for that name.
    fn find(
        registry: &std::path::Path,
        target: &str,
    ) -> Result<veridex_core::registry::Record, ExitCode> {
        use veridex_core::registry::RegistryError;
        match veridex_core::registry::lookup_by_hash(registry, target) {
            Ok(record) => Ok(record),
            // A target that is not a hash at all is a dataset name, which is the other thing this
            // command accepts — so both "no record under that hash" and "that is not a hash" fall
            // through to the lookup by name rather than ending the command.
            Err(RegistryError::NotFound(_) | RegistryError::NotAContentHash(_)) => {
                match veridex_core::registry::lookup_by_dataset(registry, target) {
                    // Newest first, so the first is the current word on that name.
                    Ok(records) => Ok(records.into_iter().next().expect("non-empty")),
                    Err(e) => {
                        eprintln!("veridex: {e}");
                        Err(ExitCode::from(EXIT_TOOL_ERROR))
                    }
                }
            }
            Err(e) => {
                eprintln!("veridex: {e}");
                Err(ExitCode::from(EXIT_TOOL_ERROR))
            }
        }
    }

    match action {
        "publish" => {
            let signed = match certificate_of(&args) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let at = args.timestamp.clone().unwrap_or_else(issued_timestamp);
            match veridex_core::registry::publish(registry, &signed, &at) {
                Ok(record) => {
                    if args.json {
                        println!("{}", veridex_core::registry::render_record_json(&record));
                    } else {
                        println!(
                            "published {} — grade {} ({}), bound to {}",
                            record.dataset_id,
                            record.certificate.certificate.trust_score.grade.letter(),
                            record.certificate.certificate.trust_score.score,
                            &record.cdm_content_hash[..16]
                        );
                        println!(
                            "  {}/{}/{}.json",
                            registry.display(),
                            veridex_core::registry::BY_HASH_DIR,
                            record.cdm_content_hash
                        );
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("veridex: {e}");
                    ExitCode::from(EXIT_TOOL_ERROR)
                }
            }
        }
        "lookup" => {
            let Some(target) = target else {
                eprintln!("veridex: registry lookup takes a content hash or a dataset id");
                return ExitCode::from(EXIT_TOOL_ERROR);
            };
            let record = match find(registry, &target) {
                Ok(r) => r,
                Err(code) => return code,
            };
            if args.json {
                println!("{}", veridex_core::registry::render_record_json(&record));
            } else {
                print!("{}", veridex_core::registry::render_record(&record));
            }
            // A superseded or revoked certificate is found, and is not the issuer's current word.
            if record.status.is_current() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(EXIT_FAIL)
            }
        }
        "revoke" => {
            let Some(target) = target else {
                eprintln!("veridex: registry revoke takes the content hash to withdraw");
                return ExitCode::from(EXIT_TOOL_ERROR);
            };
            let at = args.timestamp.clone().unwrap_or_else(issued_timestamp);
            let reason = args.reason.clone().unwrap_or_default();
            match veridex_core::registry::revoke(registry, &target, &reason, &at) {
                Ok(record) => {
                    if args.json {
                        println!("{}", veridex_core::registry::render_record_json(&record));
                    } else {
                        print!("{}", veridex_core::registry::render_record(&record));
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("veridex: {e}");
                    ExitCode::from(EXIT_TOOL_ERROR)
                }
            }
        }
        "badge" => {
            let Some(target) = target else {
                eprintln!("veridex: registry badge takes a content hash or a dataset id");
                return ExitCode::from(EXIT_TOOL_ERROR);
            };
            let record = match find(registry, &target) {
                Ok(r) => r,
                Err(code) => return code,
            };
            let svg = veridex_core::registry::badge(&record);
            match &args.out {
                Some(path) => {
                    if let Err(e) = std::fs::write(path, &svg) {
                        eprintln!("veridex: cannot write {path}: {e}");
                        return ExitCode::from(EXIT_TOOL_ERROR);
                    }
                    println!("wrote {path}");
                }
                None => println!("{svg}"),
            }
            if record.status.is_current() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(EXIT_FAIL)
            }
        }
        other => {
            eprintln!(
                "veridex: unknown registry action `{other}` (publish, lookup, revoke or badge)"
            );
            ExitCode::from(EXIT_TOOL_ERROR)
        }
    }
}

/// Write a secret key file. On Unix the file is created `0600` (owner-only) so another local user
/// on a shared host or CI runner cannot read the issuer's private signing key and forge certificates.
#[cfg(unix)]
fn write_secret_key(path: &str, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // `mode` only applies at creation, so a `--force` overwrite of a pre-existing world-readable
    // file would otherwise write a fresh secret seed into it and leave it readable.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    f.write_all(contents.as_bytes())
}

/// Non-Unix fallback: the `0600` permission bit has no portable equivalent, so write normally.
#[cfg(not(unix))]
fn write_secret_key(path: &str, contents: &str) -> std::io::Result<()> {
    std::fs::write(path, contents)
}

/// `veridex label` — render a signed certificate as a Markdown trust label.
///
/// A certificate is a document a machine verifies; a label is the same facts in the form a person
/// meets them, in a dataset card or a README. That is how a certificate actually travels, so the
/// label is rendered from the signed certificate alone — no re-run, no dataset — and it cannot
/// describe a verdict other than the one that was signed.
///
/// The signature is checked first. Rendering a label from a certificate that does not verify would
/// produce exactly the artifact an attacker wants: a paste-ready grade with no provenance. And, as
/// with `verify`, a trust decision about the *issuer* is mandatory rather than defaulted — a valid
/// signature only proves the document is self-consistent, and anyone can mint one about data they
/// hold. Without `--key`, the label itself carries the caveat, because the caveat has to survive
/// being pasted somewhere else.
fn cmd_label(rest: &[String]) -> ExitCode {
    let args = match parse_args_or_exit(rest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    // `label` reads a certificate, not a dataset: nothing about ingestion or scoring applies.
    if let Err(code) = reject_flags_except("label", &args) {
        return code;
    }
    if !args.positionals.is_empty() {
        eprintln!(
            "veridex: label takes no dataset path (got {}) — it renders the certificate given by \
             --certificate",
            args.positionals.join(", ")
        );
        return ExitCode::from(EXIT_TOOL_ERROR);
    }
    let Some(cert_path) = &args.certificate else {
        eprintln!("veridex: label requires --certificate <cert.json>");
        return ExitCode::from(EXIT_TOOL_ERROR);
    };
    let cert_json = match std::fs::read_to_string(cert_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("veridex: cannot read {cert_path}: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    let signed: SignedCertificate = match serde_json::from_str(&cert_json) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("veridex: {cert_path} is not a valid certificate: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    if args.key.is_none() && !args.allow_any_issuer {
        eprintln!(
            "veridex: label needs a trusted issuer: pass --key <public-key|file>, or \
             --allow-any-issuer to render a label that says on its face that the issuer is unverified"
        );
        return ExitCode::from(EXIT_TOOL_ERROR);
    }
    let expected_issuer = match &args.key {
        Some(k) => match resolve_public_key(k) {
            Ok(key) => Some(key),
            Err(e) => {
                eprintln!("veridex: {e}");
                return ExitCode::from(EXIT_TOOL_ERROR);
            }
        },
        None => None,
    };

    // The dataset is not presented here, so this verifies the signature and the issuer, not the
    // binding to data. The label says as much: it prints the bound content hash for the reader to
    // compare, and points at `veridex verify` for the comparison itself.
    if let Err(e) = verify(&signed, None, expected_issuer.as_deref()) {
        eprintln!("✗ refusing to label an unverified certificate: {e}");
        return ExitCode::from(EXIT_FAIL);
    }
    let label = veridex_core::render_label(&signed, expected_issuer.is_some());
    match &args.out {
        None => print!("{label}"),
        Some(path) => {
            if let Err(e) = std::fs::write(path, &label) {
                eprintln!("veridex: cannot write {path}: {e}");
                return ExitCode::from(EXIT_TOOL_ERROR);
            }
            println!("wrote {path}");
        }
    }
    ExitCode::SUCCESS
}

/// Ingest a dataset with the registry, mapping the error to the tool-error exit code.
fn ingest_with(
    registry: &veridex_core::AdapterRegistry,
    source: &Source,
    format: Option<&str>,
    options: &IngestOptions,
) -> Result<veridex_core::Ingested, ExitCode> {
    let result = match format {
        Some(f) => registry.ingest_as(f, source, options),
        None => registry.ingest(source, options),
    };
    result.map_err(|e| report_ingest_error(registry, source, &e))
}

/// The attestation document's own timestamp, for the certificate's record of it.
fn attestation_timestamp(path: Option<&str>) -> String {
    path.and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|text| serde_json::from_str::<veridex_core::SignedAttestation>(&text).ok())
        .map(|signed| signed.attestation.timestamp)
        .unwrap_or_default()
}

/// Load and verify a producer attestation, returning the document and the key it verified against.
fn load_attestation(
    path: &str,
    dataset: &veridex_core::cdm::Dataset,
) -> Result<(veridex_core::SignedAttestation, String), ExitCode> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        eprintln!("veridex: cannot read {path}: {e}");
        ExitCode::from(EXIT_TOOL_ERROR)
    })?;
    let signed: veridex_core::SignedAttestation = serde_json::from_str(&text).map_err(|e| {
        eprintln!("veridex: {path} is not a valid attestation: {e}");
        ExitCode::from(EXIT_TOOL_ERROR)
    })?;
    let hash = veridex_core::content_hash(dataset).to_hex();
    let key = veridex_core::verify_attestation(&signed, &hash, None).map_err(|e| {
        eprintln!("✗ refusing to apply an attestation that does not check out: {e}");
        ExitCode::from(EXIT_FAIL)
    })?;
    Ok((signed, key))
}

/// Load and verify a producer attestation against the dataset it claims to describe.
///
/// Verification happens here, in the front end, because only the caller knows which producer key it
/// trusts. The core is handed the *result* — never the decision — and an attestation that does not
/// verify, or that is bound to other data, applies to nothing.
fn applied_attestation(
    path: &str,
    dataset: &veridex_core::cdm::Dataset,
) -> Result<veridex_core::AppliedAttestation, ExitCode> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        eprintln!("veridex: cannot read {path}: {e}");
        ExitCode::from(EXIT_TOOL_ERROR)
    })?;
    let signed: veridex_core::SignedAttestation = serde_json::from_str(&text).map_err(|e| {
        eprintln!("veridex: {path} is not a valid attestation: {e}");
        ExitCode::from(EXIT_TOOL_ERROR)
    })?;
    let hash = veridex_core::content_hash(dataset).to_hex();
    let producer_key = veridex_core::verify_attestation(&signed, &hash, None).map_err(|e| {
        eprintln!("✗ refusing to apply an attestation that does not check out: {e}");
        ExitCode::from(EXIT_FAIL)
    })?;
    let conflicts = veridex_core::conflicts(dataset, &signed.attestation)
        .into_iter()
        .map(|c| {
            format!(
                "{}: recorded `{}` → attested `{}`",
                c.key, c.recorded, c.attested
            )
        })
        .collect();
    Ok(veridex_core::AppliedAttestation {
        producer_key,
        keys: signed
            .attestation
            .elements
            .iter()
            .map(|e| e.key.clone())
            .collect(),
        conflicts,
    })
}

/// Read a producer/issuer secret key file into a keypair.
///
/// Wrapped on read: the key file's plaintext otherwise lives to the end of the calling function and
/// is then dropped un-scrubbed into a freed heap allocation.
fn read_secret_key(path: &str) -> Result<SigningKeypair, ExitCode> {
    let secret = std::fs::read_to_string(path)
        .map(veridex_core::Zeroizing::new)
        .map_err(|e| {
            eprintln!("veridex: cannot read key {path}: {e}");
            ExitCode::from(EXIT_TOOL_ERROR)
        })?;
    SigningKeypair::from_secret_hex(&secret).ok_or_else(|| {
        eprintln!("veridex: {path} is not a valid 32-byte hex secret key");
        ExitCode::from(EXIT_TOOL_ERROR)
    })
}

/// `veridex attest` — sign provenance the producer can vouch for, bound to this dataset.
///
/// Most of what provenance means is not in the file: who operated the robot, which calibration was
/// in force, what upstream a merge drew from. Veridex will not infer any of it, so before this
/// command the only way to raise provenance coverage was to change the recording format — and the
/// checks' own remedy told users to "attest this element", which named nothing that existed.
///
/// The document it writes is signed with the **producer's** key, which is not the certificate
/// issuer's, and is bound to the dataset's CDM content hash so it cannot be moved to other data.
/// Applying it (`check --attestation`, `certify --attestation`) raises provenance coverage and says
/// in the verdict that a signature, not the data, is why.
fn cmd_attest(rest: &[String]) -> ExitCode {
    let args = match parse_args_or_exit(rest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    if let Err(code) = reject_flags_except("attest", &args) {
        return code;
    }
    if let Err(code) = reject_extra_positionals("attest", &args, "dataset path") {
        return code;
    }
    let Some(key_path) = &args.key else {
        eprintln!("veridex: attest requires --key <producer-secret-key-file>");
        return ExitCode::from(EXIT_TOOL_ERROR);
    };
    if args.set.is_empty() {
        eprintln!(
            "veridex: attest requires at least one --set <key>=<value> (expected keys: {})",
            veridex_core::certificate::EXPECTED_PROVENANCE_KEYS.join(", ")
        );
        return ExitCode::from(EXIT_TOOL_ERROR);
    }
    // Parse the assertions before reading anything: a typo should not cost an ingest.
    let mut elements: Vec<(String, String)> = Vec::new();
    for pair in &args.set {
        let Some((key, value)) = pair.split_once('=') else {
            eprintln!("veridex: `--set {pair}` is not a `key=value` pair");
            return ExitCode::from(EXIT_TOOL_ERROR);
        };
        let (key, value) = (key.trim(), value.trim());
        if key.is_empty() || value.is_empty() {
            eprintln!("veridex: `--set {pair}` has an empty key or value");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
        // A key outside the expected set would be signed and then counted by nothing, which is a
        // signature the producer gets no benefit from and a reader cannot interpret.
        if !veridex_core::certificate::EXPECTED_PROVENANCE_KEYS.contains(&key) {
            eprintln!(
                "veridex: `{key}` is not a provenance element Veridex scores (expected: {})",
                veridex_core::certificate::EXPECTED_PROVENANCE_KEYS.join(", ")
            );
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
        elements.push((key.to_string(), value.to_string()));
    }

    let keypair = match read_secret_key(key_path) {
        Ok(k) => k,
        Err(code) => return code,
    };
    // The attestation binds to the dataset as it is now, so the dataset has to be read.
    let ingested = match ingest(&args) {
        Ok(mut i) => {
            i.dataset.canonicalize_order();
            i
        }
        Err(code) => return code,
    };
    let hash = veridex_core::content_hash(&ingested.dataset).to_hex();
    let timestamp = args.timestamp.clone().unwrap_or_else(issued_timestamp);
    let attestation = match veridex_core::Attestation::build(
        ingested.dataset.id.clone(),
        hash,
        elements,
        timestamp,
    ) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    // Say what the dataset already records for these keys, rather than letting a producer sign over
    // it without noticing: the run that applies this will report the disagreement either way.
    for conflict in veridex_core::conflicts(&ingested.dataset, &attestation) {
        eprintln!(
            "veridex: note — the dataset records `{}` as `{}`, and this attestation says `{}`; a \
             run applying it will report the conflict",
            conflict.key, conflict.recorded, conflict.attested
        );
    }
    let signed = veridex_core::sign_attestation(attestation, &keypair);
    let document = serde_json::to_string_pretty(&signed).expect("attestation serializes");
    let out_path = args
        .out
        .clone()
        .unwrap_or_else(|| format!("{}.attestation.json", ingested.dataset.id));
    if let Err(e) = std::fs::write(&out_path, format!("{document}\n")) {
        eprintln!("veridex: cannot write {out_path}: {e}");
        return ExitCode::from(EXIT_TOOL_ERROR);
    }
    println!("wrote {out_path}");
    println!(
        "  signed by {} over {} element(s), bound to {}",
        signed.public_key,
        signed.attestation.elements.len(),
        signed.attestation.cdm_content_hash
    );
    // An attestation nobody applies is an inert file. It is not read from beside the dataset — it is
    // passed in, deliberately, so that raising provenance coverage on the strength of a key is
    // always an explicit act — and nothing said which flag does that.
    println!("  apply it: veridex check <dataset> --attestation {out_path}");
    ExitCode::SUCCESS
}

fn cmd_keygen(rest: &[String]) -> ExitCode {
    let args = match parse_args_or_exit(rest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    // `keygen` touches no dataset; only the overwrite guard applies.
    if let Err(code) = reject_flags_except("keygen", &args) {
        return code;
    }
    if let Err(code) = reject_extra_positionals("keygen", &args, "output path") {
        return code;
    }
    let Some(path) = &args.path else {
        eprintln!("veridex: keygen requires an output path, e.g. `veridex keygen issuer`");
        return ExitCode::from(EXIT_TOOL_ERROR);
    };
    let pub_path = format!("{path}.pub");
    // Never silently clobber an existing signing key: overwriting a secret key is unrecoverable and
    // invalidates every certificate it issued. Require --force to replace an existing key.
    if !args.force {
        for existing in [path.as_str(), pub_path.as_str()] {
            if std::path::Path::new(existing).exists() {
                eprintln!(
                    "veridex: {existing} already exists; refusing to overwrite a key. \
                     Choose another path or pass --force."
                );
                return ExitCode::from(EXIT_TOOL_ERROR);
            }
        }
    }
    let keypair = SigningKeypair::generate();
    // The line handed to the writer is itself scrubbed on drop, so the plaintext key does not
    // outlive the write in a freed heap allocation.
    let secret_line = veridex_core::Zeroizing::new(format!("{}\n", *keypair.secret_hex()));
    if let Err(e) = write_secret_key(path, &secret_line) {
        eprintln!("veridex: cannot write {path}: {e}");
        return ExitCode::from(EXIT_TOOL_ERROR);
    }
    if let Err(e) = std::fs::write(&pub_path, format!("{}\n", keypair.public_hex())) {
        eprintln!("veridex: cannot write {pub_path}: {e}");
        return ExitCode::from(EXIT_TOOL_ERROR);
    }
    println!("wrote secret key: {path}");
    println!("wrote public key: {pub_path}");
    println!("issuer key id:    {}", keypair.public_hex());
    ExitCode::SUCCESS
}

fn cmd_provenance(rest: &[String]) -> ExitCode {
    let args = match parse_args_or_exit(rest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    // No sampling: emitted provenance describes a dataset, and from a sample it would describe a
    // subset while carrying the dataset's name.
    if let Err(code) = reject_flags_except("provenance", &args) {
        return code;
    }
    if let Err(code) = reject_extra_positionals("provenance", &args, "dataset path") {
        return code;
    }
    let mut ingested = match ingest(&args) {
        Ok(i) => i,
        Err(code) => return code,
    };
    // Canonicalize before rendering: the content hash treats these collections as sets, so two
    // ingests that hash identically must also render identically.
    ingested.dataset.canonicalize_order();
    let d = &ingested.dataset;

    // Attested provenance belongs in an emit: a Croissant document that omitted it would describe
    // less than the run did. It is verified first, and the document names the key that signed it.
    let (attested, producer_key) = match &args.attestation {
        None => (Vec::new(), String::new()),
        Some(path) => match load_attestation(path, d) {
            Ok((signed, key)) => (signed.attestation.elements, key),
            Err(code) => return code,
        },
    };

    let emit = args.emit.as_deref().unwrap_or("croissant");
    let json = match veridex_core::render_provenance_attested(d, emit, &attested, &producer_key) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    match &args.out {
        Some(path) => {
            if let Err(e) = std::fs::write(path, &json) {
                eprintln!("veridex: cannot write {path}: {e}");
                return ExitCode::from(EXIT_TOOL_ERROR);
            }
            println!("wrote {emit} to {path}");
        }
        None => println!("{json}"),
    }
    ExitCode::SUCCESS
}

/// A diff is a regression when the new report introduced any finding or its trust score dropped.
fn is_regression(diff: &veridex_core::ReportDiff) -> bool {
    // A coverage change is a regression on its own, whichever direction the numbers moved.
    // Substituting a metadata-only or sampled report for a full one silences most of the catalog,
    // so the diff reads as findings *resolved* and a trust score that went up — a gate that passes
    // precisely because the new run stopped looking.
    // A check that crashed in the new run is a regression even though it introduces no finding and
    // *raises* the score: an errored check costs 10 points where the error finding it suppressed
    // cost 15, so the gate saw the vanished finding as resolved and the score as improved.
    // One redacted report and one not is the same kind of mismatch: every identifier-bearing
    // finding differs textually, so the comparison is between documents rather than runs.
    // And two reports about different datasets are not a weaker comparison, they are not a
    // comparison: a gate whose baseline artifact path is wrong otherwise passes on a confident
    // score movement between unrelated runs.
    // And a diff across two Veridex versions is a comparison of catalogs, not of data: a release
    // that adds a check produces `introduced` findings on a dataset that did not change by a byte.
    // The gate still fails — silently passing a comparison that cannot be made is the worse error,
    // and re-baselining after an upgrade is a deliberate act — but the message names the tool as
    // the cause rather than leaving a reader to audit sound data.
    diff.dataset_differs()
        || diff.coverage_differs()
        || diff.redaction_differs()
        || diff.version_differs()
        || !diff.introduced.is_empty()
        || !diff.newly_errored().is_empty()
        || diff.score_delta().is_some_and(|d| d < 0)
}

/// How often `veridex watch` looks for a change when `--interval` is not given.
const DEFAULT_WATCH_INTERVAL_SECS: f64 = 2.0;

/// The schema tag on each line of `veridex watch --json`.
const WATCH_SCHEMA_VERSION: &str = "veridex.watch/1";

/// `veridex watch` — re-validate a dataset while it is being recorded, read-only.
///
/// The loop is: fingerprint the dataset on disk ([`veridex_core::watch::fingerprint`] — metadata
/// only, no file is opened), and when it moves, run the same `check` pipeline again and report what
/// *changed* rather than reprinting the whole report. The first pass prints the full report, because
/// there is nothing yet to compare it against.
///
/// Two things a recording dataset does that a finished one does not, both handled here:
///
/// - **It is unreadable part of the time.** A half-written shard, a manifest being rewritten, a log
///   whose index is not yet flushed — every one of these is a normal moment in a recording, so an
///   ingest error prints and the watch continues. Aborting would mean `watch` exits within seconds
///   of a real recording starting.
/// - **It never ends on its own.** The loop runs until interrupted; `--iterations <n>` bounds it to
///   `n` polling ticks, which is what makes it scriptable (and testable) rather than only interactive.
///
/// The exit code is the last completed validation's, under the same `--fail-on` threshold as
/// `check`, so a bounded watch is a CI gate. A watch that never managed one validation is a tool
/// error, not a pass.
fn cmd_watch(rest: &[String]) -> ExitCode {
    use std::io::Write as _;

    let args = match parse_args_or_exit(rest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    // `watch` ingests and reports; it does not sign, emit, sample, or gate on a score. Sampling is
    // excluded deliberately: the point of a watch is the data arriving now, which is exactly what a
    // sample of the first N episodes does not look at.
    if let Err(code) = reject_flags_except("watch", &args) {
        return code;
    }
    if let Err(code) = reject_extra_positionals("watch", &args, "dataset path") {
        return code;
    }
    let Some(path) = &args.path else {
        eprintln!("veridex: missing dataset path");
        return ExitCode::from(EXIT_TOOL_ERROR);
    };

    // Same up-front validation as `check`: a `--fail-on warn` typo must not quietly relax the gate.
    if let Some(v) = args.fail_on.as_deref() {
        if v != "error" && v != "warning" {
            eprintln!("veridex: invalid --fail-on `{v}` (expected `error` or `warning`)");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    }
    let interval = match args.interval.as_deref() {
        None => DEFAULT_WATCH_INTERVAL_SECS,
        Some(v) => match v.parse::<f64>() {
            Ok(secs) if secs.is_finite() && secs >= 0.0 => secs,
            _ => {
                eprintln!("veridex: invalid --interval `{v}` (expected seconds, e.g. 2 or 0.5)");
                return ExitCode::from(EXIT_TOOL_ERROR);
            }
        },
    };
    let max_ticks = match args.iterations.as_deref() {
        None => None,
        Some(v) => match v.parse::<u64>() {
            Ok(n) if n > 0 => Some(n),
            _ => {
                eprintln!("veridex: invalid --iterations `{v}` (expected a positive integer)");
                return ExitCode::from(EXIT_TOOL_ERROR);
            }
        },
    };

    let config = match load_config(args.config.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    let engine = match veridex_core::checks::default_engine() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    if let Err(e) = config.validate_check_ids(engine.check_ids()) {
        eprintln!("veridex: {e}");
        return ExitCode::from(EXIT_TOOL_ERROR);
    }
    let ingest_opts = match ingest_options(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("veridex: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    };
    let run_config = config.to_run_config();
    let registry = veridex_core::default_registry();
    // `watch` re-validates a dataset *as it is written*, by fingerprinting its files between ticks.
    // There is nothing to fingerprint on a remote repository, and no half-written shard to wait for,
    // so it is refused here rather than after the "Watching …" banner has already been printed.
    if matches!(source_for(path), Source::Remote(_)) {
        eprintln!(
            "veridex: watch works on a dataset being written to this filesystem; `{path}` is \
             remote. Check it once from its manifest with `veridex check {path} --metadata-only`, \
             or watch the local directory it is being recorded into."
        );
        return ExitCode::from(EXIT_TOOL_ERROR);
    }
    let source = Source::Local(PathBuf::from(path));
    let watched = std::path::Path::new(path);

    if !args.json {
        println!("Watching {path} — polling every {interval}s. Nothing is written to the dataset.");
    }

    let mut previous: Option<serde_json::Value> = None;
    let mut last_fingerprint: Option<String> = None;
    let mut last_status: Option<Status> = None;
    let mut tick: u64 = 0;
    loop {
        tick += 1;
        let current = match veridex_core::watch::fingerprint(watched) {
            Ok(f) => Some(f),
            Err(e) => {
                // The path can legitimately vanish mid-watch (a recorder rotating a directory).
                // Say so and keep watching; the next tick may find it back.
                eprintln!("veridex: cannot read {path}: {e}");
                None
            }
        };
        let changed = current.is_some() && current != last_fingerprint;
        if changed {
            last_fingerprint = current;
            match veridex_core::run_check_with(
                &registry,
                &source,
                args.format.as_deref(),
                &ingest_opts,
                &run_config,
            ) {
                Err(e) => {
                    eprintln!("veridex: {e} — still watching");
                }
                Ok(out) => {
                    last_status = Some(out.verdict.status);
                    let report: serde_json::Value = serde_json::from_str(
                        &veridex_core::render_json(&out.verdict, Some(out.trust.clone())),
                    )
                    .expect("the report renderer emits JSON");
                    if args.json {
                        // One JSON object per line (JSONL): a stream has no single closing bracket,
                        // so a consumer can read it incrementally as the recording proceeds.
                        let changes = previous.as_ref().map(|old| {
                            serde_json::from_str::<serde_json::Value>(
                                &veridex_core::render_diff_json(old, &report),
                            )
                            .expect("the diff renderer emits JSON")
                        });
                        let doc = serde_json::json!({
                            "schema": WATCH_SCHEMA_VERSION,
                            "tick": tick,
                            "report": report,
                            "changes": changes,
                        });
                        println!(
                            "{}",
                            serde_json::to_string(&doc).expect("watch doc serializes")
                        );
                    } else if let Some(old) = &previous {
                        let diff = veridex_core::diff_reports(old, &report);
                        print!("\n[tick {tick}] {}", veridex_core::render_diff(&diff));
                    } else {
                        print!(
                            "\n{}",
                            veridex_core::render_terminal_with(
                                &out.verdict,
                                Some(out.trust),
                                10,
                                if args.full {
                                    veridex_core::FindingDetail::Full
                                } else {
                                    veridex_core::FindingDetail::Compact
                                },
                            )
                        );
                    }
                    previous = Some(report);
                }
            }
            // A watch is read as it runs, and stdout is block-buffered when it is a pipe.
            let _ = std::io::stdout().flush();
        }
        // `>=`, so `--iterations n` runs exactly n ticks. A mutation sweep flagged it and no test
        // can pin it: later ticks over an unchanged dataset print nothing at all — the diff is
        // printed only when the fingerprint moves — so running one tick too many is invisible in
        // the output, and a test cannot change the dataset between ticks of a subprocess
        // deterministically. What the off-by-one would cost is one extra full re-ingest of a
        // growing recording, which is the thing the tick count exists to bound.
        if max_ticks.is_some_and(|n| tick >= n) {
            break;
        }
        if interval > 0.0 {
            std::thread::sleep(std::time::Duration::from_secs_f64(interval));
        }
    }

    let fail_on_warning = match args.fail_on.as_deref() {
        Some("warning") => true,
        Some(_) => false,
        None => config.fail_on == veridex_core::FailOn::Warning,
    };
    match last_status {
        Some(status) => ExitCode::from(exit_code_for_status(status, fail_on_warning)),
        // No verdict was ever produced, so there is no status to report. Exiting 0 here would tell
        // a CI job the dataset passed when nothing was ever validated.
        None => {
            eprintln!("veridex: watch completed no validation of {path}");
            ExitCode::from(EXIT_TOOL_ERROR)
        }
    }
}

fn cmd_diff(rest: &[String]) -> ExitCode {
    // Parse through the shared validator like every other command. Scanning the raw argv for known
    // flags meant an unknown one was silently dropped, so `--fail-on-regresion` (one letter short)
    // disabled the CI gate and still exited 0.
    let args = match parse_args_or_exit(rest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    // `diff` reads two reports, not a dataset: nothing about ingestion, scoring, or signing applies.
    if let Err(code) = reject_flags_except("diff", &args) {
        return code;
    }
    let json_out = args.json;
    let fail_on_regression = args.fail_on_regression;
    let paths: Vec<&String> = args.positionals.iter().collect();
    let [old_path, new_path] = paths.as_slice() else {
        eprintln!("veridex: diff requires two report files: veridex diff <old.json> <new.json>");
        return ExitCode::from(EXIT_TOOL_ERROR);
    };

    let parse = |p: &str| -> Result<serde_json::Value, ExitCode> {
        // Every other command takes a dataset path, so handing `diff` one is the obvious mistake —
        // and `cannot read <path>: Is a directory` is true without saying what was wanted instead.
        // The reports the reader needs are two commands away.
        if std::path::Path::new(p).is_dir() {
            eprintln!(
                "veridex: {p} is a dataset directory, and `diff` compares two check *reports* \
                 rather than two datasets"
            );
            eprintln!(
                "       produce them first: `veridex check {p} --json > before.json`, then \
                 `veridex diff before.json after.json`"
            );
            return Err(ExitCode::from(EXIT_TOOL_ERROR));
        }
        let bytes = std::fs::read(p).map_err(|e| {
            eprintln!("veridex: cannot read {p}: {e}");
            ExitCode::from(EXIT_TOOL_ERROR)
        })?;
        serde_json::from_slice(&bytes).map_err(|e| {
            eprintln!("veridex: {p} is not valid JSON: {e}");
            ExitCode::from(EXIT_TOOL_ERROR)
        })
    };
    let old = match parse(old_path) {
        Ok(v) => v,
        Err(c) => return c,
    };
    let new = match parse(new_path) {
        Ok(v) => v,
        Err(c) => return c,
    };
    // A file that carries no findings array is not a report with no findings — it is not a report.
    // Reading one as empty made a truncated artifact look like "everything resolved" and pass a
    // `--fail-on-regression` gate.
    for (label, value) in [(old_path, &old), (new_path, &new)] {
        if !veridex_core::is_report_shaped(value) {
            eprintln!(
                "veridex: {label} is not a Veridex report (no findings array) — expected the output of `veridex check --json`"
            );
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    }
    let diff = veridex_core::diff_reports(&old, &new);
    if json_out {
        println!("{}", veridex_core::render_diff_json(&old, &new));
    } else {
        print!("{}", veridex_core::render_diff(&diff));
    }

    // For CI: optionally fail when the new report regressed — any finding introduced, or a lower
    // trust score. Without the flag, diff is purely informational and always exits 0.
    if fail_on_regression && is_regression(&diff) {
        if diff.dataset_differs() {
            eprintln!(
                "veridex: regression — these reports are about different datasets (`{}` vs `{}`), \
                 so the comparison is between unrelated runs. Check the baseline artifact this gate \
                 was pointed at",
                diff.old_dataset.as_deref().unwrap_or("unknown"),
                diff.new_dataset.as_deref().unwrap_or("unknown"),
            );
            return ExitCode::from(EXIT_FAIL);
        }
        if diff.redaction_differs() {
            eprintln!(
                "veridex: regression — one of these reports is redacted and the other is not, so \
                 every finding naming a stream, a task, or a path differs textually and the \
                 comparison is between documents rather than runs"
            );
            return ExitCode::from(EXIT_FAIL);
        }
        if diff.coverage_differs() {
            eprintln!(
                "veridex: regression — the two reports cover different amounts of their dataset \
                 ({} -> {}), so the comparison is between unlike runs",
                diff.old_coverage.as_deref().unwrap_or("unknown"),
                diff.new_coverage.as_deref().unwrap_or("unknown"),
            );
            return ExitCode::from(EXIT_FAIL);
        }
        // Named before the counts, because an upgrade is why they look the way they do: a release
        // that adds a check produces `introduced` findings on a dataset that did not change, and
        // "3 finding(s) introduced" on its own sends someone to audit data that is fine.
        if diff.version_differs() {
            eprintln!(
                "veridex: regression — these reports were produced by different Veridex versions \
                 ({} -> {}), so what moved cannot be attributed to the data; re-baseline against a \
                 report from this version",
                diff.old_version.as_deref().unwrap_or("unknown"),
                diff.new_version.as_deref().unwrap_or("unknown"),
            );
            return ExitCode::from(EXIT_FAIL);
        }
        // Named before the counts, because a crashed check is why they look the way they do: it
        // suppresses findings and *raises* the score, so "0 introduced, score delta +3" on its own
        // reads like an improvement.
        let newly_errored = diff.newly_errored();
        if !newly_errored.is_empty() {
            eprintln!(
                "veridex: regression — {} check(s) crashed in the new run ({}); a check that did \
                 not run cannot have resolved anything",
                newly_errored.len(),
                newly_errored.join(", ")
            );
            return ExitCode::from(EXIT_FAIL);
        }
        eprintln!(
            "veridex: regression — {} finding(s) introduced, score delta {}",
            diff.introduced.len(),
            diff.score_delta()
                .map(|d| d.to_string())
                .unwrap_or_else(|| "n/a".to_string())
        );
        return ExitCode::from(EXIT_FAIL);
    }
    ExitCode::SUCCESS
}

/// The current time as an RFC 3339 UTC instant (`2026-08-28T14:31:21Z`).
///
/// The CLI is the "caller" that supplies the time; the core never reads a clock (design D6), and the
/// certificate carries whatever string it is handed. It used to hand it seconds since the epoch,
/// which a reader of `veridex verify` output cannot date by eye — `issued at: 1787940281` says
/// nothing about whether a certificate is from last week or last year. The field's own
/// documentation always said RFC 3339; this makes the CLI agree with it.
///
/// A certificate stamped the old way still verifies: the timestamp is signed as text, and nothing
/// in the trust chain parses it.
fn issued_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    rfc3339_utc(secs)
}

/// Format seconds since the Unix epoch as an RFC 3339 UTC instant.
///
/// Written out rather than pulled in: a date crate is a dependency in every downstream build for
/// one line of output, and the civil-from-days conversion is a known, testable algorithm (Howard
/// Hinnant's, shifting the era so leap days land at the end of a 400-year cycle). Leap seconds do
/// not exist in Unix time, so there are none to handle.
fn rfc3339_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (hour, minute, second) = (rem / 3_600, (rem % 3_600) / 60, rem % 60);

    // Shift the epoch to 0000-03-01 so a 400-year era starts at a March, which puts February 29th
    // at the end of every cycle and makes the day-of-year arithmetic uniform.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    // March is month 3 in this shifted calendar; January and February belong to the next year.
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// One documented option, and which commands it applies to.
///
/// The applicability used to be hand-written into each description as a `(check, inspect)` suffix,
/// which meant it was prose: nothing could read it, and `veridex verify --help` printed every option
/// for every command and left the reader to scan for their own. Here it is data, so the same table
/// renders both the global list and one command's.
struct OptionDoc {
    /// The flag column, exactly as it prints (may be several lines for a wrapped signature).
    flags: String,
    /// What it does, without the applicability suffix.
    desc: String,
    /// Set for the two flags every command answers (`--help`, `--version`), which no command's
    /// allow-list names because they are handled before parsing.
    always: bool,
}

fn option_docs() -> Vec<OptionDoc> {
    // The format lists are asked of the registry rather than written here, so an adapter that starts
    // or stops supporting a flag cannot leave this line claiming otherwise.
    let registry = veridex_core::default_registry();
    let metadata_only_formats = registry.formats_supporting_metadata_only().join(", ");
    let sampling_formats = registry.formats_supporting_sampling().join(", ");
    let doc = |flags: &str, desc: &str| OptionDoc {
        flags: flags.to_string(),
        desc: desc.to_string(),
        always: false,
    };
    let always = |flags: &str, desc: &str| OptionDoc {
        flags: flags.to_string(),
        desc: desc.to_string(),
        always: true,
    };
    vec![
        doc("--format <fmt>", "force an adapter (e.g. mcap) instead of autodetecting"),
        doc("--json", "machine-readable JSON output"),
        doc(
            "--deadline <secs>",
            "stop the run after this long and mark the result incomplete (never a pass)",
        ),
        doc("--progress", "report each check as it finishes, on stderr"),
        doc(
            "--emit-cdm <file>",
            "save the Canonical Dataset Model this run built, for a later --cdm run",
        ),
        doc(
            "--cdm <file>",
            "validate a saved model instead of reading a dataset (no dataset path)",
        ),
        doc("--sarif", "SARIF 2.1.0 output for CI code scanning"),
        doc("--html", "self-contained HTML report"),
        doc("--key <file>", "the issuer secret key when signing, the trusted public key when verifying"),
        doc("--certificate <file>", "certificate to verify or render"),
        doc("--attestation <file>", "apply a signed producer attestation"),
        doc("--set <key>=<value>", "a provenance element to attest, repeatable"),
        doc("--out <file>", "write the output to a file instead of stdout"),
        doc("--timestamp <ts>", "issuance timestamp (defaults to now, as RFC 3339 UTC)"),
        doc("--emit <fmt>", "provenance format: croissant (default) or prov"),
        doc("--fail-on <sev>", "check failure threshold: error (default) or warning"),
        doc("--min-score <0-100>", "fail (exit 20) if the trust score is below this"),
        doc("--fail-on-regression", "fail (exit 20) if the new report introduced findings or a lower score"),
        doc("--interval <secs>", "how often watch polls for a change (default 2)"),
        doc("--iterations <n>", "stop watch after n polling ticks (default: until interrupted)"),
        doc("--config <file>", "veridex.toml (auto-discovered in cwd if present)"),
        doc("--print-config", "print the effective config and where each value came from, then exit"),
        doc("--redact", "replace dataset/stream/task/provenance names with placeholders, for a report you can share"),
        doc("--full", "print every finding's risk and remedy, including info"),
        doc("--profile <name>", "policy profile to run under: standard, strict, world-model-ready"),
        doc("--max-frames <n>", "ceiling on frames an ingest may materialize (0 = no limit)"),
        doc("--max-decompression-ratio <n>", "ceiling on compressed expansion, as a multiple of the file's size (0 = no limit)"),
        doc("--max-source-bytes <n>", "ceiling on one file read whole into memory: MCAP, MF4, rosbag2 (0 = no limit)"),
        doc("--sample-episodes <n>", &format!("check only the first n episodes ({sampling_formats})")),
        doc("--sample-fraction <f>", "check a deterministic fraction of episodes, f in (0, 1]"),
        doc("--sample-seed <n>", "fix the --sample-fraction draw (default 0)"),
        doc(
            "--metadata-only",
            &format!(
                "check what the source declares about itself — the manifest, stored stats,\n\
                 and provenance — without reading any stream payload ({metadata_only_formats})"
            ),
        ),
        doc("--allow-any-issuer", "verify without pinning an issuer key — accepts ANY signer"),
        doc(
            "--audit-log <file>",
            "append this issuance or verification to a hash-chained log (created if absent)",
        ),
        doc(
            "--expect-head <hash>",
            "the chain head audit must find — the only thing that catches entries dropped from the end",
        ),
        doc(
            "--registry <dir>",
            "the static registry directory to publish into or look up in (a plain directory, servable by any static host)",
        ),
        doc(
            "--reason <text>",
            "why a certificate is being revoked, as the issuer words it",
        ),
        doc("--force", "overwrite existing key files"),
        always("--version", "print the version"),
        always("--help", "print this help"),
    ]
}

/// Print one option, wrapping its description under a flag column too wide to share a line.
fn print_option(doc: &OptionDoc, applicability: bool) {
    // In the whole-tool help, each option says which commands honor it — read from the same table
    // the parser enforces, so the list cannot claim a flag the command rejects.
    let suffix = if applicability && !doc.always {
        match commands_honoring(first_flag(&doc.flags)).as_slice() {
            [] => String::new(),
            names => format!(" ({})", names.join(", ")),
        }
    } else {
        String::new()
    };
    let mut lines = doc.desc.lines();
    let first = lines.next().unwrap_or_default();
    if doc.flags.len() <= 20 {
        println!("    {:<20} {first}", doc.flags);
    } else {
        println!("    {}", doc.flags);
        println!("    {:<20} {first}", "");
    }
    for line in lines {
        println!("    {:<20} {}", "", line.trim());
    }
    if !suffix.is_empty() {
        println!("    {:<20}{suffix}", "");
    }
}

/// The whole-tool help: every command, then every option with the commands it applies to.
fn print_help() {
    println!(
        "veridex {} — cross-format trust layer for physical-AI data",
        veridex_core::VERSION
    );
    println!();
    println!("USAGE:");
    println!("    veridex <command> [options] <dataset>");
    println!();
    println!(
        "    <dataset> is a path, or `hf://org/name` to read a Hugging Face dataset's manifest"
    );
    println!("    without downloading it (requires --metadata-only).");
    println!();
    println!("COMMANDS:");
    for (name, desc) in COMMANDS {
        println!("    {name:<12} {desc}");
    }
    println!();
    println!("    `veridex <command> --help` prints just that command's options.");
    println!();
    println!("OPTIONS:");
    for doc in option_docs() {
        print_option(&doc, true);
    }
    println!();
    println!("EXIT CODES: 0 pass · 10 pass-with-warnings · 20 fail · 2 tool-error");
    println!("    check, certify and watch carry the verdict; diff gates on --fail-on-regression;");
    println!("    every other command exits 0 when it did its own job, whatever the verdict.");
}

/// Whether `command` honors `flag`, read from the same table the parser enforces.
fn command_honors(command: &str, flag: &str) -> bool {
    supported_flags(command)
        .iter()
        .any(|group| group.contains(&flag))
}

/// Every command that honors `flag`, in the order the help lists commands.
fn commands_honoring(flag: &str) -> Vec<&'static str> {
    COMMAND_FLAGS
        .iter()
        .filter(|(_, groups, _)| groups.iter().any(|g| g.contains(&flag)))
        .map(|(name, _, _)| *name)
        .collect()
}

/// One command's help: what it does, and only the options it actually honors.
///
/// The exit codes a command can actually return, for its own help.
///
/// The line used to be one constant printed under every command, so `veridex label --help` — and
/// `inspect`, `provenance`, `verify`, `keygen`, `checks` and `attest` — advertised `10
/// pass-with-warnings` and `20 fail`, neither of which any of them can return. A help page that
/// names an outcome the command has no path to is worse than a silent one: it is what a reader
/// writes their CI gate against.
///
/// Only `check`, `certify` and `watch` carry the verdict. `diff` has its own gate, and only under
/// `--fail-on-regression`.
fn exit_codes_for(command: &str) -> &'static str {
    match command {
        "check" | "certify" | "watch" => "0 pass · 10 pass-with-warnings · 20 fail · 2 tool-error",
        "diff" => "0 no regression · 20 regression (with --fail-on-regression) · 2 tool-error",
        "supersedes" => "0 supersedes · 20 does not supersede · 2 tool-error",
        "overlap" => "0 nothing shared · 20 shared episodes or frames · 2 tool-error",
        // "the log was edited" and "that is not a log" are different answers, so they are different
        // codes: a pipeline that treats a mistyped path as evidence of tampering gets ignored.
        "audit" => "0 chain intact (and the certificate recorded, with --certificate) · 20 chain broken, head not as expected, or certificate not recorded · 2 not an audit log",
        // Everything else does its own job or cannot: rendering a label, reading a manifest, writing
        // a keypair. The dataset's verdict is not this command's answer.
        _ => "0 success · 2 tool-error",
    }
}

/// Falls back to the whole-tool help for a name that is not a command, so a typo still gets the list
/// it needs rather than an empty page.
fn print_command_help(command: &str) {
    let Some((name, desc)) = COMMANDS.iter().find(|(n, _)| *n == command) else {
        print_help();
        return;
    };
    println!("veridex {} — {name}", veridex_core::VERSION);
    println!();
    println!("    {desc}");
    println!();
    println!("USAGE:");
    let shape = usage_args(name);
    if shape.is_empty() {
        println!("    veridex {name} [options]");
    } else {
        println!("    veridex {name} [options] {shape}");
    }
    println!();
    println!("OPTIONS:");
    for doc in option_docs()
        .iter()
        .filter(|d| d.always || command_honors(command, first_flag(&d.flags)))
    {
        print_option(doc, false);
    }
    println!();
    println!("    `veridex --help` lists every command.");
    println!();
    println!("EXIT CODES: {}", exit_codes_for(name));
}

/// The bare flag at the head of a documented signature (`--out <file>` -> `--out`).
fn first_flag(flags: &str) -> &str {
    flags.split_whitespace().next().unwrap_or(flags)
}

/// `veridex supersedes <earlier.json> <later.json>` — which of two certificates describes the
/// dataset now.
///
/// Both documents are verified first. A relation computed from a document nobody verified is worth
/// nothing: the whole question is which signed statement to trust, and an unverified file is not a
/// statement by anybody. Exits 0 when the later certificate supersedes the earlier one and
/// `EXIT_FAIL` when it does not, so a release gate can ask the question directly; a tool error
/// (unreadable file, wrong key, a signature that does not verify) is `EXIT_TOOL_ERROR`, because
/// "this did not verify" is not an answer to "does this supersede".
fn cmd_supersedes(rest: &[String]) -> ExitCode {
    let args = match parse_args_or_exit(rest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    if let Err(code) = reject_flags_except("supersedes", &args) {
        return code;
    }
    let paths: Vec<&String> = args.positionals.iter().collect();
    let [earlier_path, later_path] = paths.as_slice() else {
        eprintln!(
            "veridex: supersedes requires two certificates: veridex supersedes <earlier.json> \
             <later.json> --key <public>"
        );
        return ExitCode::from(EXIT_TOOL_ERROR);
    };

    // The same trust decision `verify` demands, for the same reason: a signature proves a document
    // came from *some* key, and "the later of two certificates anyone could mint" is not an answer.
    if args.key.is_none() && !args.allow_any_issuer {
        eprintln!(
            "veridex: supersedes needs a trusted issuer: pass --key <public-key|file>, or \
             --allow-any-issuer to relate the two documents on whatever keys signed them"
        );
        return ExitCode::from(EXIT_TOOL_ERROR);
    }
    let expected_issuer = match &args.key {
        Some(k) => match resolve_public_key(k) {
            Ok(key) => Some(key),
            Err(e) => {
                eprintln!("veridex: {e}");
                return ExitCode::from(EXIT_TOOL_ERROR);
            }
        },
        None => None,
    };

    let load = |path: &str| -> Result<SignedCertificate, ExitCode> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            eprintln!("veridex: cannot read {path}: {e}");
            ExitCode::from(EXIT_TOOL_ERROR)
        })?;
        serde_json::from_str(&text).map_err(|e| {
            eprintln!("veridex: {path} is not a valid certificate: {e}");
            ExitCode::from(EXIT_TOOL_ERROR)
        })
    };
    let (earlier, later) = match (load(earlier_path), load(later_path)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(c), _) | (_, Err(c)) => return c,
    };
    // No presented dataset hash: this command asks how two documents relate, not whether either is
    // bound to bytes on this disk. `verify` is what answers that.
    for (path, signed) in [(earlier_path, &earlier), (later_path, &later)] {
        if let Err(e) = verify(signed, None, expected_issuer.as_deref()) {
            eprintln!("veridex: {path} does not verify: {e}");
            return ExitCode::from(EXIT_TOOL_ERROR);
        }
    }

    let relation = veridex_core::certificate::relate(
        &earlier.certificate,
        &earlier.public_key,
        &later.certificate,
        &later.public_key,
    );
    if args.json {
        println!(
            "{}",
            veridex_core::certificate::render_supersession_json(&relation)
        );
    } else {
        print!(
            "{}",
            veridex_core::certificate::render_supersession(&relation)
        );
    }
    if relation.relation.is_supersession() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(EXIT_FAIL)
    }
}

/// `veridex overlap <a> <b> [<c> …]` — episodes two or more datasets both contain.
///
/// The question every `check` leaves unanswered, because every check looks inside one dataset: the
/// same recording, exported twice, arrives through two sources and is trained on twice. Each
/// dataset's own report is clean, each certificate verifies, and the pooled corpus is a smaller
/// dataset than its episode count says. Exits `EXIT_FAIL` when any episode is shared, so a pipeline
/// can gate a new source against the corpus it is about to join.
fn cmd_overlap(rest: &[String]) -> ExitCode {
    let args = match parse_args_or_exit(rest) {
        Ok(a) => a,
        Err(code) => return code,
    };
    if let Err(code) = reject_flags_except("overlap", &args) {
        return code;
    }
    if args.positionals.len() < 2 {
        eprintln!(
            "veridex: overlap compares two or more datasets: veridex overlap <dataset-a> \
             <dataset-b> [<dataset-c> …]"
        );
        return ExitCode::from(EXIT_TOOL_ERROR);
    }
    // `--metadata-only` and the sampling flags are not in this command's flag table, so the shared
    // validator above has already refused them by name. Both would be answerable-looking and wrong:
    // a content fingerprint comes from a frame, so a run that opened no payload would report every
    // episode as uncomparable, and a sampled read would report the episodes two samples happen to
    // share.

    // Ingest each dataset in turn, under the name the caller gave it.
    let mut ingested: Vec<(String, veridex_core::Ingested)> = Vec::new();
    for path in &args.positionals {
        let mut one = args.clone();
        one.path = Some(path.clone());
        one.positionals = vec![path.clone()];
        match ingest(&one) {
            Ok(i) => ingested.push((path.clone(), i)),
            Err(code) => return code,
        }
    }
    let sources: Vec<veridex_core::overlap::Source<'_>> = ingested
        .iter()
        .map(|(name, i)| veridex_core::overlap::Source {
            name: name.clone(),
            dataset: &i.dataset,
        })
        .collect();
    // The same threshold `structural.near-duplicate-episode` applies within a dataset, so a
    // near-match means the same thing on either side of a dataset boundary.
    let report = veridex_core::overlap::overlap(
        &sources,
        veridex_core::engine::Tolerances::default().near_duplicate_fraction,
    );
    if args.json {
        println!("{}", veridex_core::overlap::render_overlap_json(&report));
    } else {
        print!("{}", veridex_core::overlap::render_overlap(&report));
    }
    // Either kind of sharing fails the gate: a re-export shares no whole episode and is the same
    // recording all the same.
    if report.shares_anything() {
        ExitCode::from(EXIT_FAIL)
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::describe_schema;

    #[test]
    fn the_help_never_claims_a_flag_the_command_rejects() {
        // The one invariant that matters: every option a command's help lists must be one the
        // parser accepts. Both read `COMMAND_FLAGS` now, and this is what holds them to it — in
        // process, because asking the binary would mean launching it once per flag and `watch`
        // would never come back.
        for (command, _, _) in super::COMMAND_FLAGS {
            let listed: Vec<String> = super::option_docs()
                .iter()
                .filter(|d| d.always || super::command_honors(command, super::first_flag(&d.flags)))
                .map(|d| super::first_flag(&d.flags).to_string())
                .collect();
            for flag in &listed {
                if flag == "--help" || flag == "--version" {
                    continue;
                }
                assert!(
                    super::command_honors(command, flag),
                    "`{command} --help` lists {flag}, which {command} rejects"
                );
            }
            // And the other direction: a flag the parser accepts must be documented, or a user has
            // no way to learn it exists.
            for group in super::supported_flags(command) {
                for flag in *group {
                    assert!(
                        listed.iter().any(|l| l == flag),
                        "{command} accepts {flag} and `{command} --help` does not list it"
                    );
                }
            }
        }
    }

    #[test]
    fn every_command_has_a_usage_shape_and_a_description() {
        for (command, _, _) in super::COMMAND_FLAGS {
            assert!(
                super::COMMANDS.iter().any(|(n, _)| n == command),
                "{command} has flags but no description in COMMANDS"
            );
        }
        for (command, _) in super::COMMANDS {
            assert!(
                super::COMMAND_FLAGS.iter().any(|(n, _, _)| n == command),
                "{command} is listed but has no flag table, so its help would be empty"
            );
        }
    }

    #[test]
    fn schema_note_renders_dtype_and_shape() {
        assert_eq!(
            describe_schema(&Some("float32".into()), &Some(vec![3, 480, 640])),
            ", float32 [3,480,640]"
        );
        assert_eq!(describe_schema(&None, &Some(vec![6])), ", [6]");
        assert_eq!(describe_schema(&Some("int64".into()), &None), ", int64");
    }

    #[test]
    fn schema_note_is_empty_when_nothing_declared() {
        assert_eq!(describe_schema(&None, &None), "");
    }

    #[test]
    fn hex_key_recognized_only_at_64_hex_chars() {
        assert!(super::is_hex_key(&"a".repeat(64)));
        assert!(super::is_hex_key(&"F".repeat(64)));
        assert!(!super::is_hex_key(&"a".repeat(63)));
        assert!(!super::is_hex_key(&"a".repeat(65)));
        assert!(!super::is_hex_key(&"g".repeat(64))); // non-hex char
        assert!(!super::is_hex_key("/tmp/issuer.pub"));
    }

    #[test]
    fn resolve_public_key_takes_inline_hex_without_touching_the_filesystem() {
        let hex = "b".repeat(64);
        assert_eq!(super::resolve_public_key(&hex).unwrap(), hex);
        // Surrounding whitespace is tolerated.
        assert_eq!(
            super::resolve_public_key(&format!("  {hex}\n")).unwrap(),
            hex
        );
    }

    #[test]
    fn regression_is_introduced_findings_or_a_lower_score() {
        use serde_json::json;
        let base = veridex_core::ReportDiff {
            introduced: vec![],
            resolved: vec![],
            unchanged: vec![],
            old_score: Some(80),
            new_score: Some(80),
            old_coverage: Some("full".into()),
            new_coverage: Some("full".into()),
            old_errored: vec![],
            new_errored: vec![],
            old_redacted: false,
            new_redacted: false,
            old_dataset: Some("rig".into()),
            new_dataset: Some("rig".into()),
            old_cdm_hash: Some("aaaa".into()),
            new_cdm_hash: Some("bbbb".into()),
            old_version: Some("0.1.0".into()),
            new_version: Some("0.1.0".into()),
        };
        // No change → not a regression.
        assert!(!super::is_regression(&base));
        // A check that crashed in the new run is a regression despite introducing no finding and
        // *raising* the score: an errored check costs 10 points, the error finding it suppressed
        // cost 15. Every other renderer says a check crashed; the gate could not see it.
        let crashed = veridex_core::ReportDiff {
            new_errored: vec!["temporal.clock-skew".into()],
            new_score: Some(83),
            ..base.clone()
        };
        assert!(super::is_regression(&crashed));
        // Two reports from different Veridex versions are a comparison of catalogs: a release that
        // adds a check puts findings under `introduced` on a dataset that did not change.
        let upgraded = veridex_core::ReportDiff {
            new_version: Some("0.2.0".into()),
            ..base.clone()
        };
        assert!(super::is_regression(&upgraded));
        // Two reports about different datasets are not a weaker comparison, they are not a
        // comparison — even when every count looks like an improvement.
        let unrelated = veridex_core::ReportDiff {
            new_dataset: Some("some_other_dataset".into()),
            new_score: Some(97),
            resolved: vec![json!({"code": "TEMPORAL.GAP"})],
            ..base.clone()
        };
        assert!(super::is_regression(&unrelated));
        // The content hash moving is the ordinary case — the dataset gained an episode — and must
        // not be read as a different dataset.
        let same_dataset_new_data = veridex_core::ReportDiff {
            new_cdm_hash: Some("cccc".into()),
            ..base.clone()
        };
        assert!(!super::is_regression(&same_dataset_new_data));
        // A check that was already crashing in both runs is not a *new* regression.
        let still_crashing = veridex_core::ReportDiff {
            old_errored: vec!["temporal.clock-skew".into()],
            new_errored: vec!["temporal.clock-skew".into()],
            ..base.clone()
        };
        assert!(!super::is_regression(&still_crashing));
        // A coverage change is a regression on its own: the new run may report fewer findings and a
        // higher score precisely because it stopped looking.
        let narrowed = veridex_core::ReportDiff {
            new_coverage: Some("metadata_only".into()),
            ..base.clone()
        };
        assert!(super::is_regression(&narrowed));
        // And so is one redacted report against a plain one: the same findings appear as introduced
        // and resolved at once, so the counts describe substitutions rather than the data.
        let redacted = veridex_core::ReportDiff {
            new_redacted: true,
            ..base.clone()
        };
        assert!(super::is_regression(&redacted));
        // An introduced finding → regression, even at an unchanged score.
        let mut with_finding = base.clone();
        with_finding.introduced = vec![json!({"code": "X"})];
        assert!(super::is_regression(&with_finding));
        // A score drop with no new findings → regression (e.g. lost provenance coverage).
        let mut lower_score = base.clone();
        lower_score.new_score = Some(70);
        assert!(super::is_regression(&lower_score));
        // A score improvement → not a regression.
        let mut higher_score = base.clone();
        higher_score.new_score = Some(90);
        assert!(!super::is_regression(&higher_score));
    }

    #[test]
    fn min_score_accepts_0_to_100_and_rejects_the_rest() {
        assert_eq!(super::parse_min_score("0").unwrap(), 0);
        assert_eq!(super::parse_min_score("100").unwrap(), 100);
        assert_eq!(super::parse_min_score("82").unwrap(), 82);
        assert!(super::parse_min_score("101").is_err()); // above range
        assert!(super::parse_min_score("-1").is_err()); // negative
        assert!(super::parse_min_score("bad").is_err()); // non-numeric
        assert!(super::parse_min_score("").is_err()); // empty
    }

    #[test]
    fn resolve_public_key_errors_clearly_on_a_missing_file() {
        // A non-hex value is treated as a path; a missing path is a clear error, never a bogus key.
        let err = super::resolve_public_key("/no/such/issuer.pub").unwrap_err();
        assert!(err.contains("cannot read key"), "unexpected: {err}");
    }

    #[test]
    fn a_remote_run_names_the_commit_it_read_and_a_local_one_names_nothing() {
        use veridex_core::cdm::Dataset;
        let with = |metadata: Vec<(String, String)>| Dataset {
            id: "t".into(),
            calibration: None,
            metadata,
            provenance: vec![],
            episodes: vec![],
        };
        let kv = |k: &str, v: &str| (k.to_string(), v.to_string());

        // A local dataset is identified by the path the reader typed; there is nothing to add.
        assert_eq!(super::remote_source(&with(vec![])), None);

        let pinned = super::remote_source(&with(vec![
            kv("hub_repo", "lerobot/pickplace"),
            kv("hub_revision", "main"),
            kv("hub_commit", "0123456789abcdef0123456789abcdef01234567"),
        ]))
        .expect("a hub source");
        assert!(pinned.contains("hf://lerobot/pickplace@main"), "{pinned}");
        assert!(
            pinned.contains("0123456789abcdef0123456789abcdef01234567"),
            "{pinned}"
        );

        // Without a commit the line must not read as though the revision identified some bytes.
        let unpinned = super::remote_source(&with(vec![
            kv("hub_repo", "lerobot/pickplace"),
            kv("hub_revision", "main"),
        ]))
        .expect("a hub source");
        assert!(unpinned.contains("named no commit"), "{unpinned}");
    }

    #[test]
    fn provenance_summary_reports_coverage_and_treats_placeholders_as_missing() {
        use veridex_core::cdm::{Dataset, ProvenanceClass, ProvenanceElement, ProvenanceScope};
        let element = |key: &str, value: Option<&str>, class| ProvenanceElement {
            key: key.into(),
            value: value.map(Into::into),
            class,
        };
        let d = Dataset {
            id: "t".into(),
            calibration: None,
            metadata: vec![],
            provenance: vec![veridex_core::cdm::Provenance {
                scope: ProvenanceScope::Dataset,
                elements: vec![
                    element("license", Some("apache-2.0"), ProvenanceClass::Known),
                    // A placeholder sensor must be treated as missing, not counted.
                    element("sensor", Some("unknown"), ProvenanceClass::Known),
                ],
            }],
            episodes: vec![],
        };
        let s = super::provenance_summary(&d);
        // One real element (license) out of six expected.
        assert!(s.contains("1/6 covered"), "unexpected: {s}");
        assert!(s.contains("license: apache-2.0 [known]"));
        // The placeholder sensor is shown as missing, matching the coverage score.
        assert!(s.contains("sensor: missing"), "unexpected: {s}");
    }

    #[test]
    fn a_key_recorded_for_one_episode_says_so() {
        // The same defect `inspect` was fixed for when it showed one sensor out of thirty-two,
        // arriving through scope instead of through count. Provenance is scoped in the CDM, and an
        // episode-scoped record speaks for that episode alone — so printing a lineage value
        // unqualified tells the reader the dataset carries lineage when one episode of four does.
        // The coverage line above says `1/6` either way.
        use veridex_core::cdm::{
            Dataset, Episode, Provenance, ProvenanceClass, ProvenanceElement, ProvenanceScope,
        };
        let ep = |i: u64| Episode {
            index: i,
            start_ts: None,
            end_ts: None,
            streams: vec![],
            task: None,
            labels: vec![],
            ego_poses: None,
            ego_frame: None,
            declared_frame_count: None,
        };
        let upstream = |scope: ProvenanceScope| Provenance {
            scope,
            elements: vec![ProvenanceElement {
                key: "upstream".into(),
                value: Some("raw/session.bag".into()),
                class: ProvenanceClass::Known,
            }],
        };
        let d = |provenance: Vec<Provenance>| Dataset {
            id: "d".into(),
            calibration: None,
            metadata: vec![],
            provenance,
            episodes: (0..4).map(ep).collect(),
        };

        let one = super::provenance_summary(&d(vec![upstream(ProvenanceScope::Episode(0))]));
        assert!(
            one.contains("recorded for 1 of 4 episode(s)"),
            "the qualifier is the whole point: {one}"
        );

        // Every episode carries it: complete, and the qualifier would be noise.
        let all = super::provenance_summary(&d((0..4)
            .map(|i| upstream(ProvenanceScope::Episode(i)))
            .collect()));
        assert!(!all.contains("recorded for"), "{all}");

        // A dataset-scoped record covers every episode by construction.
        let whole = super::provenance_summary(&d(vec![upstream(ProvenanceScope::Dataset)]));
        assert!(!whole.contains("recorded for"), "{whole}");
    }

    #[test]
    fn a_key_with_several_values_shows_every_one_bounded_by_a_count() {
        // A bus log records one `sensor` element per transmitting ECU and a merged dataset one
        // `upstream` per parent. Showing the first of them looks like the whole answer, and the
        // coverage line above says `1/6` either way — so the line has to say how many there are.
        use veridex_core::cdm::{Dataset, Provenance, ProvenanceClass, ProvenanceScope};
        let element =
            |key: &str, value: &str, class: ProvenanceClass| veridex_core::cdm::ProvenanceElement {
                key: key.into(),
                value: Some(value.into()),
                class,
            };
        let with = |values: Vec<&str>| Dataset {
            id: "d".into(),
            calibration: None,
            metadata: vec![],
            provenance: vec![Provenance {
                scope: ProvenanceScope::Dataset,
                elements: values
                    .into_iter()
                    .map(|v| element("sensor", v, ProvenanceClass::Known))
                    .collect(),
            }],
            episodes: vec![],
        };

        let s = super::provenance_summary(&with(vec!["ECU00", "ECU01"]));
        assert!(
            s.contains("sensor: ECU00, ECU01 [known]"),
            "unexpected: {s}"
        );
        assert!(
            s.contains("1/6 covered"),
            "several values are still one key: {s}"
        );

        let many: Vec<&str> = vec!["a", "b", "c", "d", "e", "f"];
        let s = super::provenance_summary(&with(many));
        assert!(
            s.contains("sensor: a, b, c, d (+2 more) [known]"),
            "unexpected: {s}"
        );

        // A repeated value is one value: the same ECU on two messages is one sensor.
        let s = super::provenance_summary(&with(vec!["ECU00", "ECU00", "ECU01"]));
        assert!(
            s.contains("sensor: ECU00, ECU01 [known]"),
            "unexpected: {s}"
        );

        // Mixed classes show the strongest, matching how the coverage above counts it.
        let mixed = Dataset {
            id: "d".into(),
            calibration: None,
            metadata: vec![],
            provenance: vec![Provenance {
                scope: ProvenanceScope::Dataset,
                elements: vec![
                    element("sensor", "claimed", ProvenanceClass::Asserted),
                    element("sensor", "extracted", ProvenanceClass::Known),
                ],
            }],
            episodes: vec![],
        };
        let s = super::provenance_summary(&mixed);
        assert!(s.contains("sensor: extracted [known]"), "unexpected: {s}");
    }

    #[test]
    fn an_instant_is_rendered_as_the_utc_date_it_is() {
        use super::rfc3339_utc;
        // Anchors chosen to catch the arithmetic that actually goes wrong: the epoch itself, a
        // leap day, the day after one, the century that is not a leap year, the one that is, and
        // both sides of the 32-bit second boundary.
        assert_eq!(rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_utc(86_399), "1970-01-01T23:59:59Z");
        assert_eq!(rfc3339_utc(86_400), "1970-01-02T00:00:00Z");
        assert_eq!(rfc3339_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339_utc(951_868_800), "2000-03-01T00:00:00Z");
        assert_eq!(rfc3339_utc(4_107_542_400), "2100-03-01T00:00:00Z");
        assert_eq!(rfc3339_utc(2_147_483_647), "2038-01-19T03:14:07Z");
        assert_eq!(rfc3339_utc(2_147_483_648), "2038-01-19T03:14:08Z");
        assert_eq!(rfc3339_utc(1_787_940_281), "2026-08-28T18:04:41Z");
        // Before the epoch is not a time a certificate is issued at, but the arithmetic must not
        // wrap into a plausible-looking future date if a clock is set wrong.
        assert_eq!(rfc3339_utc(-1), "1969-12-31T23:59:59Z");
    }

    #[test]
    fn exit_codes_follow_the_ci_contract() {
        use super::{exit_code_for_status, EXIT_FAIL, EXIT_PASS, EXIT_WARN};
        use veridex_core::Status;
        // Default threshold (error): pass=0, warnings=10, fail=20.
        assert_eq!(exit_code_for_status(Status::Pass, false), EXIT_PASS);
        assert_eq!(
            exit_code_for_status(Status::PassWithWarnings, false),
            EXIT_WARN
        );
        assert_eq!(exit_code_for_status(Status::Fail, false), EXIT_FAIL);
        // --fail-on warning: warnings escalate to the fail code; pass and fail are unchanged.
        assert_eq!(exit_code_for_status(Status::Pass, true), EXIT_PASS);
        assert_eq!(
            exit_code_for_status(Status::PassWithWarnings, true),
            EXIT_FAIL
        );
        assert_eq!(exit_code_for_status(Status::Fail, true), EXIT_FAIL);
    }
}
