//! `taxc schedule`: the LaunchAgents that keep a data root current on the
//! Mac, in the owner's own session, never as root. Two per Drive profile:
//!
//! | Job | Runs | Log |
//! |---|---|---|
//! | `pull` | `taxc --json pull --profile <NAME> --force` | `pull-<NAME>.log` |
//! | `docs-index` | `taxc --json docs index --profile <NAME> --force` | `docs-index-<NAME>.log` |
//!
//! Both run every `--every-hours` (default 24) with the `PATH` of the shell
//! that installed them, so they find the provider CLIs and gdrv. Each run's
//! report is appended to its log in `~/.local/state/taxc/`. Neither runs at
//! load: the first run comes one interval after install.

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use pk_cli_config::profile::ProfileName;
use pk_cli_core::CliError;
use serde_json::{json, Value};

use crate::process;

pub const DEFAULT_EVERY_HOURS: u64 = 24;
pub const SCHEMA: &str = "tax-schedule";

#[derive(Subcommand, Debug, Clone)]
pub enum ScheduleCommand {
    /// Write the LaunchAgents and load them, replacing any already there.
    Install(InstallArgs),
    /// Unload the LaunchAgents and remove them.
    Uninstall(ProfileArgs),
    /// Whether each is installed and loaded, how often it runs, its last
    /// exit and its log.
    Status(StatusArgs),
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
    /// Hours between runs (1 to 168).
    #[arg(long, value_name = "HOURS", default_value_t = DEFAULT_EVERY_HOURS)]
    pub every_hours: u64,
}

/// What a LaunchAgent runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Job {
    Pull,
    DocsIndex,
}

pub const JOBS: [Job; 2] = [Job::Pull, Job::DocsIndex];

impl Job {
    pub fn as_str(self) -> &'static str {
        match self {
            Job::Pull => "pull",
            Job::DocsIndex => "docs-index",
        }
    }

    /// taxc's arguments after `--json`.
    fn args(self, profile: &ProfileName) -> Vec<String> {
        let mut args: Vec<String> = match self {
            Job::Pull => vec!["pull".into()],
            Job::DocsIndex => vec!["docs".into(), "index".into()],
        };
        args.extend(["--profile".into(), profile.to_string(), "--force".into()]);
        args
    }

    /// The command line, for prompts and status.
    pub fn command(self, profile: &ProfileName) -> String {
        format!("taxc {}", self.args(profile).join(" "))
    }
}

/// Where things live. Each `TAXC_*` override is for tests only.
pub struct Places {
    pub agents: PathBuf,
    pub state: PathBuf,
    pub launchctl: PathBuf,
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
        })
    }

    pub fn plist(&self, job: Job, profile: &ProfileName) -> PathBuf {
        self.agents.join(format!("{}.plist", label(job, profile)))
    }

    pub fn log(&self, job: Job, profile: &ProfileName) -> PathBuf {
        self.state.join(format!("{}-{profile}.log", job.as_str()))
    }
}

pub fn label(job: Job, profile: &ProfileName) -> String {
    format!("com.piekstra.taxc.{}.{profile}", job.as_str())
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The variables the agents run with: the installing shell's `PATH`, so they
/// find the provider CLIs and gdrv, and `XDG_CONFIG_HOME` when set, so they
/// read the profiles the install used.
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

/// One agent's plist.
pub fn plist(
    job: Job,
    profile: &ProfileName,
    exe: &Path,
    every_secs: u64,
    env: &[(String, String)],
    log: &Path,
) -> String {
    let mut args = vec![exe.to_string_lossy().into_owned(), "--json".into()];
    args.extend(job.args(profile));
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
        label = xml(&label(job, profile)),
        log = xml(&log.to_string_lossy()),
    )
}

fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

fn launchctl(places: &Places, args: &[&str]) -> Result<process::Ran, CliError> {
    process::run(
        &places.launchctl,
        args,
        None,
        std::time::Duration::from_secs(30),
    )
    .map_err(|e| CliError::Other(format!("running launchctl: {e}")))
}

fn io(what: &str, path: &Path, e: std::io::Error) -> CliError {
    CliError::Other(format!("{what} {}: {e}", path.display()))
}

/// Write both agents and load them, replacing any already loaded.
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
    std::fs::create_dir_all(&places.state).map_err(|e| io("creating", &places.state, e))?;
    std::fs::create_dir_all(&places.agents).map_err(|e| io("creating", &places.agents, e))?;
    let domain = format!("gui/{}", uid());
    for job in JOBS {
        let file = places.plist(job, profile);
        let log = places.log(job, profile);
        let text = plist(job, profile, exe, every_hours * 3600, &agent_env(), &log);
        std::fs::write(&file, text).map_err(|e| io("writing", &file, e))?;
        let service = format!("{domain}/{}", label(job, profile));
        let _ = launchctl(places, &["bootout", &service]);
        let ran = launchctl(places, &["bootstrap", &domain, &file.to_string_lossy()])?;
        if ran.code != Some(0) {
            return Err(CliError::Other(format!(
                "`launchctl bootstrap {domain} {}` exited {:?}: {}",
                file.display(),
                ran.code,
                String::from_utf8_lossy(&ran.stderr).trim()
            ))
            .with_remedy(format!(
                "`taxc schedule status --profile {profile}` shows what is loaded"
            )));
        }
    }
    status(places, profile)
}

/// Unload both agents and remove them.
pub fn uninstall(places: &Places, profile: &ProfileName) -> Result<Value, CliError> {
    let mut jobs = Vec::new();
    for job in JOBS {
        let file = places.plist(job, profile);
        let service = format!("gui/{}/{}", uid(), label(job, profile));
        let _ = launchctl(places, &["bootout", &service]);
        let removed = match std::fs::remove_file(&file) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(io("removing", &file, e)),
        };
        jobs.push(json!({
            "job": job.as_str(),
            "label": label(job, profile),
            "removed": removed,
            "installed": false,
            "loaded": false,
        }));
    }
    Ok(json!({ "profile": profile.as_str(), "jobs": jobs }))
}

/// What launchd says of an agent: loaded, and its last exit code.
fn loaded(places: &Places, job: Job, profile: &ProfileName) -> (bool, Option<i64>) {
    let service = format!("gui/{}/{}", uid(), label(job, profile));
    match launchctl(places, &["print", &service]) {
        Ok(ran) if ran.code == Some(0) => {
            let text = String::from_utf8_lossy(&ran.stdout);
            let last = text.lines().find_map(|l| {
                l.trim()
                    .strip_prefix("last exit code = ")
                    .and_then(|v| v.split_whitespace().next())
                    .and_then(|v| v.parse::<i64>().ok())
            });
            (true, last)
        }
        _ => (false, None),
    }
}

/// The interval an installed agent runs at, from its plist.
fn interval(text: &str) -> Option<u64> {
    let at = text.find("<key>StartInterval</key>")?;
    let rest = &text[at..];
    let start = rest.find("<integer>")? + "<integer>".len();
    let end = rest.find("</integer>")?;
    rest.get(start..end)?.trim().parse().ok()
}

fn job_status(places: &Places, job: Job, profile: &ProfileName) -> Value {
    let file = places.plist(job, profile);
    let text = std::fs::read_to_string(&file).ok();
    let (loaded, last_exit) = loaded(places, job, profile);
    let log = places.log(job, profile);
    let meta = std::fs::metadata(&log).ok();
    let log_modified = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .map(pk_cli_core::dates::fmt_rfc3339);
    json!({
        "job": job.as_str(),
        "label": label(job, profile),
        "command": job.command(profile),
        "installed": text.is_some(),
        "loaded": loaded,
        "every_hours": text.as_deref().and_then(interval).map(|s| s / 3600),
        "last_exit": last_exit,
        "plist": file.to_string_lossy(),
        "log": log.to_string_lossy(),
        "log_bytes": meta.as_ref().map(std::fs::Metadata::len),
        "log_modified": log_modified,
    })
}

pub fn status(places: &Places, profile: &ProfileName) -> Result<Value, CliError> {
    let jobs: Vec<Value> = JOBS
        .iter()
        .map(|&job| job_status(places, job, profile))
        .collect();
    Ok(json!({ "profile": profile.as_str(), "jobs": jobs }))
}

pub fn render(v: &Value) {
    let profile = v["profile"].as_str().unwrap_or("?");
    for j in v["jobs"].as_array().into_iter().flatten() {
        let job = j["job"].as_str().unwrap_or("?");
        if j["installed"] != true {
            println!(
                "{job:10} not scheduled for `{profile}`{}",
                if j["removed"] == true {
                    " (removed)"
                } else {
                    ""
                }
            );
            continue;
        }
        println!(
            "{job:10} every {} h, {}{}; log {}",
            j["every_hours"],
            if j["loaded"] == true {
                "loaded"
            } else {
                "NOT loaded"
            },
            match j["last_exit"].as_i64() {
                Some(code) => format!(", last exit {code}"),
                None => String::new(),
            },
            j["log"].as_str().unwrap_or("?")
        );
    }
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
        }
    }

    fn job<'a>(v: &'a Value, name: &str) -> &'a Value {
        v["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["job"] == name)
            .unwrap()
    }

    #[test]
    fn each_agent_runs_its_forced_json_command_as_the_profile() {
        let p = plist(
            Job::Pull,
            &profile(),
            Path::new("/Users/x/.cargo/bin/taxc"),
            86_400,
            &[("PATH".into(), "/usr/bin:/bin:/a&b".into())],
            Path::new("/Users/x/.local/state/taxc/pull-household.log"),
        );
        assert!(p.contains("<string>com.piekstra.taxc.pull.household</string>"));
        assert!(p.contains(
            "    <string>/Users/x/.cargo/bin/taxc</string>\n    <string>--json</string>\n    <string>pull</string>\n    <string>--profile</string>\n    <string>household</string>\n    <string>--force</string>\n"
        ));
        assert!(p.contains("<integer>86400</integer>"));
        assert!(p.contains("<key>RunAtLoad</key>\n  <false/>"));
        assert!(p.contains("/a&amp;b"));
        assert!(!p.contains("UserName"), "never as another user");
        assert_eq!(interval(&p), Some(86_400));

        let d = plist(
            Job::DocsIndex,
            &profile(),
            Path::new("/opt/taxc"),
            3600,
            &[],
            Path::new("/l"),
        );
        assert!(d.contains("<string>com.piekstra.taxc.docs-index.household</string>"));
        assert!(d.contains(
            "    <string>--json</string>\n    <string>docs</string>\n    <string>index</string>\n    <string>--profile</string>\n    <string>household</string>\n    <string>--force</string>\n"
        ));
    }

    #[test]
    fn install_loads_both_status_reads_them_and_uninstall_removes_them() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("launchctl.log");
        let body = format!(
            "echo \"$*\" >> '{}'\ncase \"$1\" in\n  print) echo 'state = running'; echo '\tlast exit code = 3' ;;\nesac\nexit 0",
            log.display()
        );
        let places = places(dir.path(), &body);
        let v = install(&places, &profile(), Path::new("/opt/taxc"), 12).unwrap();
        for name in ["pull", "docs-index"] {
            let j = job(&v, name);
            assert_eq!(j["installed"], true, "{v}");
            assert_eq!(j["loaded"], true);
            assert_eq!(j["every_hours"], 12);
            assert_eq!(j["last_exit"], 3);
        }
        assert_eq!(
            job(&v, "docs-index")["command"],
            "taxc docs index --profile household --force"
        );
        assert!(places.state.is_dir(), "the logs' directory is made");
        let calls = std::fs::read_to_string(&log).unwrap();
        let uid = uid();
        for label in ["pull", "docs-index"] {
            assert!(calls.contains(&format!(
                "bootout gui/{uid}/com.piekstra.taxc.{label}.household"
            )));
        }
        assert_eq!(calls.matches(&format!("bootstrap gui/{uid} ")).count(), 2);

        let gone = uninstall(&places, &profile()).unwrap();
        assert_eq!(job(&gone, "pull")["removed"], true);
        assert_eq!(job(&gone, "docs-index")["removed"], true);
        assert!(!places.plist(Job::Pull, &profile()).exists());
        let again = uninstall(&places, &profile()).unwrap();
        assert_eq!(job(&again, "pull")["removed"], false);
    }

    #[test]
    fn a_failed_load_is_an_error_and_a_bad_interval_is_usage() {
        let dir = tempfile::tempdir().unwrap();
        let places = places(
            dir.path(),
            "[ \"$1\" = bootstrap ] && { echo nope >&2; exit 5; }\nexit 0",
        );
        let err = install(&places, &profile(), Path::new("/opt/taxc"), 24).unwrap_err();
        assert!(err.to_string().contains("nope"), "{err}");
        let calls = std::fs::read_dir(&places.agents).unwrap().count();
        assert_eq!(calls, 1, "it stops at the first agent that does not load");
        assert_eq!(
            install(&places, &profile(), Path::new("/opt/taxc"), 0)
                .unwrap_err()
                .exit_code(),
            2
        );
    }

    #[test]
    fn status_without_agents_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let places = places(dir.path(), "exit 113");
        let v = status(&places, &profile()).unwrap();
        for name in ["pull", "docs-index"] {
            assert_eq!(job(&v, name)["installed"], false);
            assert_eq!(job(&v, name)["loaded"], false);
            assert_eq!(job(&v, name)["every_hours"], Value::Null);
        }
    }
}
