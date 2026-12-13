//! Behavior tests for configuration parsing and its effect on a run.

use veridex_core::cdm::{ClockKind, Dataset, Episode, Frame, Modality, Stream, ValueRef};
use veridex_core::check::{Category, Severity};
use veridex_core::{content_hash, CheckConfig, FailOn, RunConfig};

fn stream(name: &str, clock: &str, ts: &[i64]) -> Stream {
    Stream {
        name: name.into(),
        modality: Modality::ScalarState,
        declared_rate_hz: None,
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
        frames: ts
            .iter()
            .map(|t| Frame {
                ts: *t,
                value_ref: ValueRef {
                    uri: "x".into(),
                    byte_offset: None,
                    byte_len: None,
                    content_hash: None,
                },
            })
            .collect(),
    }
}

/// Timestamps at 100 Hz across `span_ns`.
fn dense(span_ns: i64) -> Vec<i64> {
    (0..=(span_ns / 10_000_000))
        .map(|i| i * 10_000_000)
        .collect()
}

fn skewed() -> Dataset {
    Dataset {
        id: "t".into(),
        calibration: None,
        metadata: vec![],
        provenance: vec![],
        episodes: vec![Episode {
            index: 0,
            start_ts: None,
            end_ts: None,
            // Both sample at 100 Hz. The cadence is load-bearing: a span comparison allows for each
            // stream's own sampling period, so a two-frame stream is a 1 Hz sensor whose span cannot
            // evidence a 500 ms drift (see `temporal::sampling_period_ns`).
            streams: vec![
                stream("cam", "camera", &dense(1_000_000_000)),
                stream("robot", "robot", &dense(1_500_000_000)),
            ],
            task: None,
            labels: vec![],
            ego_poses: None,
            ego_frame: None,
            declared_frame_count: None,
        }],
    }
}

fn run(d: &Dataset, cfg: &RunConfig) -> veridex_core::Verdict {
    // Mirror the pipeline: build the engine with the run's tolerances so configured thresholds apply.
    let engine = veridex_core::checks::default_engine_with(&cfg.tolerances).unwrap();
    engine.run(d, content_hash(d), cfg)
}

#[test]
fn parses_full_config() {
    let toml = r#"
        fail_on = "warning"
        min_score = 80
        categories = ["temporal"]
        disabled_checks = ["temporal.gap"]
        [severity_overrides]
        "temporal.clock-skew" = "warning"
    "#;
    let cfg = CheckConfig::from_toml(toml).expect("parses");
    assert_eq!(cfg.fail_on, FailOn::Warning);
    assert_eq!(cfg.min_score, Some(80));
    assert_eq!(cfg.categories, Some(vec![Category::Temporal]));
    assert_eq!(cfg.disabled_checks, vec!["temporal.gap".to_string()]);
    assert_eq!(
        cfg.severity_overrides.get("temporal.clock-skew"),
        Some(&Severity::Warning)
    );
}

#[test]
fn empty_config_is_the_default() {
    let cfg = CheckConfig::from_toml("").unwrap();
    assert_eq!(cfg.fail_on, FailOn::Error);
    assert!(cfg.categories.is_none());
}

#[test]
fn unknown_keys_are_rejected() {
    assert!(CheckConfig::from_toml("nonsense_key = 1").is_err());
}

#[test]
fn min_score_out_of_range_is_rejected() {
    assert!(CheckConfig::from_toml("min_score = 101").is_err());
    // The valid boundary is accepted.
    assert_eq!(
        CheckConfig::from_toml("min_score = 100").unwrap().min_score,
        Some(100)
    );
}

#[test]
fn unknown_check_id_in_config_is_rejected() {
    let engine = veridex_core::checks::default_engine().unwrap();
    let known = engine.check_ids();

    // A typo in disabled_checks must be rejected, not silently ignored.
    let cfg = CheckConfig::from_toml("disabled_checks = [\"temporal.clock-skwe\"]").unwrap();
    let err = cfg.validate_check_ids(known.clone()).unwrap_err();
    assert!(
        err.to_string().contains("temporal.clock-skwe"),
        "error must name the offending id: {err}"
    );

    // A typo in a severity override key is likewise rejected.
    let cfg2 =
        CheckConfig::from_toml("[severity_overrides]\n\"nope.not-real\" = \"warning\"\n").unwrap();
    assert!(cfg2.validate_check_ids(known.clone()).is_err());

    // A config that only references real checks validates cleanly.
    let cfg3 = CheckConfig::from_toml(
        "disabled_checks = [\"temporal.gap\"]\nonly_checks = [\"temporal.clock-skew\"]\n",
    )
    .unwrap();
    assert!(cfg3.validate_check_ids(known).is_ok());
}

#[test]
fn example_config_parses_and_references_only_real_checks() {
    // docs/veridex.toml.example is the copy-paste starting point; guard it against drifting from the
    // real config surface and check catalog. Path is relative to this crate's manifest.
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/veridex.toml.example"
    );
    let text = std::fs::read_to_string(path).expect("example config is readable");

    // It parses cleanly: valid TOML, no unknown keys (deny_unknown_fields).
    let cfg = CheckConfig::from_toml(&text).expect("example config parses");
    let engine = veridex_core::checks::default_engine().unwrap();
    cfg.validate_check_ids(engine.check_ids())
        .expect("active ids are real");

    // Every check-id-shaped token anywhere in the file — including the commented-out examples — must
    // name a real check, so the sample can't advertise an id the catalog no longer has.
    let known: std::collections::BTreeSet<&str> = engine.check_ids().into_iter().collect();
    for quoted in text.split('"').skip(1).step_by(2) {
        let looks_like_id = quoted.contains('.')
            && quoted
                .chars()
                .all(|c| c.is_ascii_lowercase() || c == '.' || c == '-');
        if looks_like_id {
            assert!(
                known.contains(quoted),
                "example config references `{quoted}`, which is not a registered check id"
            );
        }
    }
}

#[test]
fn category_selection_scopes_the_run() {
    let cfg = CheckConfig::from_toml("categories = [\"temporal\"]").unwrap();
    let v = run(&skewed(), &cfg.to_run_config());
    // Only temporal checks ran; provenance findings (a different category) are absent. The one
    // non-temporal finding permitted is the run disclosing its own narrowed scope, which is emitted
    // by the engine rather than by a catalog check precisely so config cannot suppress it.
    assert!(v
        .findings
        .iter()
        .all(|f| f.check_id.starts_with("temporal.")
            || f.check_id == veridex_core::engine::SCOPE_CHECK_ID));
    assert!(v.findings.iter().any(|f| f.code == "TEMPORAL.CLOCK_SKEW"));
    assert!(v.findings.iter().any(|f| f.code == "SCOPE.NARROWED"));
}

#[test]
fn tolerances_parse_resolve_and_validate() {
    // Provided values resolve; unset ones fall back to the defaults.
    let cfg = CheckConfig::from_toml(
        "[tolerances]\nclock_skew_ms = 250\nstart_offset_ms = 120\nend_offset_ms = 90\n\
         rate_deviation = 0.2\ngap_factor = 5\njitter_cv = 0.8\nepisode_duration_factor = 6\n\
         saturation_fraction = 0.7\nsaturation_min_samples = 50\noutlier_z = 6\n\
         sequence_drop_fraction = 0.2\nego_max_speed_mps = 40\n",
    )
    .expect("parses");
    let rc = cfg.to_run_config();
    assert_eq!(rc.tolerances.clock_skew_ns, 250_000_000);
    assert_eq!(rc.tolerances.start_offset_ns, 120_000_000);
    assert_eq!(rc.tolerances.end_offset_ns, 90_000_000);
    assert_eq!(rc.tolerances.rate_deviation, 0.2);
    assert_eq!(rc.tolerances.gap_factor, 5.0);
    assert_eq!(rc.tolerances.jitter_cv, 0.8);
    assert_eq!(rc.tolerances.episode_duration_factor, 6.0);
    assert_eq!(rc.tolerances.saturation_fraction, 0.7);
    assert_eq!(rc.tolerances.saturation_min_samples, 50);
    assert_eq!(rc.tolerances.outlier_z, 6.0);
    assert_eq!(rc.tolerances.sequence_drop_fraction, 0.2);
    assert_eq!(rc.tolerances.ego_max_speed_mps, 40.0);

    // Unset time tolerances fall back to the 50 ms default.
    let defaults = CheckConfig::from_toml("[tolerances]\nclock_skew_ms = 250\n")
        .expect("parses")
        .to_run_config();
    assert_eq!(defaults.tolerances.start_offset_ns, 50_000_000);
    assert_eq!(defaults.tolerances.end_offset_ns, 50_000_000);
    // An unset episode-duration factor falls back to the 10x default.
    assert_eq!(defaults.tolerances.episode_duration_factor, 10.0);

    // Invalid values are rejected, not silently ignored.
    assert!(CheckConfig::from_toml("[tolerances]\nclock_skew_ms = -1\n").is_err());
    assert!(CheckConfig::from_toml("[tolerances]\nend_offset_ms = -1\n").is_err());
    assert!(CheckConfig::from_toml("[tolerances]\ngap_factor = 0\n").is_err());
    assert!(CheckConfig::from_toml("[tolerances]\nrate_deviation = -0.5\n").is_err());
    assert!(CheckConfig::from_toml("[tolerances]\njitter_cv = -0.1\n").is_err());
    // A duration factor of 1.0 or less would flag every episode — rejected.
    assert!(CheckConfig::from_toml("[tolerances]\nepisode_duration_factor = 1.0\n").is_err());
    assert!(CheckConfig::from_toml("[tolerances]\nepisode_duration_factor = 0.5\n").is_err());
    // A saturation fraction must be within (0.0, 1.0]: 0 flags everything, >1 is unreachable.
    assert!(CheckConfig::from_toml("[tolerances]\nsaturation_fraction = 0\n").is_err());
    assert!(CheckConfig::from_toml("[tolerances]\nsaturation_fraction = 1.5\n").is_err());
    // An unset saturation fraction falls back to the 0.5 default.
    assert_eq!(defaults.tolerances.saturation_fraction, 0.5);
    assert_eq!(defaults.tolerances.saturation_min_samples, 20);
    // Below 1σ the Chebyshev bound says nothing, so every stream would be flagged — rejected.
    assert!(CheckConfig::from_toml("[tolerances]\noutlier_z = 1.0\n").is_err());
    assert!(CheckConfig::from_toml("[tolerances]\noutlier_z = -3\n").is_err());
    // A drop fraction of 1.0 could never be exceeded; a negative one flags everything.
    assert!(CheckConfig::from_toml("[tolerances]\nsequence_drop_fraction = 1.0\n").is_err());
    assert!(CheckConfig::from_toml("[tolerances]\nsequence_drop_fraction = -0.1\n").is_err());
    // A zero or negative speed limit would call every step a teleport.
    assert!(CheckConfig::from_toml("[tolerances]\nego_max_speed_mps = 0\n").is_err());
    assert_eq!(defaults.tolerances.outlier_z, 10.0);
    assert_eq!(defaults.tolerances.sequence_drop_fraction, 0.05);
    assert_eq!(defaults.tolerances.ego_max_speed_mps, 100.0);
}

#[test]
fn the_verdict_records_the_tolerances_it_ran_with() {
    // Reproducibility: a configured tolerance is snapshotted into the verdict's effective config.
    let cfg = CheckConfig::from_toml("[tolerances]\nclock_skew_ms = 250\n").unwrap();
    let v = run(&skewed(), &cfg.to_run_config());
    assert_eq!(v.effective_config.tolerances.clock_skew_ns, 250_000_000);
    assert_eq!(v.effective_config.tolerances.gap_factor, 3.0); // default carried through
}

#[test]
fn a_loose_clock_skew_tolerance_suppresses_the_skew_finding() {
    // The skewed dataset drifts 500 ms; the default 50 ms tolerance flags it.
    let strict = CheckConfig::from_toml("").unwrap();
    let v = run(&skewed(), &strict.to_run_config());
    assert!(v.findings.iter().any(|f| f.code == "TEMPORAL.CLOCK_SKEW"));

    // Raising the tolerance above the drift makes it clean — the configured threshold took effect.
    let loose = CheckConfig::from_toml("[tolerances]\nclock_skew_ms = 800\n").unwrap();
    let v2 = run(&skewed(), &loose.to_run_config());
    assert!(v2.findings.iter().all(|f| f.code != "TEMPORAL.CLOCK_SKEW"));
}

#[test]
fn a_loose_end_offset_tolerance_suppresses_the_end_offset_finding() {
    // Two streams on one shared clock, aligned at the start but one ending 500 ms after the other.
    let tail_misaligned = || Dataset {
        id: "t".into(),
        calibration: None,
        metadata: vec![],
        provenance: vec![],
        episodes: vec![Episode {
            index: 0,
            start_ts: None,
            end_ts: None,
            streams: vec![
                stream("cam", "wall", &[0, 1_000_000_000]),
                stream("arm", "wall", &[0, 1_500_000_000]),
            ],
            task: None,
            labels: vec![],
            ego_poses: None,
            ego_frame: None,
            declared_frame_count: None,
        }],
    };

    // The default 50 ms tolerance flags the 500 ms tail misalignment.
    let strict = CheckConfig::from_toml("").unwrap();
    let v = run(&tail_misaligned(), &strict.to_run_config());
    assert!(v.findings.iter().any(|f| f.code == "TEMPORAL.END_OFFSET"));

    // Raising end_offset_ms above the misalignment suppresses it — the configured threshold applied.
    let loose = CheckConfig::from_toml("[tolerances]\nend_offset_ms = 800\n").unwrap();
    let v2 = run(&tail_misaligned(), &loose.to_run_config());
    assert!(v2.findings.iter().all(|f| f.code != "TEMPORAL.END_OFFSET"));
}

#[test]
fn severity_override_downgrades_clock_skew() {
    let cfg =
        CheckConfig::from_toml("[severity_overrides]\n\"temporal.clock-skew\" = \"warning\"\n")
            .unwrap();
    let v = run(&skewed(), &cfg.to_run_config());
    let skew = v
        .findings
        .iter()
        .find(|f| f.code == "TEMPORAL.CLOCK_SKEW")
        .unwrap();
    assert_eq!(skew.severity, Severity::Warning);
    // With the error downgraded and no other errors, the run no longer fails.
    assert_ne!(v.status, veridex_core::Status::Fail);
}

/// The effective settings a parsed config resolves to, with no flags, environment or profile.
fn settings_for(file: &veridex_core::CheckConfig) -> Vec<veridex_core::effective::Setting> {
    let empty = std::collections::BTreeSet::new();
    veridex_core::effective::settings(&veridex_core::effective::Inputs {
        config_path: None,
        file,
        from_env: &empty,
        profile: None,
        tolerances: veridex_core::Tolerances::default(),
        fail_on: veridex_core::FailOn::Error,
        fail_on_from_flag: false,
        min_score: None,
        min_score_from_flag: false,
    })
}

#[test]
fn a_setting_written_in_the_file_is_attributed_to_the_file_even_at_its_default() {
    // The effective configuration answers "was this run configured, and by whom" — and it is signed
    // into every certificate. Three settings have no "unset" value to test for (`fail_on` defaults
    // to `error`, `disabled_checks` and `severity_overrides` to empty), so asking "does this differ
    // from the default?" answered a different question, and a file that wrote `fail_on = "error"`
    // had its own setting reported as `(default)`. An auditor could not tell a producer who chose
    // the default from one who never opened the file.
    let text = "fail_on = \"error\"\ndisabled_checks = []\ncategories = [\"structural\"]\n\n\
                [severity_overrides]\n";
    let file = veridex_core::CheckConfig::from_toml(text).expect("parses");
    let settings = settings_for(&file);
    let origin = |key: &str| {
        settings
            .iter()
            .find(|s| s.key == key)
            .map(|s| format!("{:?}", s.origin))
            .unwrap_or_else(|| panic!("no `{key}` setting"))
    };
    for key in [
        "fail_on",
        "disabled_checks",
        "severity_overrides",
        "categories",
    ] {
        assert_eq!(
            origin(key),
            "ConfigFile",
            "`{key}` was written in the file and must be attributed to it"
        );
    }
    // And a key the file did not carry is still a default, so the attribution is a signal.
    assert_eq!(origin("min_score"), "Default");
    assert_eq!(origin("only_checks"), "Default");
}

#[test]
fn an_explicitly_empty_selection_reads_as_none_not_as_a_blank() {
    // `only_checks = []` runs *no* checks — a very different run from "all" — and it rendered as an
    // empty cell, which says neither.
    let file = veridex_core::CheckConfig::from_toml("only_checks = []\ncategories = []\n")
        .expect("parses");
    let settings = settings_for(&file);
    for key in ["only_checks", "categories"] {
        let value = settings
            .iter()
            .find(|s| s.key == key)
            .map(|s| s.value.clone())
            .unwrap_or_default();
        assert_eq!(value, "none", "`{key}` reads as `{value}`");
    }
}

#[test]
fn every_configurable_key_is_documented_in_the_example() {
    // `docs/veridex.toml.example` is where a reader learns a key exists — the README points at it
    // for the environment twins too, and `--print-config` names keys without saying they can be set.
    // A tolerance added to the parser and not to the example is a knob nobody can find, and nothing
    // held the two together. The source is walked rather than reflected over, the way this repo's
    // other source-walking guards do, because Rust has no field reflection.
    let source = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/config.rs"))
        .expect("config.rs is readable");
    let example = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/veridex.toml.example"
    ))
    .expect("the example is readable");

    // The `pub <name>:` fields of one struct.
    let fields_of = |struct_name: &str| -> Vec<String> {
        let start = source
            .find(&format!("pub struct {struct_name} {{"))
            .unwrap_or_else(|| panic!("`{struct_name}` is declared in config.rs"));
        let body = &source[start..];
        let end = body.find("\n}").expect("the struct closes");
        body[..end]
            .lines()
            .filter_map(|l| l.trim().strip_prefix("pub "))
            .filter_map(|l| l.split_once(": "))
            .map(|(name, _)| name.to_string())
            .collect()
    };

    let tolerances = fields_of("TolerancesConfig");
    assert!(tolerances.len() >= 13, "found {tolerances:?}");
    for key in &tolerances {
        assert!(
            example.contains(key.as_str()),
            "`tolerances.{key}` is settable and docs/veridex.toml.example never names it"
        );
        // And its environment twin, which is the key upper-cased.
        let twin = format!("VERIDEX_TOLERANCE_{}", key.to_uppercase());
        assert!(
            example.contains("VERIDEX_TOLERANCE_"),
            "the example must document the tolerance environment pattern ({twin})"
        );
    }

    // The top-level keys, minus the one that is not a setting.
    let top: Vec<String> = fields_of("CheckConfig")
        .into_iter()
        .filter(|k| k != "keys_present")
        .collect();
    assert!(top.len() >= 6, "found {top:?}");
    for key in &top {
        assert!(
            example.contains(key.as_str()),
            "`{key}` is settable and docs/veridex.toml.example never names it"
        );
    }

    // Every environment variable the merge layer honors.
    for line in source.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("(\"VERIDEX_") else {
            continue;
        };
        let Some(name) = rest.split('"').next() else {
            continue;
        };
        let var = format!("VERIDEX_{name}");
        assert!(
            example.contains(&var),
            "`{var}` changes a run and docs/veridex.toml.example never names it"
        );
    }
}

/// Every tolerance reaches the two places the compiler cannot check.
///
/// Adding a configurable threshold touches several places, and most of them the compiler does catch:
/// the field on `Tolerances`, the field on `TolerancesConfig`, its `resolve()`, and — verified by
/// deleting one and watching `E0063` — `profile.rs`'s `pick!` list, which builds a `Tolerances`
/// literal and so cannot omit a field. `docs/veridex.toml.example` and the `VERIDEX_TOLERANCE_*`
/// twins have guards of their own (`every_configurable_key_is_documented_in_the_example`, and
/// `config_env.rs`).
///
/// Two places fail silently, and neither had anything watching it:
///
/// - `effective.rs`'s table — a field left out is never printed by `--print-config`, so the one
///   command for "what will this run actually use" answers incompletely.
/// - `report.rs::tolerance_departures` — a field left out is **not disclosed as a narrowing**, which
///   is the one that matters: loosening it would then not raise `SCOPE.NARROWED`, and `--min-score`
///   would gate on a run that measured the data less hard than the catalog asks. Refusing exactly
///   that is why the score gate exists.
///
/// Source-walked rather than reflected over, the way this repo's other source guards are, because
/// Rust has no field reflection.
#[test]
fn every_tolerance_reaches_the_printout_and_the_narrowing_disclosure() {
    let read = |rel: &str| {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{} is readable: {e}", path.display()))
    };
    let engine = read("src/engine.rs");
    let effective = read("src/effective.rs");
    // Whitespace-collapsed: rustfmt wraps a long `departure!(` call so the macro and its first
    // argument land on different lines, and a line-bound match reads that as an absent field.
    let report = read("src/report.rs")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    // The `pub <name>: <type>,` fields of `Tolerances`.
    let start = engine
        .find("pub struct Tolerances {")
        .expect("`Tolerances` is declared in engine.rs");
    let body = &engine[start..];
    let fields: Vec<&str> = body[..body.find("\n}").expect("the struct closes")]
        .lines()
        .filter_map(|l| l.trim().strip_prefix("pub "))
        .filter_map(|l| l.split_once(": "))
        .map(|(name, _)| name)
        .collect();
    assert!(
        fields.len() >= 15,
        "expected the tolerance fields, found {fields:?}"
    );

    for field in &fields {
        // `--print-config` renames the nanosecond fields to milliseconds for display, and that is
        // the only rewriting it does.
        let displayed = field.strip_suffix("_ns").map(|s| format!("{s}_ms"));
        let shown = effective.contains(&format!("\"{field}\""))
            || displayed.is_some_and(|d| effective.contains(&format!("\"{d}\"")));
        assert!(
            shown,
            "`{field}` is missing from `effective.rs`'s table, so `--print-config` never prints it"
        );
        assert!(
            report.contains(&format!("departure!( {field},"))
                || report.contains(&format!("departure!({field},")),
            "`{field}` is missing from `report.rs::tolerance_departures`, so loosening it is not \
             disclosed as a narrowing and `--min-score` would gate a run that measured less"
        );
    }
}

#[test]
fn a_tolerance_of_zero_is_accepted_and_a_negative_one_is_not() {
    // The time offsets, the rate deviation and the jitter CV are *non-negative*, not positive: zero
    // is a real setting — "allow no deviation at all" — and a negative one is a mistake that would
    // silently disable the check that guards on it. The sweep found no test at zero.
    for setting in [
        "clock_skew_ms",
        "start_offset_ms",
        "end_offset_ms",
        "rate_deviation",
        "jitter_cv",
    ] {
        assert!(
            CheckConfig::from_toml(&format!("[tolerances]\n{setting} = 0\n")).is_ok(),
            "{setting} = 0 means tolerate nothing, which is a setting a strict rig wants"
        );
        let err = CheckConfig::from_toml(&format!("[tolerances]\n{setting} = -1\n"))
            .expect_err("a negative tolerance is not a tolerance");
        assert!(err.to_string().contains(setting), "{err}");
    }
}

#[test]
fn a_threshold_exactly_at_the_edge_of_its_range_is_accepted_or_refused_as_documented() {
    // Each of these validators states a range in prose and in its error message, and the sweep found
    // that no test checked the ends. A fraction of 1.0 means "every sample", which is a legitimate
    // setting; 0.0 means the check can never fire, which is a configuration mistake rather than a
    // threshold, so it is refused by name. The error message is the user's only account of the
    // range, so it is asserted here too.
    let parses = |toml: &str| CheckConfig::from_toml(toml);

    // `saturation_fraction`: (0.0, 1.0] — the whole range is a fraction of samples.
    assert!(
        parses("[tolerances]\nsaturation_fraction = 1.0\n").is_ok(),
        "a fraction of 1.0 is every sample, which is a real setting"
    );
    for bad in ["0.0", "1.000001", "-0.5"] {
        let err = parses(&format!("[tolerances]\nsaturation_fraction = {bad}\n"))
            .expect_err("outside the range");
        assert!(
            err.to_string().contains("saturation_fraction"),
            "the refusal names the setting: {err}"
        );
    }

    // `episode_duration_factor`: strictly greater than 1.0, because 1.0 flags every episode that is
    // not exactly median-length (the check treats it as disabled; the config refuses it outright).
    assert!(parses("[tolerances]\nepisode_duration_factor = 1.000001\n").is_ok());
    for bad in ["1.0", "0.5"] {
        assert!(
            parses(&format!("[tolerances]\nepisode_duration_factor = {bad}\n")).is_err(),
            "`{bad}` is not greater than 1.0"
        );
    }

    // `gap_factor` and `ego_max_speed_mps`: finite and positive, so the smallest positive float is
    // in and zero is out.
    for setting in ["gap_factor", "ego_max_speed_mps"] {
        assert!(
            parses(&format!("[tolerances]\n{setting} = 0.000001\n")).is_ok(),
            "{setting} just above zero is positive"
        );
        assert!(
            parses(&format!("[tolerances]\n{setting} = 0.0\n")).is_err(),
            "{setting} = 0 is not"
        );
    }

    // `sequence_drop_fraction` and `gnss_unfixed_fraction`: [0.0, 1.0) — a *drop* fraction of zero
    // is meaningful ("report any loss at all"), and 1.0 is not, because a stream cannot lose every
    // message and still be a stream.
    for setting in ["sequence_drop_fraction", "gnss_unfixed_fraction"] {
        assert!(
            parses(&format!("[tolerances]\n{setting} = 0.0\n")).is_ok(),
            "{setting} = 0 reports any loss at all"
        );
        assert!(
            parses(&format!("[tolerances]\n{setting} = 1.0\n")).is_err(),
            "{setting} = 1 would never fire"
        );
    }
}

#[test]
fn a_declared_stream_offset_is_printed_with_its_origin() {
    // `--print-config` is where an operator checks what a run will apply; a declaration that
    // silences a warning must be visible there, attributed to the file that made it.
    let row = |file: &veridex_core::CheckConfig| {
        settings_for(file)
            .into_iter()
            .find(|s| s.key == "stream_offsets_ms")
            .expect("the table is a printed setting")
    };
    let none = row(&veridex_core::CheckConfig::default());
    assert_eq!(
        (none.value.as_str(), format!("{:?}", none.origin).as_str()),
        ("none", "Default")
    );
    let declared = row(&veridex_core::CheckConfig::from_toml(
        "[stream_offsets_ms]\n\"/cam\" = 80\nlidar = -12.5\n",
    )
    .expect("parses"));
    assert_eq!(declared.value, "/cam=80, lidar=-12.5");
    assert_eq!(format!("{:?}", declared.origin), "ConfigFile");
}
