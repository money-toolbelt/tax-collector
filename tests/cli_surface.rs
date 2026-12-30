//! The command surface as a person or a script meets it: help, `info`,
//! usage errors and their JSON documents. Hermetic: `HOME` and the config
//! folder are a temporary directory, the Keychain service is one no test
//! writes, and nothing here reads a key or reaches Google.

use std::sync::atomic::{AtomicUsize, Ordering};

use assert_cmd::Command;
use serde_json::Value;

static DIRS: AtomicUsize = AtomicUsize::new(0);

/// `taxc` in a home of its own.
fn taxc() -> (Command, tempfile::TempDir) {
    let n = DIRS.fetch_add(1, Ordering::SeqCst);
    let home = tempfile::Builder::new()
        .prefix(&format!("taxc-surface-{n}-"))
        .tempdir()
        .unwrap();
    let mut cmd = Command::cargo_bin("taxc").unwrap();
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("TAXC_KEYCHAIN_SERVICE", "piekstra.taxc.hermetic-tests")
        .env("TAXC_KEYCHAIN_WAIT", "0");
    (cmd, home)
}

fn json_of(out: &[u8]) -> Value {
    serde_json::from_slice(out).unwrap_or_else(|e| {
        panic!(
            "not one JSON document ({e}): {}",
            String::from_utf8_lossy(out)
        )
    })
}

#[test]
fn every_command_renders_its_help() {
    for args in [
        vec!["--help"],
        vec!["info", "--help"],
        vec!["auth", "key", "--help"],
        vec!["drive", "--help"],
        vec!["drive", "login", "--help"],
        vec!["drive", "status", "--help"],
        vec!["drive", "logout", "--help"],
        vec!["drive", "client", "import", "--help"],
        vec!["drive", "profiles", "list", "--help"],
        vec!["migrate", "--help"],
        vec!["root", "--help"],
        vec!["pull", "--help"],
        vec!["docs", "index", "--help"],
        vec!["docs", "status", "--help"],
        vec!["schedule", "install", "--help"],
        vec!["schedule", "uninstall", "--help"],
        vec!["schedule", "status", "--help"],
        vec!["schedule", "run", "--help"],
        vec!["doctor", "--help"],
    ] {
        let (mut cmd, _home) = taxc();
        cmd.args(&args).assert().success();
    }
}

#[test]
fn info_answers_offline() {
    let (mut cmd, _home) = taxc();
    let out = cmd.args(["info", "--json"]).assert().success();
    let v = json_of(&out.get_output().stdout);
    assert_eq!(v["schema"], "cli-info/v1");
    assert_eq!(v["name"], "taxc");
    assert!(v["build"]["built_at"].is_string());
}

#[test]
fn an_unknown_command_is_a_usage_error_with_one_json_document() {
    let (mut cmd, _home) = taxc();
    let out = cmd.args(["--json", "nonesuch"]).assert().code(2);
    let v = json_of(&out.get_output().stdout);
    assert_eq!(v["error"]["code"], "usage");
}

#[test]
fn a_drive_command_without_a_profile_is_a_usage_error() {
    for args in [
        vec!["--json", "drive", "status", "--local"],
        vec!["--json", "drive", "client", "import", "--stdin"],
        vec!["--json", "drive", "login", "--no-browser"],
        vec![
            "--json",
            "migrate",
            "--from",
            "gdrive:owner/folderSource1",
            "--dry-run",
        ],
        vec!["--json", "root"],
        vec!["--json", "pull", "--dry-run"],
        vec!["--json", "docs", "index", "--dry-run"],
        vec!["--json", "docs", "status"],
        vec!["--json", "schedule", "status"],
        vec!["--json", "schedule", "install", "--force"],
        vec!["--json", "schedule", "run", "--force"],
        vec!["--json", "doctor"],
    ] {
        let (mut cmd, _home) = taxc();
        let out = cmd.args(&args).write_stdin("").assert().code(2);
        let v = json_of(&out.get_output().stdout);
        assert_eq!(v["error"]["code"], "usage", "{args:?}");
    }
}

#[test]
fn client_import_needs_one_source() {
    let (mut cmd, _home) = taxc();
    cmd.args(["drive", "client", "import", "--profile", "household"])
        .assert()
        .code(2);
}

#[test]
fn profiles_list_reads_no_keychain() {
    let (mut cmd, _home) = taxc();
    let out = cmd
        .args(["--json", "drive", "profiles", "list"])
        .assert()
        .success();
    let v = json_of(&out.get_output().stdout);
    assert_eq!(v["schema"], "profile-list/v1");
}

#[test]
fn no_color_is_honoured() {
    let (mut cmd, _home) = taxc();
    cmd.env("NO_COLOR", "1").args(["info"]).assert().success();
}

#[test]
fn migrate_checks_its_source_and_profile_before_anything_runs() {
    for args in [
        vec![
            "--json",
            "migrate",
            "--profile",
            "household",
            "--from",
            "Tax Docs",
        ],
        vec!["--json", "migrate", "--profile", "household"],
        vec![
            "--json",
            "migrate",
            "--profile",
            "nobody",
            "--from",
            "gdrive:owner/folderSource1",
        ],
    ] {
        let (mut cmd, _home) = taxc();
        let out = cmd.args(&args).assert().code(2);
        let v = json_of(&out.get_output().stdout);
        assert_eq!(v["error"]["code"], "usage", "{args:?}");
        if args.contains(&"Tax Docs") {
            let message = v["error"]["message"].as_str().unwrap_or_default();
            assert!(message.contains("not a gdrv folder address"), "{message}");
        }
    }
}

#[test]
fn an_interval_out_of_range_is_a_usage_error_before_anything_asks() {
    for hours in ["0", "169"] {
        let (mut cmd, _home) = taxc();
        cmd.args([
            "schedule",
            "install",
            "--profile",
            "household",
            "--every-hours",
            hours,
        ])
        .assert()
        .code(2);
    }
}
