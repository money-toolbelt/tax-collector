//! `taxc doctor`: what a scheduled pull needs, checked in order, each with
//! what to do about it. It changes nothing.
//!
//! | Check | Looks at |
//! |---|---|
//! | `sign-in` | taxc's Drive profile is configured |
//! | `data-root` | exactly one folder carries the mark |
//! | `settings` | `collector.json` reads and names Tax Docs |
//! | `docs-index` | `docs-index.json` is there and not stale, by any `stale_reason` |
//! | `last-pull` | `collector-status.json`: when, and what failed |
//! | `entities` | `entities.json` reads (only when it does not) |
//! | `gdrv` | on `PATH`, and its version |
//! | `provider:<cli>` | each CLI the entities link: on `PATH`, and its version. A missing CLI that a plain pull does not run (no capture reads it, or its entities are all inactive) is `ok`, with the reason. A name that is not a bare file name fails as `provider:"<name>"`, unrun |
//! | `schedule` | the LaunchAgent is installed, its taxc is there, it is loaded, and its last exit |
//!
//! Each check's `remedy` is a command to run, or null; what to do by hand is
//! in its `detail`. A check that cannot read Drive fails on its own; the
//! others still run.
//! Only `data-root` and the checks after it read Drive (one sign-in read,
//! which may raise taxc's Keychain dialog once). A CLI's version is read
//! with `--version`, which reads no Keychain.

use std::path::Path;
use std::time::Duration;

use pk_cli_config::profile::ProfileName;
use pk_cli_core::CliError;
use pk_cli_drive::google::DriveCli;
use serde_json::{json, Value};

use crate::docs;
use crate::layout;
use crate::process;
use crate::pull;
use crate::root::{self, Found, Root};
use crate::schedule;

pub const SCHEMA: &str = "tax-doctor";

const VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// A pull older than this is worth saying so.
const PULL_STALE_HOURS: i64 = 48;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Ok,
    Warn,
    Fail,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Warn => "warn",
            Level::Fail => "fail",
        }
    }
}

struct Checks(Vec<(String, Level, String, Option<String>)>);

impl Checks {
    fn add(&mut self, name: &str, level: Level, detail: impl Into<String>, remedy: Option<String>) {
        self.0.push((name.into(), level, detail.into(), remedy));
    }
}

/// Where doctor looks on the Mac: provider CLIs (`PATH`, or a directory in
/// tests), and the schedule's places.
pub struct Env<'a> {
    pub now: i64,
    pub bin_dir: Option<&'a Path>,
    pub places: &'a schedule::Places,
}

fn locate(cli: &str, bin_dir: Option<&Path>) -> Option<std::path::PathBuf> {
    match bin_dir {
        Some(dir) => Some(dir.join(cli)).filter(|p| p.is_file()),
        None => process::locate(cli),
    }
}

/// `<cli> --version`'s first line.
fn version(bin: &Path) -> Result<String, String> {
    let ran =
        process::run(bin, &["--version"], None, VERSION_TIMEOUT).map_err(|e| e.to_string())?;
    if ran.timed_out {
        return Err("`--version` did not answer in time".into());
    }
    if ran.code != Some(0) {
        return Err(format!("`--version` exited {:?}", ran.code));
    }
    Ok(String::from_utf8_lossy(&ran.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string())
}

fn cli_check(checks: &mut Checks, name: &str, cli: &str, env: &Env<'_>, install: &str) {
    match locate(cli, env.bin_dir) {
        None => checks.add(
            name,
            Level::Fail,
            format!("`{cli}` is not on PATH; {install}"),
            None,
        ),
        Some(bin) => match version(&bin) {
            Ok(v) => checks.add(name, Level::Ok, v, None),
            Err(e) => checks.add(
                name,
                Level::Warn,
                format!("`{cli}` is installed, but {e}"),
                Some(format!("{cli} --version")),
            ),
        },
    }
}

/// A Drive failure on one check: that check fails, and the rest still run.
/// What the error advises goes in the detail; the remedy is running doctor
/// again once Drive answers.
fn drive_failed(checks: &mut Checks, name: &str, e: &CliError, profile: &ProfileName) {
    // A `CliError` with a remedy already ends with it (`<message> — <remedy>`).
    let detail = e.to_string();
    checks.add(
        name,
        Level::Fail,
        detail,
        Some(format!("taxc doctor --profile {profile}")),
    );
}

/// A name doctor will look up on `PATH` and run: a bare file name, never a
/// path. Provider names come from the data root, which taxc does not own.
fn bare_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && name.len() <= 64
}

pub fn run(cli: &DriveCli, profile: &ProfileName, env: &Env<'_>) -> Result<Value, CliError> {
    let mut checks = Checks(Vec::new());
    // Each CLI the entities link, and why a plain pull does not run it.
    let mut linked: Vec<(String, Option<String>)> = Vec::new();

    let signed_in = match cli.require_configured(profile) {
        Ok(()) => {
            checks.add(
                "sign-in",
                Level::Ok,
                format!("Drive profile `{profile}` is configured"),
                None,
            );
            true
        }
        Err(e) => {
            let detail = e.to_string();
            checks.add(
                "sign-in",
                Level::Fail,
                detail,
                Some(format!("taxc drive login --profile {profile}")),
            );
            false
        }
    };

    let root = if signed_in {
        match root::find(cli, profile).and_then(|found| match found {
            Found::One(folder) => {
                let shown = format!("`{}` ({})", folder.name, folder.id);
                Root::at(cli, profile, folder).map(|r| Some((r, shown)))
            }
            Found::None => Ok(None),
        }) {
            Ok(Some((root, shown))) => {
                checks.add("data-root", Level::Ok, shown, None);
                Some(root)
            }
            Ok(None) => {
                checks.add(
                    "data-root",
                    Level::Fail,
                    format!(
                        "no folder is marked as the tax data root; \
                         `taxc migrate --profile {profile} --from <gdrv address>` makes one"
                    ),
                    None,
                );
                None
            }
            Err(e) => {
                drive_failed(&mut checks, "data-root", &e, profile);
                None
            }
        }
    } else {
        None
    };

    if let Some(root) = &root {
        root_checks(&mut checks, root, profile, env.now, &mut linked);
    }

    cli_check(
        &mut checks,
        "gdrv",
        "gdrv",
        env,
        "install the family Drive CLI (piekstra/drive-cli) and sign it in",
    );
    for (cli, not_run) in &linked {
        if !bare_name(cli) {
            checks.add(
                &format!("provider:{cli:?}"),
                Level::Fail,
                format!(
                    "an entity links {cli:?}, which is not a CLI's name, so it was not run; \
                     put the entity's `source_cli` right in entities.json"
                ),
                None,
            );
            continue;
        }
        let name = format!("provider:{cli}");
        match not_run {
            // Nothing runs it, so a missing CLI breaks nothing.
            Some(why) if locate(cli, env.bin_dir).is_none() => checks.add(
                &name,
                Level::Ok,
                format!("`{cli}` is not on PATH; a pull does not run it ({why})"),
                None,
            ),
            _ => cli_check(
                &mut checks,
                &name,
                cli,
                env,
                "install it: the entities link it",
            ),
        }
    }

    schedule_check(&mut checks, env.places, profile);

    let worst = checks.0.iter().map(|c| c.1).max().unwrap_or(Level::Ok);
    Ok(json!({
        "profile": profile.as_str(),
        "status": worst.as_str(),
        "checks": checks.0.iter().map(|(name, level, detail, remedy)| json!({
            "check": name, "status": level.as_str(), "detail": detail, "remedy": remedy,
        })).collect::<Vec<_>>(),
    }))
}

fn schedule_check(checks: &mut Checks, places: &schedule::Places, profile: &ProfileName) {
    let install = format!("taxc schedule install --profile {profile}");
    let status = format!("taxc schedule status --profile {profile}");
    let sched = match schedule::status(places, profile) {
        Ok(v) => v,
        Err(e) => {
            checks.add("schedule", Level::Fail, e.to_string(), None);
            return;
        }
    };
    if let Some(e) = sched["launchctl_error"].as_str() {
        checks.add(
            "schedule",
            Level::Fail,
            format!("launchd could not be asked: {e}; run it from the owner's own session"),
            Some(status),
        );
    } else if sched["installed"] != true {
        checks.add("schedule", Level::Warn, "no scheduled run", Some(install));
    } else if sched["program_ok"] == false {
        checks.add(
            "schedule",
            Level::Fail,
            format!(
                "the taxc it runs is gone: {}; install it again with the taxc now installed",
                sched["program"].as_str().unwrap_or("?")
            ),
            Some(install),
        );
    } else if sched["loaded"] != true {
        checks.add(
            "schedule",
            Level::Fail,
            "installed but not loaded; installing again loads it",
            Some(install),
        );
    } else {
        let every = &sched["every_hours"];
        match sched["last_exit"].as_i64() {
            Some(code) if code != 0 => checks.add(
                "schedule",
                Level::Warn,
                format!(
                    "every {every} h; the last run exited {code}; its summary is in {}",
                    sched["log"].as_str().unwrap_or("?")
                ),
                Some(status),
            ),
            _ => checks.add("schedule", Level::Ok, format!("every {every} h"), None),
        }
    }
}

fn root_checks(
    checks: &mut Checks,
    root: &Root,
    profile: &ProfileName,
    now: i64,
    linked: &mut Vec<(String, Option<String>)>,
) {
    let read = |rel: &str| -> Result<Option<Result<Value, String>>, CliError> {
        Ok(root
            .read(rel)?
            .map(|t| serde_json::from_str::<Value>(&t).map_err(|e| e.to_string())))
    };

    match read(layout::SETTINGS_FILE) {
        Err(e) => drive_failed(checks, "settings", &e, profile),
        Ok(Some(Ok(s))) if s["tax_docs"].is_string() => checks.add(
            "settings",
            Level::Ok,
            format!("Tax Docs is {}", s["tax_docs"].as_str().unwrap_or_default()),
            None,
        ),
        Ok(Some(Ok(_))) => checks.add(
            "settings",
            Level::Warn,
            format!(
                "{} names no Tax Docs tree; add `\"tax_docs\": \"gdrive:<profile>/<folder id>\"`",
                layout::SETTINGS_FILE
            ),
            None,
        ),
        Ok(Some(Err(e))) => checks.add(
            "settings",
            Level::Fail,
            format!(
                "{} is not JSON: {e}; put it right in Drive",
                layout::SETTINGS_FILE
            ),
            None,
        ),
        Ok(None) => checks.add(
            "settings",
            Level::Warn,
            format!(
                "no {}; `taxc migrate --profile {profile} --from <gdrv address>` writes it",
                layout::SETTINGS_FILE
            ),
            None,
        ),
    }

    let attribution = docs::Attribution::read(root);
    match read(layout::DOCS_INDEX_FILE) {
        Err(e) => drive_failed(checks, "docs-index", &e, profile),
        Ok(Some(Ok(index))) => {
            // Without the entities to compare, only the index's own age counts.
            let md5 = match &attribution {
                Ok(a) => a.md5.clone(),
                Err(_) => index["attribution"]["entities_md5"]
                    .as_str()
                    .map(str::to_string),
            };
            match docs::stale_reason(&index, now, md5.as_deref()) {
                None => checks.add(
                    "docs-index",
                    Level::Ok,
                    format!(
                        "{} document(s), current until {}",
                        index["count"],
                        index["stale_after"].as_str().unwrap_or("?")
                    ),
                    None,
                ),
                Some(reason) => checks.add(
                    "docs-index",
                    Level::Warn,
                    match reason {
                        "expired" => format!(
                            "stale since {}",
                            index["stale_after"].as_str().unwrap_or("it says no date")
                        ),
                        "entities_changed" => "entities.json changed since it was made".into(),
                        "attribution_failed" => "made while entities.json did not read".into(),
                        _ => "it records nothing of its attribution".into(),
                    },
                    Some(format!("taxc docs index --profile {profile}")),
                ),
            }
        }
        Ok(Some(Err(e))) => checks.add(
            "docs-index",
            Level::Fail,
            format!("{} is not JSON: {e}", layout::DOCS_INDEX_FILE),
            Some(format!("taxc docs index --profile {profile}")),
        ),
        Ok(None) => checks.add(
            "docs-index",
            Level::Warn,
            "no docs index",
            Some(format!("taxc docs index --profile {profile}")),
        ),
    }

    match read(layout::STATUS_FILE) {
        Err(e) => drive_failed(checks, "last-pull", &e, profile),
        Ok(Some(Ok(status))) => {
            let at = status["pulled_at"].as_str().unwrap_or_default();
            let age_hours = docs::parse_rfc3339(at).map(|t| (now - t) / 3600);
            let failed: Vec<String> = status["captures"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|c| !matches!(c["status"].as_str(), Some("ok" | "skipped")))
                .map(|c| {
                    format!(
                        "{} {}: {}",
                        c["section"].as_str().unwrap_or("?"),
                        c["provider"].as_str().unwrap_or("?"),
                        c["status"].as_str().unwrap_or("?")
                    )
                })
                .collect();
            let old = age_hours.is_none_or(|h| h > PULL_STALE_HOURS);
            let level = if !failed.is_empty() || old {
                Level::Warn
            } else {
                Level::Ok
            };
            let mut detail = format!("at {at}");
            if old {
                detail.push_str(&format!(", more than {PULL_STALE_HOURS} hours ago"));
            }
            if !failed.is_empty() {
                detail.push_str(&format!(
                    "; not captured: {} (the notes in {} say why)",
                    failed.join(", "),
                    layout::STATUS_FILE
                ));
            }
            checks.add(
                "last-pull",
                level,
                detail,
                (level == Level::Warn).then(|| format!("taxc pull --profile {profile}")),
            );
        }
        Ok(Some(Err(e))) => checks.add(
            "last-pull",
            Level::Warn,
            format!("{} is not JSON: {e}", layout::STATUS_FILE),
            None,
        ),
        Ok(None) => checks.add(
            "last-pull",
            Level::Warn,
            "no pull yet",
            Some(format!("taxc pull --profile {profile}")),
        ),
    }

    match attribution {
        Err(e) => drive_failed(checks, "entities", &e, profile),
        Ok(a) => {
            if let Some(error) = &a.error {
                checks.add(
                    "entities",
                    Level::Fail,
                    format!("{error}; put entities.json right in Drive"),
                    None,
                );
            }
            for e in &a.entities {
                if let Some(cli) = e.linked_cli() {
                    if !linked.iter().any(|(c, _)| c == cli) {
                        let reason = pull::not_run_reason(&a.entities, cli);
                        linked.push((cli.to_string(), reason));
                    }
                }
            }
        }
    }
}

pub fn render(v: &Value) {
    for c in v["checks"].as_array().into_iter().flatten() {
        println!(
            "{:5} {:16} {}",
            c["status"].as_str().unwrap_or("?"),
            c["check"].as_str().unwrap_or("?"),
            c["detail"].as_str().unwrap_or("")
        );
        if let Some(r) = c["remedy"].as_str() {
            println!("      → {r}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::test_support::{Harness, PROFILE};
    use crate::process::test_support::script;

    const NOW: i64 = 1_767_225_600;

    fn profile() -> ProfileName {
        ProfileName::parse(PROFILE).unwrap()
    }

    fn check<'a>(v: &'a Value, name: &str) -> &'a Value {
        v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["check"] == name)
            .unwrap_or_else(|| panic!("no {name} in {v}"))
    }

    struct Mac {
        bins: tempfile::TempDir,
        places: schedule::Places,
    }

    fn mac(launchctl: &str) -> Mac {
        let bins = tempfile::tempdir().unwrap();
        let places = schedule::Places {
            agents: bins.path().join("agents"),
            state: bins.path().join("state"),
            launchctl: script(bins.path(), "launchctl", launchctl),
            retry_wait: std::time::Duration::ZERO,
        };
        script(bins.path(), "gdrv", "echo 'gdrv 0.5.0'");
        Mac { bins, places }
    }

    /// Each remedy is a command to run, or null.
    fn assert_commands(v: &Value) {
        for c in v["checks"].as_array().unwrap() {
            if let Some(r) = c["remedy"].as_str() {
                assert!(
                    (r.starts_with("taxc ") || r.ends_with(" --version"))
                        && !r.contains(['`', '<', '>']),
                    "{c}"
                );
            }
        }
    }

    fn doctor(h: &Harness, m: &Mac, now: i64) -> Value {
        let env = Env {
            now,
            bin_dir: Some(m.bins.path()),
            places: &m.places,
        };
        let v = run(&h.cli(), &profile(), &env).unwrap();
        assert_commands(&v);
        v
    }

    #[test]
    fn a_profile_with_nothing_yet_names_each_next_step() {
        let h = Harness::new();
        h.signed_in();
        let m = mac("exit 113");
        let v = doctor(&h, &m, NOW);
        assert_eq!(v["status"], "fail");
        assert_eq!(check(&v, "sign-in")["status"], "ok");
        assert_eq!(check(&v, "data-root")["status"], "fail");
        assert!(check(&v, "data-root")["detail"]
            .as_str()
            .unwrap()
            .contains("taxc migrate"));
        assert_eq!(check(&v, "gdrv")["detail"], "gdrv 0.5.0");
        assert_eq!(check(&v, "schedule")["status"], "warn");
    }

    #[test]
    fn a_working_setup_is_ok_and_names_what_went_wrong_last() {
        let h = Harness::new();
        h.signed_in();
        let (root, _) = Root::open_or_make(&h.cli(), &profile(), h.tmp.path()).unwrap();
        root.write(
            layout::SETTINGS_FILE,
            &json!({"tax_docs": "gdrive:owner/folderSource1"}).to_string(),
        )
        .unwrap();
        root.write(
            "entities.json",
            &json!({"schema": "tax-entities/v1", "entities": [
                {"id": "e1", "name": "Invented", "kind": "brokerage", "source_cli": "exa"},
                {"id": "e2", "name": "Invented two", "kind": "bank", "source_cli": "exb"},
                {"id": "e3", "name": "Invented three", "kind": "brokerage", "source_cli": "rhd"},
                {"id": "e4", "name": "Invented four", "kind": "brokerage", "source_cli": "alp",
                 "status": "closed"}]})
            .to_string(),
        )
        .unwrap();
        let attribution = docs::Attribution::read(&root).unwrap();
        root.write(
            layout::DOCS_INDEX_FILE,
            &docs::build(&[], "folderSource1", NOW, 24, &attribution).to_string(),
        )
        .unwrap();
        root.write(
            layout::STATUS_FILE,
            &json!({"schema": "tax-collector-status/v1", "pulled_at": "2026-01-01T00:00:00Z",
                "captures": [
                    {"section": "positions", "provider": "exa", "status": "ok"},
                    {"section": "positions", "provider": "exb", "status": "needs-login"}]})
            .to_string(),
        )
        .unwrap();
        let m = mac("[ \"$1\" = print ] && echo '\tlast exit code = 0'\nexit 0");
        script(m.bins.path(), "exa", "echo 'exa 1.2.3'");
        let exe = script(m.bins.path(), "taxc", "exit 0");
        schedule::install(&m.places, &profile(), &exe, 24).unwrap();

        let v = doctor(&h, &m, NOW + 3600);
        assert_eq!(check(&v, "data-root")["status"], "ok");
        assert_eq!(check(&v, "settings")["status"], "ok");
        assert_eq!(check(&v, "docs-index")["status"], "ok");
        assert_eq!(check(&v, "last-pull")["status"], "warn");
        assert!(check(&v, "last-pull")["detail"]
            .as_str()
            .unwrap()
            .contains("exb: needs-login"));
        assert_eq!(check(&v, "provider:exa")["detail"], "exa 1.2.3");
        // No capture reads `exb`, and `alp`'s entity is closed: a plain
        // pull runs neither, so their absence is no failure. `rhd` is run.
        assert_eq!(check(&v, "provider:exb")["status"], "ok");
        assert_eq!(
            check(&v, "provider:exb")["detail"],
            "`exb` is not on PATH; a pull does not run it (no capture reads it)"
        );
        assert_eq!(
            check(&v, "provider:alp")["detail"],
            "`alp` is not on PATH; a pull does not run it (its entities are closed)"
        );
        assert_eq!(check(&v, "provider:rhd")["status"], "fail");
        assert_eq!(check(&v, "schedule")["status"], "ok");
        assert_eq!(v["status"], "fail");

        // A day later the index is stale.
        let later = doctor(&h, &m, NOW + 25 * 3600);
        assert_eq!(check(&later, "docs-index")["status"], "warn");
        assert!(check(&later, "docs-index")["detail"]
            .as_str()
            .unwrap()
            .starts_with("stale since"));

        // An entity added makes it stale at once, and says why.
        root.write(
            "entities.json",
            &json!({"schema": "tax-entities/v1", "entities": []}).to_string(),
        )
        .unwrap();
        let changed = doctor(&h, &m, NOW + 3600);
        assert_eq!(
            check(&changed, "docs-index")["detail"],
            "entities.json changed since it was made"
        );

        // Entities that do not read fail their own check.
        root.write("entities.json", "{ torn").unwrap();
        let torn = doctor(&h, &m, NOW + 3600);
        assert_eq!(check(&torn, "entities")["status"], "fail");
    }

    #[test]
    fn an_unconfigured_profile_reads_no_drive() {
        let h = Harness::new();
        let m = mac("exit 113");
        let v = doctor(&h, &m, NOW);
        assert_eq!(check(&v, "sign-in")["status"], "fail");
        assert!(v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["check"] != "data-root"));
    }

    /// A data root with the given settings, status record and entities.
    fn root_with(h: &Harness, settings: &str, status: Option<Value>, entities: Value) -> Root {
        h.signed_in();
        let (root, _) = Root::open_or_make(&h.cli(), &profile(), h.tmp.path()).unwrap();
        root.write(layout::SETTINGS_FILE, settings).unwrap();
        root.write("entities.json", &entities.to_string()).unwrap();
        if let Some(status) = status {
            root.write(layout::STATUS_FILE, &status.to_string())
                .unwrap();
        }
        root
    }

    fn no_entities() -> Value {
        json!({"schema": "tax-entities/v1", "entities": []})
    }

    #[test]
    fn a_pull_long_ago_warns_even_when_every_capture_came_in() {
        let h = Harness::new();
        let status = json!({"pulled_at": "2026-01-01T00:00:00Z",
            "captures": [{"section": "positions", "provider": "exa", "status": "ok"}]});
        root_with(
            &h,
            r#"{"tax_docs": "gdrive:owner/f"}"#,
            Some(status),
            no_entities(),
        );
        let m = mac("exit 113");
        assert_eq!(
            check(&doctor(&h, &m, NOW + 3600), "last-pull")["status"],
            "ok"
        );
        let old = doctor(&h, &m, NOW + 49 * 3600);
        assert_eq!(check(&old, "last-pull")["status"], "warn");
        assert!(check(&old, "last-pull")["detail"]
            .as_str()
            .unwrap()
            .contains("more than 48 hours"));
    }

    #[test]
    fn settings_that_name_no_tree_warn_and_torn_ones_fail() {
        let h = Harness::new();
        let root = root_with(&h, "{}", None, no_entities());
        let m = mac("exit 113");
        assert_eq!(check(&doctor(&h, &m, NOW), "settings")["status"], "warn");
        root.write(layout::SETTINGS_FILE, "{ torn").unwrap();
        assert_eq!(check(&doctor(&h, &m, NOW), "settings")["status"], "fail");
    }

    #[test]
    fn a_drive_failure_fails_its_check_and_the_rest_still_run() {
        let h = Harness::new();
        root_with(&h, r#"{"tax_docs": "gdrive:owner/f"}"#, None, no_entities());
        h.fake.fail_next(
            "alt=media",
            400,
            "badRequest",
            1,
            pk_cli_drive::google::fake::When::Before,
        );
        let m = mac("exit 113");
        let v = doctor(&h, &m, NOW);
        assert_eq!(check(&v, "settings")["status"], "fail", "{v}");
        assert_eq!(check(&v, "docs-index")["status"], "warn");
        assert_eq!(check(&v, "gdrv")["status"], "ok");
        assert_eq!(check(&v, "schedule")["status"], "warn");
    }

    #[test]
    fn a_failed_checks_remedy_shows_once() {
        let mut checks = Checks(Vec::new());
        let e = CliError::Other("it failed".into()).with_remedy("run x");
        drive_failed(&mut checks, "settings", &e, &profile());
        let detail = &checks.0[0].2;
        assert_eq!(detail.matches("run x").count(), 1, "{detail}");
    }

    #[test]
    fn a_provider_name_that_is_not_a_bare_name_is_never_run() {
        let h = Harness::new();
        let entities = json!({"schema": "tax-entities/v1", "entities": [
            {"id": "e1", "name": "Invented", "kind": "bank", "source_cli": "../outside"}]});
        root_with(&h, r#"{"tax_docs": "gdrive:owner/f"}"#, None, entities);
        let m = mac("exit 113");
        let marker = m.bins.path().join("ran");
        let outside = m.bins.path().parent().unwrap().join("outside");
        let had = outside.exists();
        if !had {
            script(
                m.bins.path().parent().unwrap(),
                "outside",
                &format!("touch '{}'", marker.display()),
            );
        }
        let v = doctor(&h, &m, NOW);
        if !had {
            std::fs::remove_file(&outside).unwrap();
        }
        assert_eq!(
            check(&v, "provider:\"../outside\"")["status"],
            "fail",
            "{v}"
        );
        assert!(!marker.exists(), "it ran");
        assert!(bare_name("rhd") && bare_name("drive-cli_2.x"));
        for bad in ["", "../x", "/bin/sh", ".hidden", "a/b", "a b", "-x"] {
            assert!(!bare_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_cli_that_does_not_answer_its_version_warns() {
        let h = Harness::new();
        let m = mac("exit 113");
        script(m.bins.path(), "gdrv", "exit 1");
        let v = doctor(&h, &m, NOW);
        assert_eq!(check(&v, "gdrv")["status"], "warn");
        assert!(check(&v, "gdrv")["detail"]
            .as_str()
            .unwrap()
            .contains("exited Some(1)"));
    }

    #[test]
    fn each_way_the_schedule_goes_wrong_is_named() {
        for (launchctl, keep_taxc, status, says) in [
            (
                "[ \"$1\" = print ] && exit 113\nexit 0",
                true,
                "fail",
                "not loaded",
            ),
            (
                "[ \"$1\" = print ] && echo '\tlast exit code = 1'\nexit 0",
                true,
                "warn",
                "last run exited 1",
            ),
            (
                "[ \"$1\" = print ] && { echo 'no session' >&2; exit 1; }\nexit 0",
                true,
                "fail",
                "could not be asked",
            ),
            (
                "[ \"$1\" = print ] && echo '\tlast exit code = 0'\nexit 0",
                false,
                "fail",
                "gone",
            ),
        ] {
            let h = Harness::new();
            let m = mac("exit 0");
            let exe = script(m.bins.path(), "taxc", "exit 0");
            schedule::install(&m.places, &profile(), &exe, 24).unwrap();
            script(m.bins.path(), "launchctl", launchctl);
            if !keep_taxc {
                std::fs::remove_file(&exe).unwrap();
            }
            let v = doctor(&h, &m, NOW);
            let c = check(&v, "schedule");
            assert_eq!(c["status"], status, "{launchctl}: {c}");
            assert!(
                c["detail"].as_str().unwrap().contains(says),
                "{launchctl}: {c}"
            );
        }
    }
}
