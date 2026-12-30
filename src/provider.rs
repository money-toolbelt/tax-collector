//! Running a provider CLI's data command and reading its answer by exit code,
//! the family contract, never by message text.
//!
//! | Exit | Status | Meaning |
//! |---|---|---|
//! | 0 | `ok` | A JSON payload under the schema the registry names |
//! | 2, about the profile | `needs-profile` | The CLI wants a profile, or does not know the one given |
//! | 3 | `needs-login` | Signed out: a person signs in again |
//! | 3, `key_not_read` | `keychain-dialog` | The Keychain asked and nobody answered |
//! | 4 | `not-published` | The provider has nothing for this yet |
//! | 5, other | `provider-down` | The provider (or the CLI) failed; a later pull tries again |
//!
//! A CLI killed at its deadline is `no-answer`; a payload that does not parse,
//! or carries another schema, is `error`.
//!
//! taxc never signs anyone in and never runs a command again after a
//! credential answer (exit 3, or a timeout, which is most often a prompt or a
//! dialog nobody saw): within one pull, every later read of that CLI is
//! answered with the first one's status, without running it. Each run of a
//! CLI that waits on the Keychain raises another dialog.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use tax_core::store::SourceProfile;

use crate::process;

pub const STATUS_OK: &str = "ok";
pub const STATUS_NOT_INSTALLED: &str = "not-installed";
pub const STATUS_NEEDS_LOGIN: &str = "needs-login";
pub const STATUS_KEYCHAIN: &str = "keychain-dialog";
pub const STATUS_NEEDS_PROFILE: &str = "needs-profile";
pub const STATUS_NOT_PUBLISHED: &str = "not-published";
pub const STATUS_PROVIDER_DOWN: &str = "provider-down";
pub const STATUS_NO_ANSWER: &str = "no-answer";
pub const STATUS_ERROR: &str = "error";
/// Not run: the file holds another login's capture.
pub const STATUS_OTHER_LOGIN: &str = "other-login";
/// Not run: the filter did not ask for it, or its entities are inactive.
pub const STATUS_SKIPPED: &str = "skipped";
/// Not run in this pull: an earlier read of the same CLI asked for a person.
pub const STATUS_HELD_BACK: &str = "held-back";

/// How long one data read may take. A family CLI with no terminal waits 60
/// seconds on a Keychain dialog before it answers exit 3 (`key_not_read`);
/// this leaves it room to say so.
pub const DATA_TIMEOUT: Duration = Duration::from_secs(90);

/// The longest one trades month may take: a busy month of a high-volume
/// account is minutes.
pub const BULK_TIMEOUT: Duration = Duration::from_secs(300);

/// What one read came to.
#[derive(Debug, Clone)]
pub enum Pulled {
    Data(Value),
    NeedsLogin,
    /// Exit 3 whose error says the Keychain did not give the key.
    KeychainDialog,
    NeedsProfile,
    NotPublished,
    /// Any other nonzero exit, its code kept.
    Unavailable(i32),
    Malformed,
    Unresponsive,
    SpawnFailed(String),
}

impl Pulled {
    /// Whether the answer means a person has to act before the CLI is run
    /// again: it is not run again in this pull.
    pub fn wants_a_person(&self) -> bool {
        matches!(
            self,
            Pulled::NeedsLogin | Pulled::KeychainDialog | Pulled::Unresponsive
        )
    }
}

/// A failed read: its status and the sentence that says what to do.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub status: &'static str,
    pub note: String,
}

impl Failure {
    pub fn new(status: &'static str, note: impl Into<String>) -> Failure {
        Failure {
            status,
            note: note.into(),
        }
    }
}

/// A CLI ready to read, with the profile it reads as.
#[derive(Debug)]
pub struct Login {
    pub cli: String,
    bin: PathBuf,
    pub profile: Option<String>,
}

impl Login {
    /// The CLI on `PATH`, with the profile the entities name. A profile in
    /// doubt is not guessed: nothing is read.
    /// `bin_dir`, when given, is looked in instead of `PATH` (tests).
    pub fn open(
        cli: &str,
        profile: &SourceProfile,
        bin_dir: Option<&std::path::Path>,
    ) -> Result<Login, Failure> {
        let profile = match profile {
            SourceProfile::Named(p) => Some(p.clone()),
            SourceProfile::Unnamed => None,
            SourceProfile::Refused(why) => {
                return Err(Failure::new(STATUS_NEEDS_PROFILE, why.clone()))
            }
        };
        let found = match bin_dir {
            Some(dir) => Some(dir.join(cli)).filter(|p| p.is_file()),
            None => process::locate(cli),
        };
        let bin = found.ok_or_else(|| {
            Failure::new(
                STATUS_NOT_INSTALLED,
                format!("`{cli}` is not on PATH; install it, then pull again"),
            )
        })?;
        Ok(Login {
            cli: cli.to_string(),
            bin,
            profile,
        })
    }

    #[cfg(test)]
    fn at(cli: &str, bin: PathBuf, profile: Option<&str>) -> Login {
        Login {
            cli: cli.into(),
            bin,
            profile: profile.map(str::to_string),
        }
    }

    /// The command as a person would type it.
    pub fn shown(&self, args: &[&str]) -> String {
        command_line(&self.cli, self.profile.as_deref(), args)
    }

    /// The command that signs the CLI in again.
    pub fn login_command(&self) -> String {
        command_line(&self.cli, self.profile.as_deref(), &["auth", "login"])
    }

    /// Run `args` (with `--profile` first when one is named) and read the
    /// answer by its exit code. Nothing on stdin: a prompt is never answered.
    pub fn read(&self, args: &[&str], timeout: Duration) -> Pulled {
        let mut argv: Vec<&str> = Vec::with_capacity(args.len() + 2);
        if let Some(p) = &self.profile {
            argv.push("--profile");
            argv.push(p);
        }
        argv.extend_from_slice(args);
        let ran = match process::run(&self.bin, &argv, None, timeout) {
            Ok(ran) => ran,
            Err(e) => return Pulled::SpawnFailed(e.to_string()),
        };
        if ran.timed_out {
            return Pulled::Unresponsive;
        }
        match ran.code {
            Some(0) => serde_json::from_slice(&ran.stdout)
                .map(Pulled::Data)
                .unwrap_or(Pulled::Malformed),
            Some(3) if reason(&ran.stdout).as_deref() == Some("key_not_read") => {
                Pulled::KeychainDialog
            }
            Some(3) => Pulled::NeedsLogin,
            Some(2) if asks_for_a_profile(&ran.stdout) => Pulled::NeedsProfile,
            Some(4) => Pulled::NotPublished,
            Some(code) => Pulled::Unavailable(code),
            None => Pulled::SpawnFailed("ended by a signal".into()),
        }
    }

    /// A read's payload under `schema`, or the failure in the shared
    /// vocabulary.
    pub fn classify(&self, args: &[&str], schema: &str, pulled: Pulled) -> Result<Value, Failure> {
        let shown = self.shown(args);
        let fail = |status, note: String| Err(Failure::new(status, note));
        match pulled {
            Pulled::Data(dto) => match dto.get("schema").and_then(Value::as_str) {
                Some(s) if s == schema => Ok(dto),
                Some(other) => fail(
                    STATUS_ERROR,
                    format!("`{shown}` answered `{other}`, not `{schema}`; nothing stored"),
                ),
                None => fail(
                    STATUS_ERROR,
                    format!("`{shown}` answered without a schema; nothing stored"),
                ),
            },
            Pulled::NeedsLogin => fail(
                STATUS_NEEDS_LOGIN,
                format!(
                    "signed out: run `{}`, then pull again",
                    self.login_command()
                ),
            ),
            Pulled::KeychainDialog => fail(
                STATUS_KEYCHAIN,
                format!(
                    "`{}` waited on a Keychain dialog nobody answered: run `{}` once at the \
                     Mac and choose Always Allow. Do not run it again at once; each run raises \
                     another dialog",
                    self.cli,
                    command_line(&self.cli, self.profile.as_deref(), &["auth", "key"])
                ),
            ),
            Pulled::NeedsProfile => fail(
                STATUS_NEEDS_PROFILE,
                match &self.profile {
                    Some(p) => format!(
                        "`{}` has no profile `{p}`: `{} profiles list` shows its profiles; \
                         correct the entity's source_profile",
                        self.cli, self.cli
                    ),
                    None => format!(
                        "`{}` needs a profile and no entity names one: set the entity's \
                         source_profile",
                        self.cli
                    ),
                },
            ),
            Pulled::NotPublished => fail(
                STATUS_NOT_PUBLISHED,
                format!("`{shown}`: the provider has nothing for this yet"),
            ),
            Pulled::Unavailable(code) => fail(
                STATUS_PROVIDER_DOWN,
                format!("`{shown}` exited {code}; the next pull tries again"),
            ),
            Pulled::Unresponsive => fail(
                STATUS_NO_ANSWER,
                format!(
                    "`{shown}` did not answer in time and was stopped; it may be waiting on a \
                     prompt or a dialog. Run it once by hand"
                ),
            ),
            Pulled::Malformed => fail(
                STATUS_ERROR,
                format!("`{shown}` answered with output that is not JSON"),
            ),
            Pulled::SpawnFailed(why) => {
                fail(STATUS_ERROR, format!("`{shown}` could not be run: {why}"))
            }
        }
    }
}

/// The CLIs that asked for a person in this pull, each with its failure: no
/// later read runs them.
#[derive(Default)]
pub struct HeldBack(BTreeMap<String, Failure>);

impl HeldBack {
    pub fn get(&self, cli: &str) -> Option<Failure> {
        self.0.get(cli).map(|f| {
            Failure::new(
                STATUS_HELD_BACK,
                format!("not run again in this pull: {}", f.note),
            )
        })
    }

    /// Record `cli`'s answer when it wants a person.
    pub fn note(&mut self, cli: &str, pulled: &Pulled, failure: &Failure) {
        if pulled.wants_a_person() {
            self.0.insert(cli.to_string(), failure.clone());
        }
    }
}

/// `<cli> [--profile <NAME>] <args>`, as a person would type it.
pub fn command_line(cli: &str, profile: Option<&str>, args: &[&str]) -> String {
    let mut line = cli.to_string();
    if let Some(p) = profile {
        line.push_str(" --profile ");
        line.push_str(p);
    }
    for a in args {
        line.push(' ');
        line.push_str(a);
    }
    line
}

fn reason(stdout: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(stdout).ok()?;
    v.pointer("/error/reason")?.as_str().map(str::to_string)
}

/// Whether an exit 2's error is about the profile: the family's errors give
/// it a reason (`profile_required`, `profile_unknown`, `profile_invalid`);
/// older CLIs only say so in the message.
fn asks_for_a_profile(stdout: &[u8]) -> bool {
    let Ok(v) = serde_json::from_slice::<Value>(stdout) else {
        return false;
    };
    if let Some(r) = v.pointer("/error/reason").and_then(Value::as_str) {
        return r.starts_with("profile_");
    }
    v.pointer("/error/code").and_then(Value::as_str) == Some("usage")
        && v.pointer("/error/message")
            .and_then(Value::as_str)
            .is_some_and(|m| m.contains("profile"))
}

#[cfg(test)]
pub mod test_support {
    use std::path::{Path, PathBuf};

    /// A stand-in provider CLI: answers each command from
    /// `answers/<args joined by _>` (`<exit code>\n<stdout>`), exit 0 with
    /// `{}` when there is none, and logs every call to `calls.log`.
    pub fn fake_cli(dir: &Path, name: &str) -> PathBuf {
        std::fs::create_dir_all(dir.join("answers")).unwrap();
        let body = format!(
            r#"dir='{dir}'
printf '%s\n' "$*" >> "$dir/calls.log"
key=$(printf '%s' "$*" | tr ' /' '__')
f="$dir/answers/$key"
if [ -f "$dir/answers/sleep" ]; then sleep "$(cat "$dir/answers/sleep")"; fi
if [ ! -f "$f" ]; then printf '%s' '{{"schema":"none/v1"}}'; exit 0; fi
code=$(head -n 1 "$f")
tail -n +2 "$f"
exit "$code"
"#,
            dir = dir.display()
        );
        crate::process::test_support::script(dir, name, &body)
    }

    /// Have the fake answer `args` (joined by spaces) with `code` and `body`.
    pub fn answer(dir: &Path, args: &str, code: i32, body: &str) {
        let key = args.replace([' ', '/'], "_");
        std::fs::write(dir.join("answers").join(key), format!("{code}\n{body}")).unwrap();
    }

    pub fn calls(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use serde_json::json;

    fn login(dir: &Path) -> Login {
        Login::at("exb", fake_cli(dir, "exb"), Some("main"))
    }
    use std::path::Path;

    #[test]
    fn each_exit_code_has_its_status() {
        let tmp = tempfile::tempdir().unwrap();
        let l = login(tmp.path());
        let cases: &[(i32, &str, &str)] = &[
            (0, r#"{"schema":"balance/v1","x":1}"#, STATUS_OK),
            (0, r#"{"schema":"other/v1"}"#, STATUS_ERROR),
            (0, "not json", STATUS_ERROR),
            (
                3,
                r#"{"error":{"code":"auth","reason":"session_expired"}}"#,
                STATUS_NEEDS_LOGIN,
            ),
            (
                3,
                r#"{"error":{"code":"auth","reason":"key_not_read"}}"#,
                STATUS_KEYCHAIN,
            ),
            (
                2,
                r#"{"error":{"code":"usage","reason":"profile_unknown"}}"#,
                STATUS_NEEDS_PROFILE,
            ),
            (
                2,
                r#"{"error":{"code":"usage","message":"needs `--profile <NAME>`"}}"#,
                STATUS_NEEDS_PROFILE,
            ),
            (
                2,
                r#"{"error":{"code":"usage","message":"unknown command"}}"#,
                STATUS_PROVIDER_DOWN,
            ),
            (4, "", STATUS_NOT_PUBLISHED),
            (5, "", STATUS_PROVIDER_DOWN),
            (1, "", STATUS_PROVIDER_DOWN),
        ];
        for (code, body, want) in cases {
            answer(tmp.path(), "--profile main balance --json", *code, body);
            let pulled = l.read(&["balance", "--json"], DATA_TIMEOUT);
            let got = match l.classify(&["balance", "--json"], "balance/v1", pulled) {
                Ok(_) => STATUS_OK,
                Err(f) => f.status,
            };
            assert_eq!(got, *want, "exit {code} {body}");
        }
    }

    #[test]
    fn a_hung_cli_is_stopped_and_held_back() {
        let tmp = tempfile::tempdir().unwrap();
        let l = login(tmp.path());
        std::fs::write(tmp.path().join("answers/sleep"), "5").unwrap();
        let pulled = l.read(&["balance", "--json"], Duration::from_millis(300));
        assert!(matches!(pulled, Pulled::Unresponsive));
        assert!(pulled.wants_a_person());
        let failure = l.classify(&["balance"], "balance/v1", pulled).unwrap_err();
        assert_eq!(failure.status, STATUS_NO_ANSWER);
        let mut held = HeldBack::default();
        held.note("exb", &Pulled::Unresponsive, &failure);
        assert_eq!(held.get("exb").unwrap().status, STATUS_HELD_BACK);
        assert!(held.get("other").is_none());
    }

    #[test]
    fn the_profile_goes_first_and_nothing_is_on_stdin() {
        let tmp = tempfile::tempdir().unwrap();
        let l = login(tmp.path());
        answer(
            tmp.path(),
            "--profile main positions --json",
            0,
            &json!({"schema":"p/v1"}).to_string(),
        );
        assert!(matches!(
            l.read(&["positions", "--json"], DATA_TIMEOUT),
            Pulled::Data(_)
        ));
        assert_eq!(calls(tmp.path()), vec!["--profile main positions --json"]);
        assert_eq!(l.login_command(), "exb --profile main auth login");
    }

    #[test]
    fn a_profile_in_doubt_or_a_missing_cli_reads_nothing() {
        let refused = SourceProfile::Refused("two entities name two profiles".into());
        assert_eq!(
            Login::open("exb", &refused, None).unwrap_err().status,
            STATUS_NEEDS_PROFILE
        );
        let missing = Login::open("no-such-cli-here", &SourceProfile::Unnamed, None).unwrap_err();
        assert_eq!(missing.status, STATUS_NOT_INSTALLED);
    }
}
