"""CLI ⇄ Python parity test (design D1).

The Python bindings must produce verdicts, trust scores, and content hashes identical to the
`veridex` CLI. Run after building the extension with maturin:

    maturin develop -m crates/veridex-py/Cargo.toml
    python -m pytest crates/veridex-py/tests/test_parity.py

or, without maturin, point PYTHONPATH at a directory containing the built extension renamed to
`veridex.so` (see the repo README). VERIDEX_BIN may override the CLI binary path.
"""

import json
import os
import subprocess
import sys

import veridex  # the built extension module


def _demo_dataset(tmp_path):
    """Generate a demo MCAP via the workspace example; return its path."""
    out = tmp_path / "demo.mcap"
    subprocess.run(
        ["cargo", "run", "-q", "-p", "veridex-demo", "--example", "make_demo_mcap", "--", str(out)],
        check=True,
    )
    return out


def _cli_check_json(path):
    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")
    result = subprocess.run(
        [binary, "check", "--json", str(path)],
        capture_output=True,
        text=True,
    )
    # `check` exits non-zero on a fail verdict; that is expected, parse stdout regardless.
    return json.loads(result.stdout)


def test_cli_and_python_agree(tmp_path):
    dataset = _demo_dataset(tmp_path)

    py = json.loads(veridex.check(str(dataset)))
    cli = _cli_check_json(dataset)

    assert py == cli, "Python and CLI must produce identical reports"
    assert veridex.content_hash(str(dataset)) == py["verdict"]["cdm_content_hash"]
    assert py["trust_score"]["rubric_version"] == "v1"


def _cli_inspect_json(path):
    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")
    result = subprocess.run(
        [binary, "inspect", "--json", str(path)],
        capture_output=True,
        text=True,
        check=True,
    )
    return json.loads(result.stdout)


def test_cli_and_python_inspect_agree(tmp_path):
    dataset = _demo_dataset(tmp_path)

    py = json.loads(veridex.inspect(str(dataset)))
    cli = _cli_inspect_json(dataset)

    assert py == cli, "Python and CLI must produce identical CDM inspection"


def _cli_catalog_json():
    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")
    result = subprocess.run(
        [binary, "checks", "--json"],
        capture_output=True,
        text=True,
        check=True,
    )
    return json.loads(result.stdout)


def test_cli_and_python_catalog_agree():
    py = json.loads(veridex.catalog())
    cli = _cli_catalog_json()

    assert py == cli, "Python and CLI must expose the identical check catalog"
    # Sanity: the catalog is non-empty and every entry carries the documented fields.
    assert py, "catalog must not be empty"
    for check in py:
        assert {
            "id",
            "category",
            "default_severity",
            "scope",
            "finding_codes",
            "abstention_codes",
        } <= check.keys()

    # `abstention_codes` says which of a check's codes mean "I could not measure this" rather than
    # "I measured this and it is wrong". A Python consumer summarizing a run needs that distinction
    # for the same reason the trust label does: a clean run and an unmeasured one produce the same
    # silence. It is a subset of the codes the same check declares.
    declared = [c for c in py if c["abstention_codes"]]
    assert declared, "the catalog declares abstentions; an empty set here means they stopped flowing"
    for check in declared:
        assert set(check["abstention_codes"]) <= set(check["finding_codes"]), (
            f"{check['id']} declares an abstention that is not one of its finding codes"
        )


def _cli_provenance_json(path, emit):
    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")
    result = subprocess.run(
        [binary, "provenance", str(path), "--emit", emit],
        capture_output=True,
        text=True,
        check=True,
    )
    return json.loads(result.stdout)


def test_cli_and_python_provenance_agree(tmp_path):
    dataset = _demo_dataset(tmp_path)
    for emit in ("croissant", "prov"):
        py = json.loads(veridex.provenance(str(dataset), emit))
        cli = _cli_provenance_json(dataset, emit)
        assert py == cli, f"Python and CLI provenance must agree for emit={emit}"


def test_cli_and_python_diff_agree(tmp_path):
    old = str(tmp_path / "old.json")
    new = str(tmp_path / "new.json")
    old_json = '{"verdict":{"findings":[{"code":"A","severity":"error","message":"m"}]},"trust_score":{"score":80}}'
    new_json = '{"verdict":{"findings":[{"code":"A","severity":"error","message":"m"},{"code":"B","severity":"warning","message":"m"}]},"trust_score":{"score":70}}'
    with open(old, "w") as f:
        f.write(old_json)
    with open(new, "w") as f:
        f.write(new_json)

    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")
    cli = json.loads(
        subprocess.run(
            [binary, "diff", "--json", old, new],
            capture_output=True,
            text=True,
            check=True,
        ).stdout
    )
    py = json.loads(veridex.diff(old_json, new_json))
    assert py == cli, "Python and CLI diff must agree"


def test_cli_and_python_certify_and_verify_agree(tmp_path):
    dataset = _demo_dataset(tmp_path)
    secret = "01" * 32  # a 32-byte Ed25519 seed as hex
    ts = "1700000000"  # fixed timestamp so both sides sign the identical certificate

    # Ed25519 signing is deterministic: same key + same certificate bytes → identical signature.
    py_cert = veridex.certify(str(dataset), secret, ts)

    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")
    keyfile = tmp_path / "issuer"
    keyfile.write_text(secret + "\n")
    out = tmp_path / "cert.json"
    # `certify` exits with the verdict's own code (the demo carries a clock-skew error, so 20): a
    # certificate attests a verdict, including a failing one, and the exit code says which. It still
    # writes the certificate — that is the document being compared here.
    result = subprocess.run(
        [binary, "certify", str(dataset), "--key", str(keyfile), "--timestamp", ts, "--out", str(out)],
        capture_output=True,
        text=True,
    )
    assert result.returncode == 20, f"certify must report the verdict it signed: {result.stderr}"
    assert json.loads(py_cert) == json.loads(out.read_text()), "Python and CLI must issue the identical certificate"

    # Python verify accepts the certificate against the same dataset and a trusted issuer key.
    public = veridex.keygen()[1]  # a different key, to prove the trust check bites
    result = json.loads(veridex.verify(py_cert, str(dataset), allow_any_issuer=True))
    assert result["verified"] is True
    assert result["issuer_verified"] is False
    assert public  # (the untrusted-key rejection is asserted below)

    # Without a trusted issuer and without opting out, verify refuses rather than implying trust.
    try:
        veridex.verify(py_cert, str(dataset))
    except ValueError:
        pass
    else:
        raise AssertionError("verify must demand a trust decision about the issuer")

    # A certificate signed by a different issuer key is rejected.
    try:
        veridex.verify(py_cert, str(dataset), "00" * 32)
    except ValueError:
        pass
    else:
        raise AssertionError("verify must reject an untrusted issuer key")


def test_cli_and_python_readiness_certificates_agree(tmp_path):
    """A profiled certificate must be byte-identical across surfaces, and verify the same way."""
    dataset = _demo_dataset(tmp_path)
    secret = "01" * 32
    ts = "1700000000"

    py_cert = veridex.certify(str(dataset), secret, ts, None, "world-model-ready")

    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")
    keyfile = tmp_path / "issuer"
    keyfile.write_text(secret + "\n")
    out = tmp_path / "cert.json"
    result = subprocess.run(
        [binary, "certify", str(dataset), "--key", str(keyfile), "--timestamp", ts,
         "--out", str(out), "--profile", "world-model-ready"],
        capture_output=True,
        text=True,
    )
    assert result.returncode == 20, f"certify must report the verdict it signed: {result.stderr}"
    assert json.loads(py_cert) == json.loads(out.read_text()), "profiled certificates must match"

    # Verification summaries must match too, readiness block included.
    py_verified = json.loads(veridex.verify(py_cert, str(dataset), allow_any_issuer=True))
    cli_verified = json.loads(
        subprocess.run(
            [binary, "verify", str(dataset), "--certificate", str(out), "--allow-any-issuer", "--json"],
            capture_output=True,
            text=True,
            check=True,
        ).stdout
    )
    assert py_verified == cli_verified, "Python and CLI verification summaries must agree"
    assert py_verified["readiness"]["profile"] == "world-model-ready"

    # An unknown profile is an error on both sides, never a silently unprofiled certificate.
    try:
        veridex.certify(str(dataset), secret, ts, None, "nope")
    except ValueError:
        pass
    else:
        raise AssertionError("certify must reject an unknown profile")


def test_python_keygen_certify_verify_roundtrip(tmp_path):
    dataset = _demo_dataset(tmp_path)
    secret, public = veridex.keygen()
    assert len(secret) == 64 and len(public) == 64

    cert = veridex.certify(str(dataset), secret)
    # The certificate verifies against the dataset and the generated public key.
    result = json.loads(veridex.verify(cert, str(dataset), public))
    assert result["verified"] is True
    assert result["issuer_verified"] is True
    assert result["key_id"] == public



def _demo_lerobot(tmp_path):
    """Generate a demo LeRobot v3 dataset — the format with an episode axis to sample along."""
    out = tmp_path / "lerobot"
    subprocess.run(
        [
            "cargo", "run", "-q", "-p", "veridex-demo",
            "--example", "make_demo_lerobot", "--", str(out), "clean",
        ],
        check=True,
    )
    return out


def test_cli_and_python_sampled_checks_agree(tmp_path):
    """A sampled run must be identical across the front-ends, coverage note included."""
    dataset = _demo_lerobot(tmp_path)
    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")

    for py_kwargs, cli_flags in (
        ({"sample_episodes": 1}, ["--sample-episodes", "1"]),
        ({"sample_fraction": 0.5, "sample_seed": 7}, ["--sample-fraction", "0.5", "--sample-seed", "7"]),
    ):
        py = json.loads(veridex.check(str(dataset), **py_kwargs))
        result = subprocess.run(
            [binary, "check", "--json", str(dataset), *cli_flags],
            capture_output=True,
            text=True,
        )
        cli = json.loads(result.stdout)
        assert py == cli, f"sampled reports must agree for {cli_flags}"
        assert py["verdict"]["coverage"]["kind"] == "sample"

    # And a full check says nothing about coverage beyond being full.
    assert json.loads(veridex.check(str(dataset)))["verdict"]["coverage"]["kind"] == "full"


def test_python_rejects_the_same_sampling_mistakes_the_cli_does(tmp_path):
    dataset = _demo_lerobot(tmp_path)
    for kwargs in (
        {"sample_episodes": 1, "sample_fraction": 0.5},
        {"sample_seed": 3},
        {"sample_episodes": 0},
        {"sample_fraction": 0.0},
        {"sample_fraction": 1.5},
    ):
        try:
            veridex.check(str(dataset), **kwargs)
        except ValueError:
            continue
        raise AssertionError(f"{kwargs} must be refused, not silently ignored")


def test_cli_and_python_metadata_only_checks_agree(tmp_path):
    """A metadata-only run must be identical across the front-ends, coverage note included."""
    dataset = _demo_lerobot(tmp_path)
    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")

    py = json.loads(veridex.check(str(dataset), metadata_only=True))
    result = subprocess.run(
        [binary, "check", "--json", str(dataset), "--metadata-only"],
        capture_output=True,
        text=True,
    )
    cli = json.loads(result.stdout)
    assert py == cli, "metadata-only reports must agree across the front-ends"
    assert py["verdict"]["coverage"]["kind"] == "metadata_only"

    # inspect too: the same manifest-derived CDM, with no frames in it.
    py_cdm = json.loads(veridex.inspect(str(dataset), metadata_only=True))
    result = subprocess.run(
        [binary, "inspect", "--json", str(dataset), "--metadata-only"],
        capture_output=True,
        text=True,
    )
    assert py_cdm == json.loads(result.stdout)
    assert py_cdm["schema"] == "veridex.inspect/1"
    # The CDM sits under `dataset`, beside what the run actually covered — the whole point of a
    # metadata-only inspect is that those two are read together.
    assert py_cdm["coverage"]["kind"] == "metadata_only"
    assert py_cdm["dataset"]["episodes"], "the declared episodes are still present"
    assert py_cdm["dataset"]["episodes"][0]["streams"][0]["frames"] == []


def test_python_refuses_a_metadata_only_sample(tmp_path):
    """The two partial coverages cannot both ride in one verdict, so asking for both is an error."""
    dataset = _demo_lerobot(tmp_path)
    try:
        veridex.check(str(dataset), metadata_only=True, sample_episodes=1)
    except ValueError:
        return
    raise AssertionError("a metadata-only sample must be refused, not silently resolved")


def test_diff_refuses_a_file_that_is_not_a_report():
    """The CLI has always refused a non-report; this binding did not, so a truncated artifact
    diffed as "every finding resolved, no regression" -- silence from a file that was never a
    report, read as a clean bill of health."""
    full = json.dumps({
        "schema": "veridex.report/1",
        "verdict": {"findings": [{"code": "X", "severity": "error"}]},
        "trust_score": {"score": 50},
    })
    truncated = json.dumps({"schema": "veridex.report/1"})

    try:
        veridex.diff(full, truncated)
    except ValueError as e:
        assert "not a Veridex report" in str(e), str(e)
    else:
        raise AssertionError("a truncated artifact must not diff as findings resolved")

    # And a real pair still diffs.
    assert json.loads(veridex.diff(full, full))["unchanged_count"] == 1


def test_cli_and_python_effective_config_agree(tmp_path):
    """The effective configuration — every value and the layer it came from — must be one document.

    The CLI reads a `veridex.toml` off disk and Python is handed its text, so the two legitimately
    disagree about the file's *name*; everything they say about what the config *means* must match.
    """
    config = tmp_path / "veridex.toml"
    config.write_text(
        "fail_on = 'warning'\n"
        "min_score = 70\n"
        "disabled_checks = ['semantic.task-quality']\n"
        "\n[tolerances]\n"
        "clock_skew_ms = 50.0\n"
        "gap_factor = 2.0\n"
    )

    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")
    cli = json.loads(
        subprocess.run(
            [
                binary, "check", "--print-config", "--json",
                "--config", str(config),
                "--profile", "world-model-ready",
                "--min-score", "90",
            ],
            capture_output=True,
            text=True,
            check=True,
        ).stdout
    )
    py = json.loads(
        veridex.effective_config(
            config=config.read_text(), profile="world-model-ready", min_score=90
        )
    )

    assert py["settings"] == cli["settings"], "Python and CLI must resolve a config identically"
    assert py["schema"] == cli["schema"] == "veridex.config/1"
    assert py["profile"] == cli["profile"] == "world-model-ready"

    settings = {s["key"]: s for s in py["settings"]}
    # The flag beats the file, the profile beats the file, and each says so.
    assert settings["min_score"]["value"] == "90"
    assert settings["min_score"]["origin"] == "flag"
    assert settings["tolerances.clock_skew_ms"]["value"] == "20"
    assert settings["tolerances.clock_skew_ms"]["origin"] == "profile"
    assert settings["tolerances.gap_factor"]["origin"] == "config-file"
    assert settings["tolerances.jitter_cv"]["origin"] == "default"


def test_python_effective_config_reports_a_config_the_check_binding_refuses(tmp_path):
    """`veridex.check` refuses a config carrying `min_score`/`fail_on` — it cannot act on them.

    Reporting what a config *says* is a different job from running under it, and refusing here would
    make the one call that exists to explain a CI config unable to read a CI config.
    """
    text = "fail_on = 'warning'\nmin_score = 70\n"
    settings = {
        s["key"]: s for s in json.loads(veridex.effective_config(config=text))["settings"]
    }
    assert settings["fail_on"]["value"] == "warning"
    assert settings["fail_on"]["origin"] == "config-file"
    assert settings["min_score"]["value"] == "70"
    assert settings["min_score"]["origin"] == "config-file"


def test_cli_and_python_redacted_reports_agree(tmp_path):
    """A report prepared for sharing must be the same document from either front-end."""
    dataset = _demo_dataset(tmp_path)
    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")

    py = json.loads(veridex.check(str(dataset), redact=True))
    cli = json.loads(
        subprocess.run(
            [binary, "check", "--json", "--redact", str(dataset)],
            capture_output=True,
            text=True,
        ).stdout
    )
    assert py == cli, "redacted reports must agree across the front-ends"

    codes = [f["code"] for f in py["verdict"]["findings"]]
    assert "REPORT.REDACTED" in codes, "the redaction discloses itself"
    assert "TEMPORAL.CLOCK_SKEW" in codes, "the findings survive"
    assert "/camera/image" not in json.dumps(py), "a stream name leaked"

    # The verdict is the run's own: same hash, same score, same status as the unredacted report.
    plain = json.loads(veridex.check(str(dataset)))
    assert py["verdict"]["cdm_content_hash"] == plain["verdict"]["cdm_content_hash"]
    assert py["trust_score"]["score"] == plain["trust_score"]["score"]
    assert py["verdict"]["status"] == plain["verdict"]["status"]


def test_cli_and_python_labels_agree(tmp_path):
    """The label is what gets pasted into a dataset card; both front-ends must produce one text."""
    dataset = _demo_dataset(tmp_path)
    secret = "01" * 32
    ts = "1700000000"
    cert_json = veridex.certify(str(dataset), secret, ts)
    public = veridex.keygen()[1]  # a different key, to prove the trust check bites

    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")
    keyfile = tmp_path / "issuer"
    keyfile.write_text(secret + "\n")
    cert_path = tmp_path / "cert.json"
    cert_path.write_text(cert_json)
    cli = subprocess.run(
        [binary, "label", "--certificate", str(cert_path), "--allow-any-issuer"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    py = veridex.label(cert_json, allow_any_issuer=True)
    assert py == cli, "Python and CLI must render one label"
    assert "Veridex trust label" in py
    assert "statement of fact" in py
    assert "Issuer not verified" in py, "the caveat travels with the text"

    # A trust decision is required, and a wrong key is refused rather than labeled.
    try:
        veridex.label(cert_json)
    except ValueError:
        pass
    else:
        raise AssertionError("label must demand a trust decision about the issuer")
    try:
        veridex.label(cert_json, public_key_hex=public)
    except ValueError:
        pass
    else:
        raise AssertionError("a certificate from another issuer must not be labeled")


def test_cli_and_python_attestations_agree(tmp_path):
    """A signed attestation must be one document, and raise provenance identically."""
    dataset = _demo_lerobot(tmp_path)
    secret = "01" * 32
    ts = "1700000000"

    py_doc = veridex.attest(
        str(dataset), secret, {"clock": "ptp-grandmaster", "annotator": "dana"}, ts
    )

    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")
    keyfile = tmp_path / "producer"
    keyfile.write_text(secret + "\n")
    out = tmp_path / "a.json"
    subprocess.run(
        [
            binary, "attest", str(dataset),
            "--key", str(keyfile),
            "--set", "clock=ptp-grandmaster",
            "--set", "annotator=dana",
            "--out", str(out),
            "--timestamp", ts,
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    assert json.loads(py_doc) == json.loads(out.read_text()), "one attestation, both front-ends"

    # Applying it raises provenance coverage and leaves the dataset's identity alone.
    plain = json.loads(veridex.check(str(dataset)))
    attested = json.loads(veridex.check(str(dataset), attestation=py_doc))
    assert attested["trust_score"]["provenance_pct"] > plain["trust_score"]["provenance_pct"]
    assert attested["verdict"]["cdm_content_hash"] == plain["verdict"]["cdm_content_hash"]
    codes = [f["code"] for f in attested["verdict"]["findings"]]
    assert "PROVENANCE.ATTESTED" in codes, "the run says a signature is why"

    # The same document applied to different data is refused rather than counted.
    other = _demo_dataset(tmp_path)
    try:
        veridex.check(str(other), attestation=py_doc)
    except ValueError as e:
        assert "different dataset" in str(e), e
    else:
        raise AssertionError("an attestation about other data must not apply")


def test_python_attest_refuses_a_key_veridex_does_not_score(tmp_path):
    dataset = _demo_lerobot(tmp_path)
    try:
        veridex.attest(str(dataset), "01" * 32, {"favourite_colour": "blue"})
    except ValueError as e:
        assert "not a provenance element" in str(e), e
    else:
        raise AssertionError("an unscored key must be refused, not signed")


def test_cli_and_python_attested_certificates_agree(tmp_path):
    """A certificate issued with an attestation must be one document from either front-end — and
    must not contradict itself: the coverage block and the trust score describe the same run."""
    dataset = _demo_lerobot(tmp_path)
    producer_secret = "02" * 32
    issuer_secret = "01" * 32
    ts = "1700000000"

    attestation = veridex.attest(str(dataset), producer_secret, {"clock": "ptp"}, ts)
    py_cert = json.loads(
        veridex.certify(str(dataset), issuer_secret, ts, attestation=attestation)
    )

    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")
    (tmp_path / "issuer").write_text(issuer_secret + "\n")
    (tmp_path / "a.json").write_text(attestation)
    out = tmp_path / "cert.json"
    subprocess.run(
        [
            binary, "certify", str(dataset),
            "--key", str(tmp_path / "issuer"),
            "--timestamp", ts,
            "--attestation", str(tmp_path / "a.json"),
            "--out", str(out),
        ],
        capture_output=True,
        text=True,
    )
    assert py_cert == json.loads(out.read_text()), "one certificate, both front-ends"

    cert = py_cert["certificate"]
    coverage = cert["provenance_coverage"]
    assert coverage["asserted"] == 1, coverage
    assert (coverage["known"] + coverage["asserted"]) * 100 // 6 == cert["trust_score"][
        "provenance_pct"
    ], "the coverage block and the trust score must describe the same run"
    assert cert["attestation"]["keys"] == ["clock"]


def test_cli_and_python_attested_emits_agree(tmp_path):
    """An emit carrying attested provenance must be one document from either front-end."""
    dataset = _demo_lerobot(tmp_path)
    attestation = veridex.attest(str(dataset), "02" * 32, {"clock": "ptp"}, "1700000000")
    (tmp_path / "a.json").write_text(attestation)
    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")

    for emit in ("croissant", "prov"):
        cli = json.loads(
            subprocess.run(
                [binary, "provenance", str(dataset), "--emit", emit,
                 "--attestation", str(tmp_path / "a.json")],
                capture_output=True, text=True, check=True,
            ).stdout
        )
        py = json.loads(veridex.provenance(str(dataset), emit, attestation=attestation))
        assert py == cli, f"attested {emit} must agree across the front-ends"

    croissant = json.loads(veridex.provenance(str(dataset), "croissant", attestation=attestation))
    assert croissant["veridex:attestedBy"]["keys"] == ["clock"]
    classes = {e["key"]: e["class"] for e in croissant["veridex:provenance"]}
    assert classes["clock"] == "asserted", classes
    # The bound hash is the dataset's own, with or without the attestation.
    plain = json.loads(veridex.provenance(str(dataset), "croissant"))
    assert croissant["distribution"][0]["sha256"] == plain["distribution"][0]["sha256"]


def test_cli_and_python_supersedes_agree(tmp_path):
    """Relating two certificates must give the same answer on both surfaces.

    The dataset identity a certificate carries is the path's final component, so both generations
    are written to the same path: that is what makes these two statements about one dataset. The
    timestamps are RFC 3339 UTC instants rather than the epoch seconds the other tests sign with —
    an issuance timestamp has to be an instant for either surface to order it, and both say so
    rather than guessing.
    """
    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")
    secret = "01" * 32
    dataset = tmp_path / "ds.mcap"
    certs = {}
    for variant, name, ts in [
        ("skew", "earlier", "2026-03-01T10:00:00Z"),
        ("clean", "later", "2026-04-02T09:30:00Z"),
    ]:
        subprocess.run(
            [
                "cargo", "run", "-q", "-p", "veridex-demo", "--example", "make_demo_mcap",
                "--", str(dataset), variant,
            ],
            check=True,
        )
        certs[name] = veridex.certify(str(dataset), secret, ts)
        (tmp_path / f"{name}.json").write_text(certs[name])

    public = json.loads(certs["later"])["public_key"]
    py = json.loads(veridex.supersedes(certs["earlier"], certs["later"], public))
    result = subprocess.run(
        [
            binary, "supersedes", str(tmp_path / "earlier.json"), str(tmp_path / "later.json"),
            "--key", public, "--json",
        ],
        capture_output=True,
        text=True,
    )
    assert result.returncode == 0, f"a supersession exits 0: {result.stderr}"
    cli = json.loads(result.stdout)
    assert py == cli, "Python and CLI supersedes must agree"
    assert py["relation"] == "supersedes"
    assert py["supersedes"] is True

    # Without a trusted issuer and without opting out, it refuses rather than relating documents
    # nobody vouched for.
    try:
        veridex.supersedes(certs["earlier"], certs["later"])
    except ValueError:
        pass
    else:
        raise AssertionError("supersedes must demand a trust decision about the issuer")

    # And a document that does not verify under the named key is refused, not related.
    try:
        veridex.supersedes(certs["earlier"], certs["later"], "00" * 32)
    except ValueError:
        pass
    else:
        raise AssertionError("supersedes must refuse a certificate that does not verify")


def test_cli_and_python_overlap_agree(tmp_path):
    """The pooling question must give the same answer on both surfaces.

    The same dataset written twice is what a corpus assembled from two sources that both
    republished one recording looks like: each one's own report is clean, and the pool is half the
    dataset its episode count says.
    """
    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")
    paths = []
    for name in ("a", "b"):
        root = tmp_path / name
        subprocess.run(
            [
                "cargo", "run", "-q", "-p", "veridex-demo", "--example", "make_demo_lerobot",
                "--", str(root), "clean",
            ],
            check=True,
        )
        paths.append(str(root))

    py = json.loads(veridex.overlap(paths))
    result = subprocess.run(
        [binary, "overlap", *paths, "--json"],
        capture_output=True,
        text=True,
    )
    assert result.returncode == 20, f"shared episodes exit 20: {result.stderr}"
    assert py == json.loads(result.stdout), "Python and CLI overlap must agree"
    assert py["overlaps"] is True
    assert py["shares_anything"] is True
    # The demo holds two episodes, so two copies of it share both: two groups of two members each,
    # and `shared_episodes` counts members rather than groups — the pooled corpus holds four
    # episodes and two recordings.
    assert len(py["shared"]) == 2, py["shared"]
    assert py["shared_episodes"] == 4
    # Identical copies share whole episodes, so nothing is left for the re-export half to report.
    assert py["near"] == []

    # One dataset is not a comparison, on either surface.
    try:
        veridex.overlap(paths[:1])
    except ValueError:
        pass
    else:
        raise AssertionError("overlap must refuse fewer than two datasets")


def test_cli_and_python_cdm_cache_agree(tmp_path):
    """A saved model must validate to the same report on both surfaces.

    And to the same report the read that saved it produced, plus the one finding saying the dataset
    was not opened — that is the whole claim of the cache.
    """
    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")
    dataset = _demo_dataset(tmp_path)

    # The model, from Python and from the CLI: the same document.
    py_cdm = veridex.emit_cdm(str(dataset))
    cli_cdm = tmp_path / "demo.cdm.json"
    subprocess.run(
        [binary, "check", str(dataset), "--emit-cdm", str(cli_cdm)],
        capture_output=True,
        text=True,
    )
    assert json.loads(py_cdm) == json.loads(cli_cdm.read_text()), "the saved models must agree"

    # The report over it: the same on both surfaces.
    py = json.loads(veridex.check_cdm(py_cdm))
    result = subprocess.run(
        [binary, "check", "--cdm", str(cli_cdm), "--json"],
        capture_output=True,
        text=True,
    )
    cli = json.loads(result.stdout)
    assert py == cli, "Python and CLI must validate a saved model identically"

    # And the same verdict as the read, plus the disclosure.
    full = _cli_check_json(dataset)
    codes = lambda doc: sorted(f["code"] for f in doc["verdict"]["findings"])
    assert set(codes(py)) - set(codes(full)) == {"COVERAGE.CACHED_CDM"}
    assert set(codes(full)) - set(codes(py)) == set()
    assert py["verdict"]["cdm_content_hash"] == full["verdict"]["cdm_content_hash"]
    assert py["trust_score"]["score"] == full["trust_score"]["score"]

    # A model that does not hash to the hash it states does not validate: the verdict would be
    # bound to a hash nothing produced. Done by altering the stated hash, which is deterministic —
    # the Rust tests cover editing the model's own contents, where the fixture is known exactly.
    doc = json.loads(py_cdm)
    claimed = doc["cdm_content_hash"]
    doc["cdm_content_hash"] = ("0" if claimed[0] != "0" else "1") + claimed[1:]
    try:
        veridex.check_cdm(json.dumps(doc))
    except ValueError as e:
        assert "hashes to" in str(e), str(e)
    else:
        raise AssertionError("a model whose hash does not match must not validate")


def test_cli_and_python_audit_agree(tmp_path):
    """Walking an issuance log must give the same answer on both surfaces.

    Three states: intact, edited, and short of entries that were once in it — the third caught only
    by a pinned head, which is the limit the log states about itself.
    """
    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")
    dataset = _demo_dataset(tmp_path)
    key = tmp_path / "issuer"
    subprocess.run([binary, "keygen", str(key), "--force"], check=True, capture_output=True)
    log = tmp_path / "audit.jsonl"
    cert = tmp_path / "cert.json"
    for _ in range(2):
        subprocess.run(
            [binary, "certify", str(dataset), "--key", str(key), "--out", str(cert),
             "--audit-log", str(log)],
            capture_output=True,
            text=True,
        )

    def cli_audit(*extra):
        result = subprocess.run(
            [binary, "audit", str(log), "--json", *extra], capture_output=True, text=True
        )
        return json.loads(result.stdout), result.returncode

    text = log.read_text()
    cli, code = cli_audit()
    assert code == 0, cli
    assert json.loads(veridex.audit(text)) == cli, "Python and CLI must agree on an intact log"
    assert cli["entries"] == 2 and cli["signed"] == 2 and cli["intact"]

    # A pinned head that is not this log's head: both surfaces refuse it.
    cli, code = cli_audit("--expect-head", "0" * 64)
    assert code == 20
    assert json.loads(veridex.audit(text, "0" * 64)) == cli
    assert cli["intact"] is False and cli["expected_head"] == "0" * 64

    # An edited entry: the same break, named the same way, on both surfaces.
    edited = text.replace('"outcome":"fail"', '"outcome":"pass"', 1)
    assert edited != text
    log.write_text(edited)
    cli, code = cli_audit()
    assert code == 20
    assert json.loads(veridex.audit(edited)) == cli
    assert "altered" in cli["broken"]

    # The certificate question: the same answer on both surfaces, including the distinction between
    # "not this document" and "nothing for this dataset".
    log.write_text(text)
    cert_bytes = cert.read_text()
    cli_cert, code = cli_audit("--certificate", str(cert))
    assert code == 0, cli_cert
    assert json.loads(veridex.audit(text, None, cert_bytes)) == cli_cert
    assert cli_cert["certificate"]["recorded"] is True

    other = tmp_path / "other.json"
    other.write_text(json.dumps(json.loads(cert_bytes)))  # same content, re-serialized
    cli_other, code = cli_audit("--certificate", str(other))
    assert code == 20
    assert json.loads(veridex.audit(text, None, other.read_text())) == cli_other
    assert cli_other["certificate"]["recorded"] is False
    assert cli_other["certificate"]["same_dataset_entries"], cli_other
    assert cli_other["intact"] is False

    # And a file that is not a log at all is an error on both, not a break.
    try:
        veridex.audit('{"status":"pass"}\n')
    except ValueError as e:
        assert "not a Veridex audit entry" in str(e), str(e)
    else:
        raise AssertionError("a report is not an audit log")


def test_a_python_check_pack_runs_beside_the_catalog(tmp_path):
    """A pack written in Python contributes checks under the same accountability a Rust pack has.

    The extensibility spec asks for the plugin API from both Rust and Python. These are the
    properties that make such a run mean something: the pack's check runs, its finding is addressed
    under the pack's name, the verdict records the pack, the result hash moves, and the dataset hash
    does not.
    """
    dataset = _demo_dataset(tmp_path)

    seen = {}

    def gripper_rule(cdm_json):
        # The CDM arrives as JSON: the same model every built-in check reads.
        cdm = json.loads(cdm_json)
        seen["episodes"] = len(cdm["episodes"])
        return [
            {
                "code": "MYLAB.NO_GRIPPER",
                "message": "no gripper stream in this recording",
                "severity": "warning",
                "episode": 0,
                "risk": "A manipulation policy trained without the gripper channel cannot learn to grasp.",
                "remedy": "Record the gripper state alongside the arm.",
            }
        ]

    pack = veridex.CheckPack("mylab", "1.0.0")
    assert pack.api_version == veridex.PLUGIN_API_VERSION
    pack.add_check(
        id="mylab/gripper-recorded",
        title="The gripper stream is present",
        run=gripper_rule,
        codes=["MYLAB.NO_GRIPPER"],
        category="structural",
        severity="warning",
    )

    plain = _cli_check_json(dataset)
    with_pack = json.loads(veridex.check_with_packs(str(dataset), [pack]))

    # The pack's check ran, and saw the real CDM.
    assert seen["episodes"] > 0, "the check was handed the real CDM"
    assert any(
        c["check_id"] == "mylab/gripper-recorded" for c in with_pack["verdict"]["executed_checks"]
    ), with_pack["verdict"]["executed_checks"]
    # Beside the catalog, not in place of it.
    assert len(with_pack["verdict"]["executed_checks"]) == len(
        plain["verdict"]["executed_checks"]
    ) + 1
    # Its finding is attributable to the pack by id, and carries what it returned.
    finding = next(
        f for f in with_pack["verdict"]["findings"] if f["code"] == "MYLAB.NO_GRIPPER"
    )
    assert finding["check_id"] == "mylab/gripper-recorded"
    assert finding["severity"] == "warning"
    assert "gripper" in finding["message"]
    # The verdict records the pack, and the run is a different *result* over the same data.
    assert {"name": "mylab", "version": "1.0.0"} in with_pack["verdict"]["packs"]
    assert (
        with_pack["verdict"]["cdm_content_hash"] == plain["verdict"]["cdm_content_hash"]
    ), "the dataset is the same dataset"
    assert (
        with_pack["verdict"]["result_content_hash"] != plain["verdict"]["result_content_hash"]
    ), "a run under a larger catalog is a different result and says so"


def test_a_python_pack_is_refused_the_same_way_a_rust_one_is(tmp_path):
    """Every refusal is the core's own, so the two surfaces cannot disagree on what a valid pack is."""
    dataset = _demo_dataset(tmp_path)
    nothing = lambda cdm: []

    # An incompatible plugin API: refused, not loaded.
    future = veridex.CheckPack("mylab", "1.0.0", "2.0")
    future.add_check(
        id="mylab/x", title="x", run=nothing, codes=["MYLAB.X"], category="structural"
    )
    try:
        veridex.check_with_packs(str(dataset), [future])
    except ValueError as e:
        assert "plugin API 2.0" in str(e), str(e)
    else:
        raise AssertionError("a pack from another plugin API must be refused")

    # A check id outside the pack's namespace: refused at the same place.
    stray = veridex.CheckPack("mylab", "1.0.0")
    stray.add_check(
        id="house-rule", title="x", run=nothing, codes=["MYLAB.X"], category="structural"
    )
    try:
        veridex.check_with_packs(str(dataset), [stray])
    except ValueError as e:
        assert "not under `mylab/`" in str(e), str(e)
    else:
        raise AssertionError("an id outside the pack's namespace must be refused")

    # A pack impersonating a built-in family.
    impostor = veridex.CheckPack("structural", "1.0.0")
    impostor.add_check(
        id="structural/x", title="x", run=nothing, codes=["X.Y"], category="structural"
    )
    try:
        veridex.check_with_packs(str(dataset), [impostor])
    except ValueError as e:
        assert "built-in check family" in str(e), str(e)
    else:
        raise AssertionError("a pack must not be mistakable for the catalog")


def test_the_catalog_a_pack_run_executes_is_listed_before_the_run():
    """`catalog_with_packs` lists exactly what `check_with_packs` would run, naming each pack.

    The built-in entries are byte-for-byte `veridex.catalog()`, which is `veridex checks --json`, so
    a pack adds entries and changes none.
    """
    pack = veridex.CheckPack("mylab", "1.0.0")
    pack.add_check(
        id="mylab/gripper-recorded",
        title="The gripper stream is present",
        run=lambda cdm: [],
        codes=["MYLAB.NO_GRIPPER"],
        category="structural",
    )
    plain = json.loads(veridex.catalog())
    extended = json.loads(veridex.catalog_with_packs([pack]))
    assert extended[: len(plain)] == plain, "a pack adds entries and changes none"
    assert all("pack" not in c for c in plain), "the built-in catalog names no pack"
    assert extended[len(plain) :] == [
        {
            "id": "mylab/gripper-recorded",
            "title": "The gripper stream is present",
            "category": "structural",
            "default_severity": "warning",
            "scope": "dataset",
            "version": "1",
            "finding_codes": ["MYLAB.NO_GRIPPER"],
            "abstention_codes": [],
            "pack": {"name": "mylab", "version": "1.0.0"},
        }
    ], extended[len(plain) :]
    # With no packs it *is* the catalog.
    assert json.loads(veridex.catalog_with_packs([])) == plain


def test_a_certificate_from_a_python_pack_run_names_the_pack(tmp_path):
    """`certify(packs=...)` issues the certificate the spec promises: one that names its packs.

    Without it, a lab whose house rule is a Python pack could check under it but only certify
    without it. The pack's finding reaches the certificate through the ordinary verdict, and the
    document still verifies against the dataset like any other.
    """
    dataset = _demo_dataset(tmp_path)
    secret = "01" * 32
    ts = "1700000000"
    pack = veridex.CheckPack("mylab", "1.0.0")
    pack.add_check(
        id="mylab/house-rule",
        title="A rule this lab applies",
        run=lambda cdm: [{"code": "MYLAB.HOUSE_RULE", "message": "looked"}],
        codes=["MYLAB.HOUSE_RULE"],
        category="structural",
        severity="info",
    )
    plain = json.loads(veridex.certify(str(dataset), secret, ts))
    with_pack_doc = veridex.certify(str(dataset), secret, ts, packs=[pack])
    with_pack = json.loads(with_pack_doc)

    assert "check_packs" not in plain["certificate"], "no pack, no field: the CLI's bytes"
    assert with_pack["certificate"]["check_packs"] == [{"name": "mylab", "version": "1.0.0"}]
    executed = [c["check_id"] for c in with_pack["certificate"]["checks_run"]]
    assert "mylab/house-rule" in executed, executed
    assert json.loads(veridex.certify(str(dataset), secret, ts, packs=[])) == plain
    # Same dataset, so it verifies; a different document, so a different signature.
    assert json.loads(veridex.verify(with_pack_doc, str(dataset), allow_any_issuer=True))[
        "verified"
    ]
    assert with_pack["signature"] != plain["signature"]

    # Colliding packs are refused here too, before anything is signed.
    twin = veridex.CheckPack("mylab", "2.0.0")
    twin.add_check(
        id="mylab/other", title="x", run=lambda cdm: [], codes=["MYLAB.X"], category="structural"
    )
    try:
        veridex.certify(str(dataset), secret, ts, packs=[pack, twin])
    except ValueError as e:
        assert "already registered" in str(e), str(e)
    else:
        raise AssertionError("colliding packs must be refused before signing")


def test_colliding_python_packs_are_refused_not_a_panic(tmp_path):
    """Two packs under one namespace raise ValueError from both entry points, never a PanicException.

    A panic here is not even an `Exception` in Python, so `except Exception` around a run would
    not catch it.
    """
    dataset = _demo_dataset(tmp_path)

    def mylab(version, check_id):
        p = veridex.CheckPack("mylab", version)
        p.add_check(
            id=check_id, title="x", run=lambda cdm: [], codes=["MYLAB.X"], category="structural"
        )
        return p

    # The same id twice, and two versions of one namespace with distinct ids: both are collisions.
    for second in (mylab("2.0.0", "mylab/x"), mylab("2.0.0", "mylab/y")):
        for call in (
            lambda: veridex.check_with_packs(str(dataset), [mylab("1.0.0", "mylab/x"), second]),
            lambda: veridex.catalog_with_packs([mylab("1.0.0", "mylab/x"), second]),
        ):
            try:
                call()
            except ValueError as e:
                assert "already registered" in str(e), str(e)
            else:
                raise AssertionError("colliding packs must be refused")


def test_a_python_check_that_misbehaves_is_errored_not_silent(tmp_path):
    """The one outcome a plugin surface must never have is "found nothing"."""
    dataset = _demo_dataset(tmp_path)

    def raises(cdm_json):
        raise RuntimeError("the lab's rule is broken")

    pack = veridex.CheckPack("mylab", "1.0.0")
    pack.add_check(
        id="mylab/broken",
        title="A rule that raises",
        run=raises,
        codes=["MYLAB.BROKEN"],
        category="structural",
    )
    report = json.loads(veridex.check_with_packs(str(dataset), [pack]))
    errored = report["verdict"]["errored_checks"]
    assert any(e["check_id"] == "mylab/broken" for e in errored), errored
    # And the rest of the run completed: one check failing does not sink the verdict.
    assert len(report["verdict"]["executed_checks"]) > 1

    # A code the check never declared is the same kind of failure: a finding no report can explain.
    undeclared = veridex.CheckPack("mylab", "1.0.0")
    undeclared.add_check(
        id="mylab/undeclared",
        title="A rule that emits what it did not declare",
        run=lambda cdm: [{"code": "MYLAB.SOMETHING_ELSE", "message": "x"}],
        codes=["MYLAB.DECLARED"],
        category="structural",
    )
    report = json.loads(veridex.check_with_packs(str(dataset), [undeclared]))
    assert any(
        e["check_id"] == "mylab/undeclared" for e in report["verdict"]["errored_checks"]
    ), report["verdict"]["errored_checks"]


def test_cli_and_python_explain_agree(tmp_path):
    """One code's explanation must be the same on both surfaces, including "not a code"."""
    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")

    def cli(query):
        result = subprocess.run(
            [binary, "explain", query, "--json"], capture_output=True, text=True
        )
        return json.loads(result.stdout), result.returncode

    for query in [
        "TEMPORAL.CLOCK_SKEW",            # a measurement
        "SEMANTIC.NO_ANNOTATIONS",        # an abstention
        "COVERAGE.CANCELLED",             # emitted by the engine, owned by no check
        "temporal.clock-skew",            # a check id
    ]:
        expected, code = cli(query)
        assert code == 0, (query, expected)
        assert json.loads(veridex.explain(query)) == expected, query
        assert expected["found"] is True

    # Not a code: the same answer and the same near misses, and the CLI exits 2 while Python returns
    # the shape rather than raising — "that is not a code, did you mean one of these" is an answer.
    expected, code = cli("clock")
    assert code == 2
    assert json.loads(veridex.explain("clock")) == expected
    assert expected["found"] is False
    assert "TEMPORAL.CLOCK_SKEW" in expected["near"]


def test_cli_and_python_registry_agree(tmp_path):
    """Publishing and looking up must give the same record on both surfaces."""
    binary = os.environ.get("VERIDEX_BIN", "target/debug/veridex")
    dataset = _demo_dataset(tmp_path)
    key = tmp_path / "issuer"
    subprocess.run([binary, "keygen", str(key), "--force"], check=True, capture_output=True)
    cert = tmp_path / "cert.json"
    subprocess.run(
        [binary, "certify", str(dataset), "--key", str(key), "--out", str(cert)],
        capture_output=True,
        text=True,
    )
    cert_json = cert.read_text()
    hash_ = json.loads(cert_json)["certificate"]["cdm_content_hash"]

    # Publish the same certificate into two registries, one through each surface, at the same
    # timestamp — the records must be identical documents.
    cli_reg = tmp_path / "cli-registry"
    py_reg = tmp_path / "py-registry"
    at = "2026-03-01T10:05:00Z"
    subprocess.run(
        [binary, "registry", "publish", "--registry", str(cli_reg),
         "--certificate", str(cert), "--timestamp", at],
        check=True, capture_output=True, text=True,
    )
    py_record = json.loads(veridex.registry_publish(cert_json, str(py_reg), at))
    cli_record = json.loads(
        subprocess.run(
            [binary, "registry", "lookup", "--registry", str(cli_reg), hash_, "--json"],
            capture_output=True, text=True,
        ).stdout
    )
    assert py_record == cli_record

    # Lookups agree, by hash and by dataset identity.
    for target in (hash_, py_record["dataset_id"]):
        cli_out = subprocess.run(
            [binary, "registry", "lookup", "--registry", str(cli_reg), target, "--json"],
            capture_output=True, text=True,
        )
        assert json.loads(cli_out.stdout) == json.loads(
            veridex.registry_lookup(str(py_reg), target)
        ), target

    # Revocation, and the badge that reflects it.
    subprocess.run(
        [binary, "registry", "revoke", "--registry", str(cli_reg), hash_,
         "--reason", "withdrawn", "--timestamp", "2026-05-01T09:00:00Z"],
        check=True, capture_output=True, text=True,
    )
    py_revoked = json.loads(
        veridex.registry_revoke(str(py_reg), hash_, "withdrawn", "2026-05-01T09:00:00Z")
    )
    cli_revoked = json.loads(
        subprocess.run(
            [binary, "registry", "lookup", "--registry", str(cli_reg), hash_, "--json"],
            capture_output=True, text=True,
        ).stdout
    )
    assert py_revoked == cli_revoked
    assert py_revoked["status"]["revoked"]["reason"] == "withdrawn"
    badge = veridex.registry_badge(str(py_reg), hash_)
    assert badge.startswith("<svg") and "revoked" in badge

    # And nothing published for it raises rather than returning an empty answer.
    try:
        veridex.registry_lookup(str(py_reg), "nobody")
    except ValueError as e:
        assert "no certificate published" in str(e), str(e)
    else:
        raise AssertionError("an absent record is not an answer")


if __name__ == "__main__":
    # Minimal runner when pytest is unavailable. Defined last, so every test above it exists.
    import tempfile
    from pathlib import Path

    with tempfile.TemporaryDirectory() as d:
        test_cli_and_python_agree(Path(d))
    print("parity OK")
    sys.exit(0)
