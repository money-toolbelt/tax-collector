//! `taxc doctor`: what a scheduled pull needs, checked in order, each with
//! what to do about it. It changes nothing.
//!
//! | Check | Looks at |
//! |---|---|
//! | `sign-in` | taxc's Drive profile is configured |
//! | `data-root` | exactly one folder carries the mark |
//! | `settings` | `collector.json` reads and names Tax Docs |
//! | `docs-index` | `docs-index.json` is there and not stale, by any `stale_reason` |
//! | `entities` | `entities.json` reads (only when it does not) |
//! | `last-pull` | `collector-status.json`: when, and what failed |
//! | `gdrv` | on `PATH`, and its version |
//! | `provider:<cli>` | each CLI the entities link: on `PATH`, and its version |
//! | `schedule:pull`, `schedule:docs-index` | each LaunchAgent is installed and loaded, and its last exit |
//!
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
            format!("`{cli}` is not on PATH"),
            Some(install.into()),
        ),
        Some(bin) => match version(&bin) {
            Ok(v) => checks.add(name, Level::Ok, v, None),
            Err(e) => checks.add(
                name,
                Level::Warn,
                format!("`{cli}` is installed, but {e}"),
                Some(format!("run `{cli} --version` by hand")),
            ),
        },
    }
}

pub fn run(cli: &DriveCli, profile: &ProfileName, env: &Env<'_>) -> Result<Value, CliError> {
    let mut checks = Checks(Vec::new());
    let mut linked: Vec<String> = Vec::new();

    match cli.require_configured(profile) {
        Ok(()) => checks.add(
            "sign-in",
            Level::Ok,
            format!("Drive profile `{profile}` is configured"),
            None,
        ),
        Err(e) => checks.add(
            "sign-in",
            Level::Fail,
            e.to_string(),
            e.remedy().map(str::to_string),
        ),
    }
    let signed_in = checks.0[0].1 == Level::Ok;

    let root = if signed_in {
        match root::find(cli, profile) {
            Ok(Found::One(folder)) => {
                checks.add(
                    "data-root",
                    Level::Ok,
                    format!("`{}` ({})", folder.name, folder.id),
                    None,
                );
                Root::at(cli, profile, folder).ok()
            }
            Ok(Found::None) => {
                checks.add(
                    "data-root",
                    Level::Fail,
                    "no folder is marked as the tax data root",
                    Some(format!(
                        "`taxc migrate --profile {profile} --from <gdrv address>`"
                    )),
                );
                None
            }
            Err(e) => {
                checks.add(
                    "data-root",
                    Level::Fail,
                    e.to_string(),
                    e.remedy().map(str::to_string),
                );
                None
            }
        }
    } else {
        None
    };

    if let Some(root) = &root {
        root_checks(&mut checks, root, profile, env.now, &mut linked)?;
    }

    cli_check(
        &mut checks,
        "gdrv",
        "gdrv",
        env,
        "install the family Drive CLI (piekstra/drive-cli) and sign it in",
    );
    for cli in &linked {
        cli_check(
            &mut checks,
            &format!("provider:{cli}"),
            cli,
            env,
            &format!("install `{cli}`; the entities link it"),
        );
    }

    let sched = schedule::status(env.places, profile)?;
    for job in sched["jobs"].as_array().into_iter().flatten() {
        let name = format!("schedule:{}", job["job"].as_str().unwrap_or("?"));
        let install = format!("`taxc schedule install --profile {profile}`");
        if job["installed"] != true {
            checks.add(&name, Level::Warn, "not scheduled", Some(install));
            continue;
        }
        if job["loaded"] != true {
            checks.add(
                &name,
                Level::Fail,
                "installed but not loaded",
                Some(format!("{install} loads it again")),
            );
            continue;
        }
        let every = &job["every_hours"];
        match job["last_exit"].as_i64() {
            Some(code) if code != 0 => checks.add(
                &name,
                Level::Warn,
                format!("every {every} h; the last run exited {code}"),
                Some(format!(
                    "its report: {}",
                    job["log"].as_str().unwrap_or("?")
                )),
            ),
            _ => checks.add(&name, Level::Ok, format!("every {every} h"), None),
        }
    }

    let worst = checks.0.iter().map(|c| c.1).max().unwrap_or(Level::Ok);
    Ok(json!({
        "profile": profile.as_str(),
        "status": worst.as_str(),
        "checks": checks.0.iter().map(|(name, level, detail, remedy)| json!({
            "check": name, "status": level.as_str(), "detail": detail, "remedy": remedy,
        })).collect::<Vec<_>>(),
    }))
}

fn root_checks(
    checks: &mut Checks,
    root: &Root,
    profile: &ProfileName,
    now: i64,
    linked: &mut Vec<String>,
) -> Result<(), CliError> {
    let read = |rel: &str| -> Result<Option<Result<Value, String>>, CliError> {
        Ok(root
            .read(rel)?
            .map(|t| serde_json::from_str::<Value>(&t).map_err(|e| e.to_string())))
    };

    match read(layout::SETTINGS_FILE)? {
        Some(Ok(s)) if s["tax_docs"].is_string() => checks.add(
            "settings",
            Level::Ok,
            format!("Tax Docs is {}", s["tax_docs"].as_str().unwrap_or_default()),
            None,
        ),
        Some(Ok(_)) => checks.add(
            "settings",
            Level::Warn,
            format!(
                "{} names no Tax Docs tree (`tax_docs`)",
                layout::SETTINGS_FILE
            ),
            Some("add `\"tax_docs\": \"gdrive:<profile>/<folder id>\"`".into()),
        ),
        Some(Err(e)) => checks.add(
            "settings",
            Level::Fail,
            format!("{} is not JSON: {e}", layout::SETTINGS_FILE),
            Some("put it right in Drive".into()),
        ),
        None => checks.add(
            "settings",
            Level::Warn,
            format!("no {}", layout::SETTINGS_FILE),
            Some(format!("`taxc migrate --profile {profile}` writes it")),
        ),
    }

    let attribution = docs::Attribution::read(root)?;
    let index = read(layout::DOCS_INDEX_FILE)?;
    let reason = match &index {
        Some(Ok(index)) => docs::stale_reason(index, now, attribution.md5.as_deref()),
        _ => None,
    };
    match index {
        Some(Ok(index)) if reason.is_some() => {
            checks.add(
                "docs-index",
                Level::Warn,
                match reason {
                    Some("expired") => format!(
                        "stale since {}",
                        index["stale_after"].as_str().unwrap_or("it says no date")
                    ),
                    Some("entities_changed") => {
                        "entities.json changed since it was made".to_string()
                    }
                    Some("attribution_failed") => {
                        "made while entities.json did not read".to_string()
                    }
                    _ => "it records nothing of its attribution".to_string(),
                },
                Some(format!("`taxc docs index --profile {profile}`")),
            );
        }
        Some(Ok(index)) => checks.add(
            "docs-index",
            Level::Ok,
            format!(
                "{} document(s), current until {}",
                index["count"],
                index["stale_after"].as_str().unwrap_or("?")
            ),
            None,
        ),
        Some(Err(e)) => checks.add(
            "docs-index",
            Level::Fail,
            format!("{} is not JSON: {e}", layout::DOCS_INDEX_FILE),
            Some(format!(
                "`taxc docs index --profile {profile}` writes it again"
            )),
        ),
        None => checks.add(
            "docs-index",
            Level::Warn,
            "no docs index",
            Some(format!("`taxc docs index --profile {profile}`")),
        ),
    }

    match read(layout::STATUS_FILE)? {
        Some(Ok(status)) => {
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
            let level = if !failed.is_empty() || age_hours.is_none_or(|h| h > PULL_STALE_HOURS) {
                Level::Warn
            } else {
                Level::Ok
            };
            let mut detail = format!("at {at}");
            if !failed.is_empty() {
                detail.push_str(&format!("; not captured: {}", failed.join(", ")));
            }
            checks.add(
                "last-pull",
                level,
                detail,
                (level == Level::Warn).then(|| {
                    format!(
                        "see the notes in {}; then `taxc pull --profile {profile}`",
                        layout::STATUS_FILE
                    )
                }),
            );
        }
        Some(Err(e)) => checks.add(
            "last-pull",
            Level::Warn,
            format!("{} is not JSON: {e}", layout::STATUS_FILE),
            None,
        ),
        None => checks.add(
            "last-pull",
            Level::Warn,
            "no pull yet",
            Some(format!("`taxc pull --profile {profile}`")),
        ),
    }

    if let Some(error) = &attribution.error {
        checks.add(
            "entities",
            Level::Fail,
            error.clone(),
            Some("put entities.json right in Drive".into()),
        );
    }
    for e in &attribution.entities {
        if let Some(cli) = e.linked_cli() {
            if !linked.iter().any(|c| c == cli) {
                linked.push(cli.to_string());
            }
        }
    }
    Ok(())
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
        };
        script(bins.path(), "gdrv", "echo 'gdrv 0.5.0'");
        Mac { bins, places }
    }

    fn doctor(h: &Harness, m: &Mac, now: i64) -> Value {
        let env = Env {
            now,
            bin_dir: Some(m.bins.path()),
            places: &m.places,
        };
        run(&h.cli(), &profile(), &env).unwrap()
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
        assert!(check(&v, "data-root")["remedy"]
            .as_str()
            .unwrap()
            .contains("taxc migrate"));
        assert_eq!(check(&v, "gdrv")["detail"], "gdrv 0.5.0");
        assert_eq!(check(&v, "schedule:pull")["status"], "warn");
        assert_eq!(check(&v, "schedule:docs-index")["status"], "warn");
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
                {"id": "e2", "name": "Invented two", "kind": "bank", "source_cli": "exb"}]})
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
        schedule::install(&m.places, &profile(), Path::new("/opt/taxc"), 24).unwrap();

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
        assert_eq!(check(&v, "provider:exb")["status"], "fail");
        assert_eq!(check(&v, "schedule:pull")["status"], "ok");
        assert_eq!(check(&v, "schedule:docs-index")["status"], "ok");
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
}
