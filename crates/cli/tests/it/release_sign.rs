use crate::support::{write_script, TempDir};
use anyhow::{ensure, Context, Result};
use std::fs;
use std::process::Command;

const SCRIPT: &str = include_str!("../../../../scripts/release-sign.sh");
const WORKFLOW: &str = include_str!("../../../../.github/workflows/release.yml");

const FAKE_TOOL: &str = r#"#!/bin/sh
tool=${0##*/}
printf '%s\n' "$tool $*" >> log
case "$tool $*" in *"$FAIL"*) exit 1 ;; esac
case "$tool $1" in
  "openssl rand") echo keychain-secret ;;
  "xcrun notarytool") printf '{"status": "%s"}\n' "$STATUS" ;;
  "codesign -d") printf '%s\n' "$SIGNATURE" >&2 ;;
esac
"#;

const SECRETS: [(&str, &str); 5] = [
    ("MACOS_CERT_P12", "cDEyLXNlY3JldA=="),
    ("MACOS_CERT_PASSWORD", "password-secret"),
    ("ASC_API_KEY_P8", "cDgtc2VjcmV0"),
    ("ASC_API_KEY_ID", "id-secret"),
    ("ASC_API_ISSUER_ID", "issuer-secret"),
];

const SIGNATURE: &str = "Identifier=anvil\nCodeDirectory v=20500 size=1 flags=0x10000(runtime) hashes=1+2\n\
    Authority=Developer ID Application: Example (TEAM)\nTimestamp=1 Jan 2026 at 00:00:00";

fn sign(name: &str, key: &str, value: &str) -> Result<(bool, String, String)> {
    let tmp = TempDir::new(&format!("release-sign-{name}"))?;
    let scratch = tmp.0.join("scratch");
    fs::create_dir_all(&scratch)?;
    for tool in ["security", "codesign", "xcrun", "ditto", "spctl", "openssl"] {
        write_script(&tmp.0.join(tool), FAKE_TOOL)?;
    }
    fs::write(tmp.0.join("log"), "")?;
    let out = Command::new("sh")
        .current_dir(&tmp.0)
        .args(["-c", SCRIPT, "release-sign.sh", "log"])
        .env("PATH", format!("{}:{}", tmp.0.display(), std::env::var("PATH")?))
        .env("TMPDIR", &scratch)
        .envs(SECRETS)
        .envs([
            ("FAIL", "no such call"),
            ("STATUS", "Accepted"),
            ("SIGNATURE", SIGNATURE),
        ])
        .env(key, value)
        .output()?;
    let said = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    let printed = |secret: &str| said.contains(secret);
    ensure!(
        !SECRETS.iter().any(|(_, s)| printed(s)) && !printed("-secret"),
        "printed a secret: {said}"
    );
    ensure!(
        fs::read_dir(&scratch)?.next().is_none(),
        "{value}: left a key file behind"
    );
    let log = fs::read_to_string(tmp.0.join("log"))?;
    let deleted = log.contains("security delete-keychain ");
    ensure!(
        log.contains("security create-keychain ") == deleted,
        "{value}: left the keychain: {log}"
    );
    Ok((out.status.success(), said, log))
}

#[test]
fn signs_then_notarizes_then_verifies() -> Result<()> {
    let (ok, said, log) = sign("ok", "STATUS", "Accepted")?;
    assert!(ok && !log.contains("--entitlements"), "{said}{log}");
    let mut rest = log.as_str();
    for call in [
        "codesign --force --options runtime --timestamp --identifier anvil ",
        "xcrun notarytool submit ",
        "codesign -v -R=notarized --check-notarization ",
        "security delete-keychain ",
    ] {
        rest = rest
            .split_once(call)
            .with_context(|| format!("no `{call}` in order: {log}"))?
            .1;
    }
    Ok(())
}

#[test]
fn any_failure_refuses_the_file_and_removes_the_keychain() -> Result<()> {
    for call in [
        "security import",
        "codesign --force",
        "ditto",
        "xcrun",
        "codesign -d",
        "codesign -v",
        "spctl",
    ] {
        let (ok, _, log) = sign("fails", "FAIL", call)?;
        assert!(!ok && log.contains(call), "{call}: {log}");
    }
    assert!(!sign("fails", "STATUS", "Invalid")?.0);
    for part in ["Developer ID Application", "=anvil", "runtime", "Timestamp"] {
        assert!(
            !sign("fails", "SIGNATURE", &SIGNATURE.replace(part, "other"))?.0,
            "{part}"
        );
    }
    for (key, _) in SECRETS {
        let (ok, said, log) = sign("fails", key, "")?;
        assert!(!ok && said.contains(key) && log.is_empty(), "{key}: {said}{log}");
    }
    Ok(())
}

#[test]
fn only_the_signing_step_sees_the_secrets_and_it_runs_before_the_upload() -> Result<()> {
    let (before, rest) = WORKFLOW
        .split_once("- name: sign and notarize\n")
        .context("no signing step")?;
    let (step, after) = rest.split_once("      - name: ").context("no step after signing")?;
    assert!(step.contains("if: matrix.target == 'aarch64-apple-darwin' && needs.meta.outputs.prerelease != 'true'\n"));
    assert!(!before.contains("secrets.") && !after.contains("secrets.") && !WORKFLOW.contains("pull_request"));
    assert!(after.contains("upload-artifact") && after.contains("needs: [meta, build]"));
    Ok(())
}
