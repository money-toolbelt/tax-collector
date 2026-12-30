//! `taxc schedule`: the LaunchAgent that keeps a data root current on the
//! Mac, in the owner's own session, never as root. One per Drive profile,
//! `com.piekstra.taxc.<NAME>`, running `taxc --json schedule run --profile
//! <NAME> --force`: a pull, then the docs index, one after the other.
//!
//! It runs every `--every-hours` (default 24) with the `PATH` (and
//! `XDG_CONFIG_HOME`, when set) of the shell that installed it, so it finds
//! the provider CLIs, gdrv and their config. It does not run at load: the
//! first run comes one interval after install.
//!
//! Each run appends a summary to `~/.local/state/taxc/schedule-<NAME>.log`:
//! exit codes and counts, never the captures' rows, which are in Drive's
//! `collector-status.json`. The directory is 0700 and the log 0600, and a
//! run keeps the log to its last [`LOG_KEEP_LINES`] lines.

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use pk_cli_config::profile::ProfileName;
use pk_cli_core::{confirm, CliError};
use pk_cli_drive::google::DriveCli;
use serde_json::{json, Value};

use crate::{docs, gdrv, process, pull};

pub const DEFAULT_EVERY_HOURS: u64 = 24;
pub const SCHEMA: &str = "tax-schedule";
pub const RUN_SCHEMA: &str = "tax-schedule-run";

/// A run keeps the log to this many lines.
pub const LOG_KEEP_LINES: usize = 2000;

#[derive(Subcommand, Debug, Clone)]
pub enum ScheduleCommand {
    /// Write the LaunchAgent and load it, replacing one already there.
    Install(InstallArgs),
    /// Unload the LaunchAgent and remove it.
    Uninstall(ProfileArgs),
    /// Whether it is installed and loaded, how often it runs, its last exit
    /// and its log.
    Status(StatusArgs),
    /// What the LaunchAgent runs: `taxc pull`, then `taxc docs index`, both
    /// forced, with a summary of each (tax-schedule-run/v1).
    Run(ProfileArgs),
}

#[derive(Args, Debug, Clone, Default)]
pub struct ProfileArgs {
    /// taxc's Drive profile the scheduled runs write for.
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,
    /// Do not ask first (needed without a terminal).
    #[arg(long)]
    pub force: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct StatusArgs {
    /// taxc's Drive profile.
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct InstallArgs {
    #[command(flatten)]
    pub common: ProfileArgs,
    /// Hours between runs.
    #[arg(
        long,
        value_name = "HOURS",
        default_value_t = DEFAULT_EVERY_HOURS,
        value_parser = clap::value_parser!(u64).range(1..=168),
    )]
    pub every_hours: u64,
}

/// taxc's arguments in the agent, after the executable.
fn agent_args(profile: &ProfileName) -> Vec<String> {
    [
        "--json",
        "schedule",
        "run",
        "--profile",
        profile.as_str(),
        "--force",
    ]
    .iter()
    .map(|a| a.to_string())
    .collect()
}

/// The command line the agent runs, for prompts and status.
pub fn command(profile: &ProfileName) -> String {
    format!("taxc {}", agent_args(profile).join(" "))
}

/// Where things live. Each `TAXC_*` override is for tests only.
pub struct Places {
    pub agents: PathBuf,
    pub state: PathBuf,
    pub launchctl: PathBuf,
    /// How long a failed `launchctl bootstrap` waits before it is tried
    /// again: launchd may still be taking down the agent `bootout` stopped.
    pub retry_wait: std::time::Duration,
}

impl Places {
    pub fn here() -> Result<Places, CliError> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| CliError::Other("$HOME is not set".into()))?;
        let var = |k: &str| std::env::var_os(k).map(PathBuf::from);
        Ok(Places {
            agents: var("TAXC_LAUNCH_AGENTS_DIR")
                .unwrap_or_else(|| home.join("Library/LaunchAgents")),
            state: var("TAXC_STATE_DIR").unwrap_or_else(|| home.join(".local/state/taxc")),
            launchctl: var("TAXC_LAUNCHCTL").unwrap_or_else(|| PathBuf::from("/bin/launchctl")),
            retry_wait: std::time::Duration::from_secs(2),
        })
    }

    pub fn plist(&self, profile: &ProfileName) -> PathBuf {
        self.agents.join(format!("{}.plist", label(profile)))
    }

    pub fn log(&self, profile: &ProfileName) -> PathBuf {
        self.state.join(format!("schedule-{profile}.log"))
    }
}

pub fn label(profile: &ProfileName) -> String {
    format!("com.piekstra.taxc.{profile}")
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn unxml(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&amp;", "&")
}

/// The variables the agent runs with: the installing shell's `PATH`, so it
/// finds the provider CLIs and gdrv, and `XDG_CONFIG_HOME` when set, so it
/// reads the config the install used.
pub fn agent_env() -> Vec<(String, String)> {
    let mut env = vec![(
        "PATH".to_string(),
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
    )];
    if let Some(v) = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|v| !v.is_empty())
    {
        env.push(("XDG_CONFIG_HOME".into(), v));
    }
    env
}

/// The agent's plist.
pub fn plist(
    profile: &ProfileName,
    exe: &Path,
    every_secs: u64,
    env: &[(String, String)],
    log: &Path,
) -> String {
    let mut args = vec![exe.to_string_lossy().into_owned()];
    args.extend(agent_args(profile));
    let args: String = args
        .iter()
        .map(|a| format!("    <string>{}</string>\n", xml(a)))
        .collect();
    let env: String = env
        .iter()
        .map(|(k, v)| {
            format!(
                "    <key>{}</key>\n    <string>{}</string>\n",
                xml(k),
                xml(v)
            )
        })
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
{args}  </array>
  <key>EnvironmentVariables</key>
  <dict>
{env}  </dict>
  <key>StartInterval</key>
  <integer>{every_secs}</integer>
  <key>RunAtLoad</key>
  <false/>
  <key>ProcessType</key>
  <string>Background</string>
  <key>LowPriorityIO</key>
  <true/>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#,
        label = xml(&label(profile)),
        log = xml(&log.to_string_lossy()),
    )
}

/// The interval an installed agent runs at, from its plist.
fn interval(text: &str) -> Option<u64> {
    let at = text.find("<key>StartInterval</key>")?;
    let rest = &text[at..];
    let start = rest.find("<integer>")? + "<integer>".len();
    let end = rest.find("</integer>")?;
    rest.get(start..end)?.trim().parse().ok()
}

/// The executable an installed agent runs, from its plist.
fn program(text: &str) -> Option<PathBuf> {
    let at = text.find("<key>ProgramArguments</key>")?;
    let rest = &text[at..];
    let start = rest.find("<string>")? + "<string>".len();
    let end = rest.find("</string>")?;
    Some(PathBuf::from(unxml(rest.get(start..end)?)))
}

fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

fn launchctl(places: &Places, args: &[&str]) -> Result<process::Ran, CliError> {
    let ran = process::run(
        &places.launchctl,
        args,
        None,
        std::time::Duration::from_secs(30),
    )
    .map_err(|e| CliError::Other(format!("running launchctl: {e}")))?;
    if ran.timed_out {
        return Err(CliError::Other(
            "launchctl did not answer in 30 seconds".into(),
        ));
    }
    Ok(ran)
}

fn io(what: &str, path: &Path, e: std::io::Error) -> CliError {
    CliError::Other(format!("{what} {}: {e}", path.display()))
}

/// The state directory, 0700, and the log in it, 0600, made before launchd
/// opens the log, so it appends to a file only the owner can read.
fn private_log(places: &Places, profile: &ProfileName) -> Result<PathBuf, CliError> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&places.state)
        .map_err(|e| io("creating", &places.state, e))?;
    std::fs::set_permissions(&places.state, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| io("restricting", &places.state, e))?;
    let log = places.log(profile);
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log)
        .map_err(|e| io("creating", &log, e))?;
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| io("restricting", &log, e))?;
    Ok(log)
}

/// How many times a bootstrap is tried.
const BOOTSTRAP_TRIES: u32 = 3;

fn bootstrap(places: &Places, file: &Path) -> Result<(), String> {
    let domain = format!("gui/{}", uid());
    let mut last = String::new();
    for attempt in 0..BOOTSTRAP_TRIES {
        if attempt > 0 {
            std::thread::sleep(places.retry_wait);
        }
        last = match launchctl(places, &["bootstrap", &domain, &file.to_string_lossy()]) {
            Ok(ran) if ran.code == Some(0) => return Ok(()),
            Ok(ran) => format!(
                "`launchctl bootstrap {domain} {}` exited {:?}: {}",
                file.display(),
                ran.code,
                String::from_utf8_lossy(&ran.stderr).trim()
            ),
            Err(e) => e.to_string(),
        };
    }
    Err(format!("{last} ({BOOTSTRAP_TRIES} tries)"))
}

/// Write the agent and load it, replacing one already loaded. If the new
/// one does not load, the one it replaced is put back and loaded again.
pub fn install(
    places: &Places,
    profile: &ProfileName,
    exe: &Path,
    every_hours: u64,
) -> Result<Value, CliError> {
    if !(1..=168).contains(&every_hours) {
        return Err(CliError::Usage(format!(
            "--every-hours {every_hours}: from 1 to 168"
        )));
    }
    // launchd runs the agent from `/`, so a relative path would never start.
    if !exe.is_absolute() {
        return Err(CliError::Usage(format!(
            "{} is not an absolute path",
            exe.display()
        )));
    }
    let log = private_log(places, profile)?;
    std::fs::create_dir_all(&places.agents).map_err(|e| io("creating", &places.agents, e))?;
    let file = places.plist(profile);
    let previous = std::fs::read_to_string(&file).ok();
    let text = plist(profile, exe, every_hours * 3600, &agent_env(), &log);
    std::fs::write(&file, text).map_err(|e| io("writing", &file, e))?;
    let service = format!("gui/{}/{}", uid(), label(profile));
    let _ = launchctl(places, &["bootout", &service]);
    if let Err(failed) = bootstrap(places, &file) {
        let state = match previous {
            Some(old) => match std::fs::write(&file, old) {
                Ok(()) => match bootstrap(places, &file) {
                    Ok(()) => "the agent it replaced is back and loaded",
                    Err(_) => "the agent it replaced is back but not loaded",
                },
                Err(_) => "the agent it replaced could not be put back",
            },
            None => match std::fs::remove_file(&file) {
                Ok(()) => "nothing is installed",
                Err(_) => "its plist is left, not loaded",
            },
        };
        return Err(
            CliError::Other(format!("{failed}; {state}")).with_remedy(format!(
                "`taxc schedule status --profile {profile}` shows what is loaded"
            )),
        );
    }
    status(places, profile)
}

/// Unload the agent and remove it.
pub fn uninstall(places: &Places, profile: &ProfileName) -> Result<Value, CliError> {
    let file = places.plist(profile);
    let service = format!("gui/{}/{}", uid(), label(profile));
    let _ = launchctl(places, &["bootout", &service]);
    let removed = match std::fs::remove_file(&file) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(io("removing", &file, e)),
    };
    let mut v = status(places, profile)?;
    v["removed"] = json!(removed);
    Ok(v)
}

/// What launchd says of the agent: loaded or not, its last exit code, and
/// why it could not be asked, if it could not. `launchctl print` exits 113
/// for a service it does not have.
fn loaded(places: &Places, profile: &ProfileName) -> (bool, Option<i64>, Option<String>) {
    let service = format!("gui/{}/{}", uid(), label(profile));
    match launchctl(places, &["print", &service]) {
        Ok(ran) if ran.code == Some(0) => {
            let text = String::from_utf8_lossy(&ran.stdout);
            let last = text.lines().find_map(|l| {
                l.trim()
                    .strip_prefix("last exit code = ")
                    .and_then(|v| v.split_whitespace().next())
                    .and_then(|v| v.parse::<i64>().ok())
            });
            (true, last, None)
        }
        Ok(ran) if ran.code == Some(113) => (false, None, None),
        Ok(ran) => (
            false,
            None,
            Some(format!(
                "`launchctl print {service}` exited {:?}: {}",
                ran.code,
                String::from_utf8_lossy(&ran.stderr).trim()
            )),
        ),
        Err(e) => (false, None, Some(e.to_string())),
    }
}

/// `tax-schedule/v1`: the same keys from `install`, `uninstall` and
/// `status`; `removed` is `null` except from `uninstall`.
pub fn status(places: &Places, profile: &ProfileName) -> Result<Value, CliError> {
    let file = places.plist(profile);
    let text = std::fs::read_to_string(&file).ok();
    let (loaded, last_exit, launchctl_error) = loaded(places, profile);
    let program = text.as_deref().and_then(program);
    let log = places.log(profile);
    let meta = std::fs::metadata(&log).ok();
    let log_modified = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .map(pk_cli_core::dates::fmt_rfc3339);
    Ok(json!({
        "profile": profile.as_str(),
        "label": label(profile),
        "command": command(profile),
        "installed": text.is_some(),
        "loaded": loaded,
        "launchctl_error": launchctl_error,
        "program": program.as_ref().map(|p| p.to_string_lossy()),
        "program_ok": program.as_deref().map(executable),
        "every_hours": text.as_deref().and_then(interval).map(|s| s / 3600),
        "last_exit": last_exit,
        "plist": file.to_string_lossy(),
        "log": log.to_string_lossy(),
        "log_bytes": meta.as_ref().map(std::fs::Metadata::len),
        "log_modified": log_modified,
        "removed": Value::Null,
    }))
}

pub fn render(v: &Value) {
    let profile = v["profile"].as_str().unwrap_or("?");
    if v["installed"] != true {
        println!(
            "no scheduled run for `{profile}`{}",
            if v["removed"] == true {
                " (removed)"
            } else {
                ""
            }
        );
        if let Some(e) = v["launchctl_error"].as_str() {
            println!("launchctl: {e}");
        }
        return;
    }
    println!(
        "`{}` every {} h, {}{}",
        v["command"].as_str().unwrap_or("?"),
        v["every_hours"],
        if v["loaded"] == true {
            "loaded"
        } else {
            "NOT loaded"
        },
        match v["last_exit"].as_i64() {
            Some(code) => format!(", last exit {code}"),
            None => String::new(),
        }
    );
    if v["program_ok"] == false {
        println!(
            "its taxc is gone: {}; install it again",
            v["program"].as_str().unwrap_or("?")
        );
    }
    if let Some(e) = v["launchctl_error"].as_str() {
        println!("launchctl: {e}");
    }
    println!("log: {}", v["log"].as_str().unwrap_or("?"));
}

// ------------------------------------------------------------ the run

/// What a step that did not finish says: its exit and why, not its rows.
fn failed(e: &CliError) -> Value {
    json!({
        "exit": e.exit_code(),
        "error": e.to_json()["error"],
    })
}

/// A pull's report, cut to what the log keeps: counts, not rows.
pub fn pull_summary(dto: &Value, exit: i32) -> Value {
    json!({
        "exit": exit,
        "year": dto["year"],
        "captures": dto["captures"].as_array().map_or(0, Vec::len),
        "counts": dto["counts"],
        "status_written": dto["status_written"],
    })
}

/// A docs index run's report, cut the same way.
pub fn docs_summary(dto: &Value) -> Value {
    json!({
        "exit": 0,
        "count": dto["count"],
        "unclaimed": dto["unclaimed"],
        "written": dto["written"],
        "stale_after": dto["stale_after"],
    })
}

/// The run's exit: the pull's, unless it is 0 and the index's is not.
pub fn run_exit(pull: i32, docs: i32) -> i32 {
    if pull != 0 {
        pull
    } else {
        docs
    }
}

/// Keep a log to its last `keep` lines. launchd appends to it, so the
/// next write lands after what is kept. Bytes, not text: a provider's
/// stderr in the log need not be UTF-8. No log is nothing to trim.
pub fn trim_log(path: &Path, keep: usize) -> std::io::Result<()> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let body = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let lines = body.split(|b| *b == b'\n').count();
    if lines <= keep {
        return Ok(());
    }
    let cut = body
        .iter()
        .enumerate()
        .filter(|(_, b)| **b == b'\n')
        .nth(lines - keep - 1)
        .map_or(0, |(i, _)| i + 1);
    std::fs::write(path, &bytes[cut..])
}

/// A pull, then the docs index, as the agent runs them. Each step's
/// failure is reported and the next still runs.
///
/// Both hold the pull's lock in `lock_dir`, so neither runs while another
/// pull or index does. `gdrv` is the located gdrv, or why it was not found.
pub fn run(
    drive: &DriveCli,
    profile: &ProfileName,
    now: i64,
    lock_dir: &Path,
    gdrv: Result<gdrv::Gdrv, CliError>,
) -> (Value, i32) {
    let pull_args = pull::PullArgs {
        profile: Some(profile.to_string()),
        force: true,
        ..pull::PullArgs::default()
    };
    let env = pull::Env::at(now, lock_dir.to_path_buf());
    let pulled = {
        let checked = pull::check(drive, &pull_args, &env);
        checked.and_then(|checked| {
            let mut ask = |prompt: &str| confirm::confirm(true, prompt);
            pull::run(drive, &checked, &pull_args, &env, &mut ask)
        })
    };
    let (pull, pull_exit) = match pulled {
        Ok(outcome) => (pull_summary(&outcome.dto, outcome.exit), outcome.exit),
        Err(e) => (failed(&e), e.exit_code()),
    };
    let docs_args = docs::IndexArgs {
        profile: Some(profile.to_string()),
        dry_run: false,
        force: true,
    };
    let indexed = gdrv.and_then(|gdrv| {
        let mut ask = |prompt: &str| confirm::confirm(true, prompt);
        docs::index(drive, &gdrv, profile, &docs_args, now, lock_dir, &mut ask)
    });
    let (docs, docs_exit) = match indexed {
        Ok(v) => (docs_summary(&v), 0),
        Err(e) => (failed(&e), e.exit_code()),
    };
    let exit = run_exit(pull_exit, docs_exit);
    (
        json!({
            "profile": profile.as_str(),
            "ran_at": pk_cli_core::dates::fmt_rfc3339(now),
            "exit": exit,
            "pull": pull,
            "docs_index": docs,
            "log_trim_error": Value::Null,
        }),
        exit,
    )
}

pub fn render_run(v: &Value) {
    println!(
        "{} pull exit {}, docs index exit {}",
        v["ran_at"].as_str().unwrap_or("?"),
        v["pull"]["exit"],
        v["docs_index"]["exit"]
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::test_support::script;

    fn profile() -> ProfileName {
        ProfileName::parse("household").unwrap()
    }

    fn places(dir: &Path, launchctl_body: &str) -> Places {
        Places {
            agents: dir.join("agents"),
            state: dir.join("state"),
            launchctl: script(dir, "launchctl", launchctl_body),
            retry_wait: std::time::Duration::ZERO,
        }
    }

    /// A launchctl that logs its calls and answers `print` with `print`.
    fn logging(dir: &Path, print: &str, bootstrap_exit: i32) -> (Places, PathBuf) {
        let log = dir.join("launchctl.log");
        let body = format!(
            "echo \"$*\" >> '{}'\ncase \"$1\" in\n  print) {print} ;;\n  bootstrap) echo 'Bootstrap failed: 5: Input/output error' >&2; exit {bootstrap_exit} ;;\nesac\nexit 0",
            log.display()
        );
        (places(dir, &body), log)
    }

    #[test]
    fn the_agent_runs_the_scheduled_run_as_the_profile() {
        let p = plist(
            &profile(),
            Path::new("/Users/x/.cargo/bin/taxc"),
            86_400,
            &[("PATH".into(), "/usr/bin:/bin:/a&b".into())],
            Path::new("/Users/x/.local/state/taxc/schedule-household.log"),
        );
        assert!(p.contains("<string>com.piekstra.taxc.household</string>"));
        assert!(p.contains(
            "    <string>/Users/x/.cargo/bin/taxc</string>\n    <string>--json</string>\n    <string>schedule</string>\n    <string>run</string>\n    <string>--profile</string>\n    <string>household</string>\n    <string>--force</string>\n"
        ));
        assert!(p.contains("<integer>86400</integer>"));
        assert!(p.contains("<key>RunAtLoad</key>\n  <false/>"));
        assert!(p.contains("/a&amp;b"));
        assert!(!p.contains("UserName"), "never as another user");
        assert_eq!(interval(&p), Some(86_400));
        assert_eq!(program(&p), Some(PathBuf::from("/Users/x/.cargo/bin/taxc")));
        let odd = plist(&profile(), Path::new("/a&b/taxc"), 1, &[], Path::new("/l"));
        assert_eq!(program(&odd), Some(PathBuf::from("/a&b/taxc")));
    }

    #[test]
    fn install_loads_it_status_reads_it_and_uninstall_removes_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (places, log) = logging(
            dir.path(),
            "echo 'state = running'; echo '\tlast exit code = 3'",
            0,
        );
        let exe = script(dir.path(), "taxc", "exit 0");
        let v = install(&places, &profile(), &exe, 12).unwrap();
        assert_eq!(v["installed"], true, "{v}");
        assert_eq!(v["loaded"], true);
        assert_eq!(v["every_hours"], 12);
        assert_eq!(v["last_exit"], 3);
        assert_eq!(v["program_ok"], true);
        assert_eq!(v["launchctl_error"], Value::Null);
        assert_eq!(v["removed"], Value::Null);
        assert_eq!(
            v["command"],
            "taxc --json schedule run --profile household --force"
        );
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&places.state), 0o700);
        assert_eq!(mode(&places.log(&profile())), 0o600);
        let calls = std::fs::read_to_string(&log).unwrap();
        let uid = uid();
        assert!(calls.contains(&format!("bootout gui/{uid}/com.piekstra.taxc.household")));
        assert!(calls.contains(&format!("bootstrap gui/{uid} ")));

        // The taxc it names is gone after a rebuild.
        std::fs::remove_file(&exe).unwrap();
        assert_eq!(status(&places, &profile()).unwrap()["program_ok"], false);

        let gone = uninstall(&places, &profile()).unwrap();
        assert_eq!(gone["removed"], true);
        assert_eq!(gone["installed"], false);
        let keys = |v: &Value| {
            let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
            k.sort();
            k
        };
        assert_eq!(keys(&gone), keys(&v), "one shape for every command");
        assert!(!places.plist(&profile()).exists());
        assert_eq!(uninstall(&places, &profile()).unwrap()["removed"], false);
    }

    #[test]
    fn a_failed_load_puts_back_what_was_there() {
        let dir = tempfile::tempdir().unwrap();
        let (good, _) = logging(dir.path(), "echo '\tlast exit code = 0'", 0);
        install(&good, &profile(), Path::new("/opt/old/taxc"), 24).unwrap();
        let (bad, log) = logging(dir.path(), "exit 113", 5);
        let err = install(&bad, &profile(), Path::new("/opt/new/taxc"), 6).unwrap_err();
        assert!(err.to_string().contains("exited Some(5)"), "{err}");
        assert!(
            err.to_string().contains("not loaded"),
            "the old one does not load either: {err}"
        );
        let text = std::fs::read_to_string(bad.plist(&profile())).unwrap();
        assert!(text.contains("/opt/old/taxc"), "the old plist is back");
        assert_eq!(
            std::fs::read_to_string(&log)
                .unwrap()
                .matches("bootstrap ")
                .count(),
            1 + 2 * BOOTSTRAP_TRIES as usize,
            "one good load, then each try of the new one and of the old one again"
        );

        assert!(err.to_string().contains("(3 tries)"), "{err}");
        assert!(err.to_string().contains("Input/output error"), "{err}");

        let fresh = tempfile::tempdir().unwrap();
        let (bad, _) = logging(fresh.path(), "exit 113", 5);
        let err = install(&bad, &profile(), Path::new("/opt/taxc"), 6).unwrap_err();
        assert!(err.to_string().contains("nothing is installed"), "{err}");
        assert!(!bad.plist(&profile()).exists());
    }

    #[test]
    fn a_bad_interval_is_usage() {
        let dir = tempfile::tempdir().unwrap();
        let places = places(dir.path(), "exit 0");
        assert_eq!(
            install(&places, &profile(), Path::new("/opt/taxc"), 0)
                .unwrap_err()
                .exit_code(),
            2
        );
    }

    #[test]
    fn status_tells_not_loaded_from_not_asked() {
        let dir = tempfile::tempdir().unwrap();
        let none = places(dir.path(), "exit 113");
        let v = status(&none, &profile()).unwrap();
        assert_eq!(v["installed"], false);
        assert_eq!(v["loaded"], false);
        assert_eq!(v["launchctl_error"], Value::Null);
        assert_eq!(v["every_hours"], Value::Null);

        let broken = places(dir.path(), "echo 'no session' >&2; exit 1");
        let v = status(&broken, &profile()).unwrap();
        assert_eq!(v["loaded"], false);
        assert!(v["launchctl_error"]
            .as_str()
            .unwrap()
            .contains("no session"));
    }

    #[test]
    fn a_run_keeps_counts_not_rows() {
        let dto = json!({
            "year": 2026,
            "root": {"id": "folderRoot1", "name": "Tax"},
            "captures": [{"provider": "exa", "profile": "p", "path": "x"}],
            "counts": {"ok": 1},
            "status_written": true,
        });
        let s = pull_summary(&dto, 0);
        assert_eq!(
            s,
            json!({"exit": 0, "year": 2026, "captures": 1, "counts": {"ok": 1},
                "status_written": true})
        );
        assert_eq!(run_exit(0, 4), 4);
        assert_eq!(run_exit(3, 0), 3);
        assert_eq!(run_exit(5, 4), 5);
    }

    #[test]
    fn the_log_keeps_its_last_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("l.log");
        let text: String = (0..10).map(|i| format!("{i}\n")).collect();
        std::fs::write(&log, text).unwrap();
        trim_log(&log, 3).unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "7\n8\n9\n");
        trim_log(&log, 3).unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "7\n8\n9\n");
        trim_log(&dir.path().join("none"), 3).unwrap();
    }

    #[test]
    fn a_relative_taxc_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let places = places(dir.path(), "exit 0");
        let err = install(&places, &profile(), Path::new("target/release/taxc"), 24).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(!places.plist(&profile()).exists());
    }

    #[test]
    fn a_bootstrap_that_fails_while_launchd_lets_go_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let count = dir.path().join("tries");
        let body = format!(
            "if [ \"$1\" = bootstrap ]; then echo x >> '{c}'; [ \"$(wc -l < '{c}')\" -ge 2 ] || exit 5; fi\nexit 0",
            c = count.display()
        );
        let places = places(dir.path(), &body);
        let exe = script(dir.path(), "taxc", "exit 0");
        install(&places, &profile(), &exe, 24).unwrap();
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 2);
    }

    #[test]
    fn the_log_is_trimmed_whatever_bytes_it_holds() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("l.log");
        let mut bytes = b"one\n\xff\xfe two\n".to_vec();
        bytes.extend_from_slice(b"three\nfour");
        std::fs::write(&log, &bytes).unwrap();
        trim_log(&log, 2).unwrap();
        assert_eq!(std::fs::read(&log).unwrap(), b"three\nfour");
        trim_log(&log, 2).unwrap();
        assert_eq!(std::fs::read(&log).unwrap(), b"three\nfour");
        // A log that cannot be read is an error, not nothing to trim.
        assert!(trim_log(dir.path(), 2).is_err());
    }

    mod the_run {
        use super::super::*;
        use crate::drive::test_support::{Harness, PROFILE};
        use crate::gdrv::test_support::FakeGdrv;
        use crate::root::Root;

        const NOW: i64 = 1_767_225_600;

        fn profile() -> ProfileName {
            ProfileName::parse(PROFILE).unwrap()
        }

        #[test]
        fn a_pull_that_fails_still_lets_the_index_run_and_its_exit_counts() {
            let h = Harness::new();
            let g = FakeGdrv::new();
            let (v, exit) = run(&h.cli(), &profile(), NOW, h.tmp.path(), Ok(g.gdrv.clone()));
            assert_ne!(v["pull"]["exit"], 0, "{v}");
            assert!(v["pull"]["error"]["code"].is_string(), "{v}");
            assert!(v["docs_index"]["exit"].is_i64(), "the index step ran: {v}");
            assert_eq!(exit, v["pull"]["exit"].as_i64().unwrap() as i32);
            assert_eq!(v["exit"], exit);
            assert_eq!(v["log_trim_error"], Value::Null);
        }

        #[test]
        fn an_index_that_fails_after_a_good_pull_sets_the_exit() {
            let h = Harness::new();
            h.signed_in();
            let (root, _) = Root::open_or_make(&h.cli(), &profile(), h.tmp.path()).unwrap();
            root.write(
                "entities.json",
                &json!({"schema": "tax-entities/v1", "entities": []}).to_string(),
            )
            .unwrap();
            let g = FakeGdrv::new();
            let (v, exit) = run(&h.cli(), &profile(), NOW, h.tmp.path(), Ok(g.gdrv.clone()));
            assert_eq!(v["pull"]["exit"], 0, "{v}");
            assert_eq!(v["pull"]["captures"], 0);
            assert_eq!(v["docs_index"]["exit"], 4, "no Tax Docs tree is named: {v}");
            assert_eq!(exit, 4);
        }

        #[test]
        fn a_run_while_another_writer_holds_the_lock_writes_nothing() {
            let h = Harness::new();
            h.signed_in();
            let (root, _) = Root::open_or_make(&h.cli(), &profile(), h.tmp.path()).unwrap();
            root.write(
                crate::layout::SETTINGS_FILE,
                &json!({"tax_docs": crate::gdrv::test_support::ADDRESS}).to_string(),
            )
            .unwrap();
            root.write(
                "entities.json",
                &json!({"schema": "tax-entities/v1", "entities": []}).to_string(),
            )
            .unwrap();
            let g = FakeGdrv::new();
            let _held = crate::pull::pull_lock(h.tmp.path()).unwrap();
            let (v, exit) = run(&h.cli(), &profile(), NOW, h.tmp.path(), Ok(g.gdrv.clone()));
            // No entity links a CLI, so the pull has nothing to run and
            // writes nothing; the index, which would write, is refused.
            assert_eq!(v["pull"]["captures"], 0, "{v}");
            assert_eq!(v["pull"]["status_written"], false);
            assert_eq!(v["docs_index"]["error"]["reason"], "pull_running", "{v}");
            assert_ne!(exit, 0);
            assert!(root.read(crate::layout::DOCS_INDEX_FILE).unwrap().is_none());
        }

        #[test]
        fn no_gdrv_fails_only_the_index() {
            let h = Harness::new();
            let (v, _) = run(
                &h.cli(),
                &profile(),
                NOW,
                h.tmp.path(),
                Err(CliError::NotFound("gdrv is not on PATH".into())),
            );
            assert_eq!(v["docs_index"]["exit"], 4, "{v}");
            assert!(v["pull"]["exit"].is_i64());
        }
    }
}
