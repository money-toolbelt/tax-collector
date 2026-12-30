//! `taxc pull`: run the provider CLIs the entities link, and write what they
//! answer into the data root at the paths and in the envelopes tax-engine
//! reads.
//!
//! | Section | Registry | File |
//! |---|---|---|
//! | `positions` | `tax_core::positions::POSITION_SOURCES` | `positions/<as of>/<cli>.json`, `tax-position/v1` |
//! | `trades` | `tax_core::trades::TRADE_SOURCES` | `trades/<year>/<cli>.json`, `tax-trades/v1` |
//! | `income` | `tax_core::income::INCOME_SOURCES` | `income/<year>/<cli>.json`, `tax-income/v1` |
//!
//! Which CLIs run comes from `entities.json`: each entity's `source_cli`,
//! read as the profile its `source_profile` names (one CLI is read as one
//! login, so entities naming two profiles of it are refused, never picked
//! between). A CLI only inactive entities link is skipped unless
//! `--include-inactive` or `--provider` names it.
//!
//! Each capture is all-or-nothing: every feed it needs must answer, or
//! nothing of it is written and the stored capture stays as it was. Every
//! capture says what it came to, in the status vocabulary of
//! [`crate::provider`], and the run's record goes to `collector-status.json`.
//! A capture written is stamped with the login it read (`profile`), and a
//! file that holds another login's capture is not replaced.

use std::collections::{BTreeMap, BTreeSet};

use clap::{Args, ValueEnum};
use pk_cli_config::profile::ProfileName;
use pk_cli_core::CliError;
use pk_cli_drive::google::DriveCli;
use serde_json::{json, Map, Value};
use tax_core::drive::{Backend, MemoryRoot};
use tax_core::store::{self as engine_store, Entity, EntityStatus, SourceProfile, Store};
use tax_core::{feed_warning, income, positions, trades};

use crate::layout;
use crate::provider::{self, Failure, HeldBack, Login, Pulled};
use crate::root::Root;

/// The DTO `--json` prints, `tax-collector-pull/v1`.
pub const SCHEMA: &str = "tax-collector-pull";
/// `collector-status.json` in the data root.
pub const STATUS_SCHEMA: &str = "tax-collector-status/v1";
/// Read, but the data root did not take the write.
pub const STATUS_WRITE_FAILED: &str = "write-failed";
/// Another pull holds the lock.
pub const PULL_RUNNING: pk_cli_core::Reason = pk_cli_core::Reason::Provider("pull_running");

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum Section {
    Positions,
    Trades,
    Income,
}

impl Section {
    pub const ALL: [Section; 3] = [Section::Positions, Section::Trades, Section::Income];

    pub fn as_str(self) -> &'static str {
        match self {
            Section::Positions => "positions",
            Section::Trades => "trades",
            Section::Income => "income",
        }
    }

    fn serves(self, cli: &str) -> bool {
        match self {
            Section::Positions => positions::source_for(cli).is_some(),
            Section::Trades => trades::source_for(cli).is_some(),
            Section::Income => income::source_for(cli).is_some(),
        }
    }

    fn rel(self, cli: &str, year: u16, as_of: &str) -> String {
        match self {
            Section::Positions => positions::rel(as_of, cli),
            Section::Trades => trades::rel(year, cli),
            Section::Income => income::rel(year, cli),
        }
    }
}

#[derive(Args, Debug, Clone, Default)]
pub struct PullArgs {
    /// taxc's Drive profile: the Google account whose data root this writes.
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,
    /// The tax year of the trades and income captures (default: this year).
    #[arg(long, value_name = "YYYY")]
    pub year: Option<u16>,
    /// Only this provider CLI (repeatable).
    #[arg(long = "provider", value_name = "CLI")]
    pub providers: Vec<String>,
    /// Only this section (repeatable).
    #[arg(long = "only", value_enum, value_name = "SECTION")]
    pub only: Vec<Section>,
    /// Also run CLIs whose entities are all winding down or closed.
    #[arg(long)]
    pub include_inactive: bool,
    /// List the captures and their commands; run nothing and write nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Do not ask before writing (needed without a terminal; the schedule
    /// passes it).
    #[arg(long)]
    pub force: bool,
}

/// The run's clock: the day captures are dated, and now for the record.
pub struct Env {
    pub as_of: String,
    pub now: i64,
    /// Where the provider CLIs are, instead of `PATH` (tests).
    pub bin_dir: Option<std::path::PathBuf>,
    /// Where the lock that keeps to one writer at a time lives: a pull, or
    /// `taxc docs index`.
    pub lock_dir: std::path::PathBuf,
}

impl Env {
    /// Today, with the lock in taxc's config directory. A pull without its
    /// lock does not run.
    pub fn today(now: i64) -> Result<Env, CliError> {
        Ok(Env::at(now, crate::root::lock_dir()?))
    }

    /// The day `now` falls on, with the lock in `lock_dir`.
    pub fn at(now: i64, lock_dir: std::path::PathBuf) -> Env {
        Env {
            as_of: pk_cli_core::dates::fmt_iso(pk_cli_core::dates::civil_from_unix_local(now)),
            now,
            bin_dir: None,
            lock_dir,
        }
    }
}

/// What a pull checks before it reads anything: the profile, the year, and
/// that each `--provider` is a CLI some registry knows.
pub struct Checked {
    pub profile: ProfileName,
    pub year: u16,
}

pub fn check(cli: &DriveCli, args: &PullArgs, env: &Env) -> Result<Checked, CliError> {
    let this_year: u16 = env.as_of[..4].parse().expect("an ISO date");
    let year = args.year.unwrap_or(this_year);
    if year > this_year || year < 2000 {
        return Err(CliError::Usage(format!(
            "--year {year}: a pull reads a year from 2000 to this one ({this_year})"
        )));
    }
    for p in &args.providers {
        if !Section::ALL.iter().any(|s| s.serves(p)) {
            let mut known: BTreeSet<&str> = BTreeSet::new();
            known.extend(positions::source_clis());
            known.extend(trades::source_clis());
            known.extend(income::source_clis());
            return Err(CliError::Usage(format!(
                "--provider {p}: no capture reads that CLI; known: {}",
                known.into_iter().collect::<Vec<_>>().join(", ")
            )));
        }
    }
    let profile = cli.profile(args.profile.as_deref())?;
    Ok(Checked { profile, year })
}

/// Whether a planned capture runs, and why not.
#[derive(Debug, Clone, PartialEq)]
enum Gate {
    Run,
    /// Inactive entities, run because a flag asked.
    Forced(EntityStatus, &'static str),
    Filtered(String),
    Inactive(EntityStatus),
}

impl Gate {
    fn runs(&self) -> bool {
        matches!(self, Gate::Run | Gate::Forced(..))
    }
}

/// One capture the run would make.
struct Planned {
    section: Section,
    cli: String,
    profile: SourceProfile,
    status: EntityStatus,
    rel: String,
    gate: Gate,
}

/// The most active status among the entities linking `cli`.
fn status_of(entities: &[Entity], cli: &str) -> EntityStatus {
    entities
        .iter()
        .filter(|e| e.linked_cli() == Some(cli))
        .map(Entity::lifecycle)
        .min()
        .unwrap_or(EntityStatus::Active)
}

/// Why a pull with no flags (the schedule's) does not run `cli`, or `None`
/// when it does.
pub fn not_run_reason(entities: &[Entity], cli: &str) -> Option<String> {
    if !Section::ALL.iter().any(|s| s.serves(cli)) {
        return Some("no capture reads it".into());
    }
    let status = status_of(entities, cli);
    (!status.is_active()).then(|| format!("its entities are {}", status.as_str()))
}

fn plan(entities: &[Entity], args: &PullArgs, year: u16, as_of: &str) -> Vec<Planned> {
    let mut clis: Vec<&str> = Vec::new();
    for e in entities {
        if let Some(cli) = e.linked_cli() {
            if !clis.contains(&cli) {
                clis.push(cli);
            }
        }
    }
    let mut out = Vec::new();
    for section in Section::ALL {
        for cli in clis.iter().copied().filter(|c| section.serves(c)) {
            let status = status_of(entities, cli);
            let named = args.providers.iter().any(|p| p == cli);
            let gate = if !args.only.is_empty() && !args.only.contains(&section) {
                Gate::Filtered(format!("not requested (--only {})", only_list(&args.only)))
            } else if !args.providers.is_empty() && !named {
                Gate::Filtered("not requested (--provider)".into())
            } else if status.is_active() {
                Gate::Run
            } else if named {
                Gate::Forced(status, "--provider")
            } else if args.include_inactive {
                Gate::Forced(status, "--include-inactive")
            } else {
                Gate::Inactive(status)
            };
            out.push(Planned {
                section,
                cli: cli.to_string(),
                profile: engine_store::source_profile(entities, cli),
                status,
                rel: section.rel(cli, year, as_of),
                gate,
            });
        }
    }
    out
}

fn only_list(only: &[Section]) -> String {
    only.iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The commands a capture runs, as a person would type them.
fn commands(
    section: Section,
    cli: &str,
    profile: Option<&str>,
    year: u16,
    as_of: &str,
) -> Vec<String> {
    let line = |args: &[&str]| provider::command_line(cli, profile, args);
    match section {
        Section::Positions => positions::source_for(cli)
            .map(|s| s.commands.iter().map(|c| line(c.args)).collect())
            .unwrap_or_default(),
        Section::Trades => {
            let windows = trades::month_windows(year, &through(year, as_of));
            trades::source_for(cli)
                .map(|s| {
                    s.commands
                        .iter()
                        .map(|c| {
                            let (since, until) = match (windows.first(), windows.last()) {
                                (Some(f), Some(l)) => (f.0.as_str(), l.1.as_str()),
                                _ => ("", ""),
                            };
                            let args = (c.command)("<month start>", "<month end>");
                            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                            format!("{}  (each month {since} to {until})", line(&refs))
                        })
                        .collect()
                })
                .unwrap_or_default()
        }
        Section::Income => {
            let (since, until) = (format!("{year}-01-01"), format!("{year}-12-31"));
            income::source_for(cli)
                .map(|s| {
                    s.commands
                        .iter()
                        .map(|c| {
                            let args = (c.command)(&since, &until);
                            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                            line(&refs)
                        })
                        .collect()
                })
                .unwrap_or_default()
        }
    }
}

/// The last day of `year` a pull on `as_of` can read.
fn through(year: u16, as_of: &str) -> String {
    if as_of.starts_with(&year.to_string()) {
        as_of.to_string()
    } else {
        format!("{year}-12-31")
    }
}

/// Asked once the plan is known and before any provider runs.
pub type Confirm<'a> = &'a mut dyn FnMut(&str) -> Result<(), CliError>;

/// What `run` came to: the DTO, and the exit code the command ends with.
pub struct Outcome {
    pub dto: Value,
    pub exit: i32,
}

pub fn run(
    cli: &DriveCli,
    checked: &Checked,
    args: &PullArgs,
    env: &Env,
    confirm: Confirm<'_>,
) -> Result<Outcome, CliError> {
    let Checked { profile, year } = checked;
    let year = *year;
    cli.require_configured(profile)?;
    let root = Root::open(cli, profile)?;
    let entities = load_entities(&root)?;
    let planned = plan(&entities, args, year, &env.as_of);
    let unlinked: Vec<&String> = args
        .providers
        .iter()
        .filter(|p| !planned.iter().any(|c| &c.cli == *p))
        .collect();

    let mut rows: Vec<Value> = planned
        .iter()
        .map(|c| {
            json!({
                "section": c.section.as_str(),
                "provider": c.cli,
                "profile": c.profile.name(),
                "entity_status": c.status.as_str(),
                "path": c.rel,
                "commands": commands(c.section, &c.cli, c.profile.name(), year, &env.as_of),
                "runs": c.gate.runs(),
                "status": Value::Null,
                "note": gate_note(&c.gate),
                "written": false,
            })
        })
        .collect();
    let mut dto = json!({
        "profile": profile.as_str(),
        "root": {"id": root.folder.id, "name": root.folder.name},
        "year": year,
        "as_of": env.as_of,
        "dry_run": args.dry_run,
        "unlinked": unlinked,
        "captures": [],
        "counts": {},
        "status_written": false,
    });
    if args.dry_run {
        dto["captures"] = json!(rows);
        return Ok(Outcome { dto, exit: 0 });
    }
    let running = planned.iter().filter(|c| c.gate.runs()).count();
    if running == 0 {
        for row in rows.iter_mut() {
            row["status"] = json!(provider::STATUS_SKIPPED);
        }
        dto["counts"] = counts(&rows);
        dto["captures"] = json!(rows);
        return Ok(Outcome { dto, exit: 0 });
    }
    confirm(&format!(
        "Run {running} capture(s) and write what they answer to the data root `{}`?",
        root.folder.name
    ))?;

    // One writer at a time on this Mac (a pull, or `taxc docs index`): a
    // second pull would run the same CLIs again (and raise their dialogs
    // again) and write over the first one's files.
    let _running = pull_lock(&env.lock_dir)?;
    let mut held = HeldBack::default();
    for (c, row) in planned.iter().zip(rows.iter_mut()) {
        if !c.gate.runs() {
            row["status"] = json!(provider::STATUS_SKIPPED);
            continue;
        }
        let stored = match read_stored(&root, &c.rel) {
            Ok(stored) => stored,
            Err(f) => {
                row["status"] = json!(f.status);
                row["note"] = json!(f.note);
                continue;
            }
        };
        if let Some(why) = other_login(&entities, &c.cli, &c.profile, stored.as_ref()) {
            row["status"] = json!(provider::STATUS_OTHER_LOGIN);
            row["note"] = json!(why);
            continue;
        }
        let result = Login::open(&c.cli, &c.profile, env.bin_dir.as_deref()).and_then(|login| {
            match c.section {
                Section::Positions => capture_positions(&login, &mut held, &env.as_of),
                Section::Trades => {
                    capture_trades(&login, &mut held, year, &env.as_of, stored.as_ref())
                }
                Section::Income => capture_income(&login, &mut held, year, &env.as_of),
            }
        });
        match result {
            Ok(Captured { snapshot, note }) => {
                let note = match &c.gate {
                    Gate::Forced(..) => format!("{}; {note}", gate_note(&c.gate)),
                    _ => note,
                };
                // Written as soon as it is read: a Drive failure costs this
                // capture, not the run's others.
                match pretty(&snapshot).and_then(|text| root.write(&c.rel, &text)) {
                    Ok(()) => {
                        row["status"] = json!(provider::STATUS_OK);
                        row["note"] = json!(note);
                        row["written"] = json!(true);
                    }
                    Err(e) => {
                        row["status"] = json!(STATUS_WRITE_FAILED);
                        row["note"] = json!(format!(
                            "read, but the data root did not take it: {e}; the stored capture \
                             is as it was"
                        ));
                    }
                }
            }
            Err(f) => {
                row["status"] = json!(f.status);
                row["note"] = json!(f.note);
            }
        }
    }

    dto["counts"] = counts(&rows);
    dto["captures"] = json!(rows);
    let record = json!({
        "schema": STATUS_SCHEMA,
        "pulled_at": pk_cli_core::dates::fmt_rfc3339(env.now),
        "as_of": env.as_of,
        "year": year,
        "counts": dto["counts"],
        "captures": dto["captures"].as_array().unwrap().iter().map(|r| json!({
            "section": r["section"], "provider": r["provider"], "path": r["path"],
            "status": r["status"], "note": r["note"], "written": r["written"],
        })).collect::<Vec<_>>(),
    });
    let recorded = pretty(&record).and_then(|text| root.write(layout::STATUS_FILE, &text));
    dto["status_written"] = json!(recorded.is_ok());
    if let Err(e) = &recorded {
        dto["status_error"] = json!(e.to_string());
    }
    let exit = match exit_code(&rows) {
        0 if recorded.is_err() => 5,
        code => code,
    };
    Ok(Outcome { dto, exit })
}

fn gate_note(gate: &Gate) -> String {
    match gate {
        Gate::Run => String::new(),
        Gate::Forced(status, by) => {
            format!("its entities are {}; run because of {by}", status.as_str())
        }
        Gate::Filtered(why) => why.clone(),
        Gate::Inactive(status) => format!(
            "its entities are {}: not run (`--include-inactive` or `--provider` runs it)",
            status.as_str()
        ),
    }
}

fn counts(rows: &[Value]) -> Value {
    let mut by: BTreeMap<String, usize> = BTreeMap::new();
    for r in rows {
        if let Some(s) = r["status"].as_str() {
            *by.entry(s.to_string()).or_default() += 1;
        }
    }
    json!(by)
}

/// The exit a pull ends with, by the most pressing status among its
/// captures: 3 when a person must sign in or answer a dialog, 5 when a
/// provider was down or did not answer or Drive did not take a write, 1 for
/// any other failure, 4 when a
/// provider has published nothing yet, else 0.
fn exit_code(rows: &[Value]) -> i32 {
    let has = |statuses: &[&str]| {
        rows.iter()
            .any(|r| r["status"].as_str().is_some_and(|s| statuses.contains(&s)))
    };
    if has(&[provider::STATUS_NEEDS_LOGIN, provider::STATUS_KEYCHAIN]) {
        3
    } else if has(&[
        provider::STATUS_PROVIDER_DOWN,
        provider::STATUS_NO_ANSWER,
        STATUS_WRITE_FAILED,
    ]) {
        5
    } else if has(&[
        provider::STATUS_ERROR,
        provider::STATUS_NEEDS_PROFILE,
        provider::STATUS_NOT_INSTALLED,
        provider::STATUS_OTHER_LOGIN,
        provider::STATUS_HELD_BACK,
    ]) {
        1
    } else if has(&[provider::STATUS_NOT_PUBLISHED]) {
        4
    } else {
        0
    }
}

fn load_entities(root: &Root) -> Result<Vec<Entity>, CliError> {
    let Some(text) = root.read(engine_store::ENTITIES_FILE)? else {
        return Ok(Vec::new());
    };
    let store = Store::new(Backend::new(MemoryRoot::new([(
        engine_store::ENTITIES_FILE.to_string(),
        text,
    )])));
    store
        .load_entities()
        .map_err(|e| CliError::Other(format!("the data root's {}", e)))
}

/// The capture stored at `rel`. One that is there and does not read as a
/// JSON object is a failure of that capture: it is left as it is, never
/// written over unseen. A data root that does not answer is too.
fn read_stored(root: &Root, rel: &str) -> Result<Option<Value>, Failure> {
    let text = root.read(rel).map_err(|e| {
        Failure::new(
            provider::STATUS_ERROR,
            format!("the stored capture could not be read: {e}; nothing was run"),
        )
    })?;
    let Some(text) = text else { return Ok(None) };
    match serde_json::from_str::<Value>(&text) {
        Ok(v) if v.is_object() => Ok(Some(v)),
        _ => Err(Failure::new(
            provider::STATUS_ERROR,
            format!(
                "the stored {rel} does not read as a capture, so it is left as it is and \
                 nothing was run; put it right or move it away"
            ),
        )),
    }
}

/// The lock held for a whole pull: a second pull is refused, not queued.
/// The one lock every writer of captures and the docs index holds on this
/// Mac: a pull, and `taxc docs index`. Released when the file is dropped.
pub(crate) fn pull_lock(dir: &std::path::Path) -> Result<std::fs::File, CliError> {
    std::fs::create_dir_all(dir).map_err(|e| CliError::Other(format!("{}: {e}", dir.display())))?;
    let path = dir.join("pull.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| CliError::Other(format!("{}: {e}", path.display())))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(CliError::Other(
            "another taxc pull or docs index is running on this Mac; nothing was run".into(),
        )
        .because(PULL_RUNNING)
        .with_remedy("let it finish; its report is in collector-status.json")),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(CliError::Other(format!("locking {}: {e}", path.display())))
        }
    }
}

/// Why the capture at this path is not replaced: it holds another login's.
/// One recorded under a profile the entities have since renamed is the same
/// login.
fn other_login(
    entities: &[Entity],
    cli: &str,
    profile: &SourceProfile,
    stored: Option<&Value>,
) -> Option<String> {
    let recorded = stored?.get("profile").and_then(Value::as_str)?;
    let wanted = match profile {
        SourceProfile::Refused(_) => return None,
        SourceProfile::Named(p) => Some(p.as_str()),
        SourceProfile::Unnamed => None,
    };
    if wanted == Some(recorded)
        || wanted.is_some() && engine_store::current_profile(entities, cli, recorded) == wanted
    {
        return None;
    }
    Some(format!(
        "the stored capture is of `{cli}` profile `{recorded}`, and this pull would read {}: \
         it is left as it is. Name the profile on the entity, or move the file away",
        match wanted {
            Some(p) => format!("profile `{p}`"),
            None => "no profile".into(),
        }
    ))
}

fn pretty(v: &Value) -> Result<String, CliError> {
    serde_json::to_string_pretty(v)
        .map(|s| s + "\n")
        .map_err(|e| CliError::Other(format!("serializing: {e}")))
}

/// A capture ready to write.
struct Captured {
    snapshot: Value,
    note: String,
}

/// One read, unless the CLI already asked for a person in this run.
fn read(
    held: &mut HeldBack,
    login: &Login,
    args: &[&str],
    timeout: std::time::Duration,
) -> Result<Pulled, Failure> {
    if let Some(f) = held.get(&login.cli) {
        return Err(f);
    }
    let pulled = login.read(args, timeout);
    if pulled.wants_a_person() {
        if let Err(f) = login.classify(args, "", pulled.clone()) {
            held.note(&login.cli, &pulled, &f);
        }
    }
    Ok(pulled)
}

fn stamp(snapshot: &mut Value, login: &Login) {
    if let Some(p) = &login.profile {
        snapshot["profile"] = json!(p);
    }
}

fn capture_positions(login: &Login, held: &mut HeldBack, as_of: &str) -> Result<Captured, Failure> {
    let source = positions::source_for(&login.cli).expect("planned from the registry");
    let mut sources = Map::new();
    let mut skipped: Vec<&str> = Vec::new();
    for cmd in source.commands {
        let pulled = read(held, login, cmd.args, provider::DATA_TIMEOUT)?;
        if !cmd.required && matches!(pulled, Pulled::Unavailable(2)) {
            skipped.push(cmd.schema);
            continue;
        }
        let dto = login.classify(cmd.args, cmd.schema, pulled)?;
        sources.insert(cmd.schema.to_string(), dto);
    }
    let n = sources.len();
    let mut snapshot = json!({
        "schema": positions::POSITION_SCHEMA,
        "provider": login.cli,
        "as_of": as_of,
        "kind": source.kind.as_str(),
        "sources": Value::Object(sources),
    });
    let mut note = format!("{n} feed(s) captured");
    if !skipped.is_empty() {
        snapshot["skipped"] = json!(skipped);
        note.push_str(&format!(
            "; the installed `{}` lacks {} (update it)",
            login.cli,
            skipped.join(", ")
        ));
    }
    stamp(&mut snapshot, login);
    Ok(Captured { snapshot, note })
}

fn capture_income(
    login: &Login,
    held: &mut HeldBack,
    year: u16,
    as_of: &str,
) -> Result<Captured, Failure> {
    let source = income::source_for(&login.cli).expect("planned from the registry");
    let (since, until) = (format!("{year}-01-01"), format!("{year}-12-31"));
    let mut sources = Map::new();
    let mut rows = 0usize;
    let mut unchecked: Vec<String> = Vec::new();
    for command in source.commands {
        let args = (command.command)(&since, &until);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let answer = read(held, login, &refs, provider::BULK_TIMEOUT)
            .and_then(|pulled| login.classify(&refs, command.schema, pulled));
        match (&command.read, answer) {
            (income::FeedRead::Rows(_), Ok(dto)) => {
                rows += dto
                    .get("items")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                if sources.insert(command.schema.to_string(), dto).is_some() {
                    return Err(Failure::new(
                        provider::STATUS_ERROR,
                        format!(
                            "two `{}` feeds share `{}`; nothing stored",
                            login.cli, command.schema
                        ),
                    ));
                }
            }
            (income::FeedRead::Rows(_), Err(f)) => return Err(f),
            // The provider's own total is a cross-check, read now so a
            // payload its reader cannot use is never stored.
            (income::FeedRead::InterestYtd(check), Ok(dto)) => match check(&dto, &login.cli) {
                Ok(_) => {
                    sources.insert(command.schema.to_string(), dto);
                }
                Err(e) => unchecked.push(e),
            },
            (income::FeedRead::InterestYtd(_), Err(f)) => unchecked.push(f.note),
        }
    }
    let mut snapshot = json!({
        "schema": income::INCOME_SCHEMA,
        "provider": login.cli,
        "year": year,
        "as_of": as_of,
        "sources": Value::Object(sources),
    });
    stamp(&mut snapshot, login);
    let mut note = format!("{rows} income row(s) for {year}");
    if !unchecked.is_empty() {
        note.push_str(&format!(
            "; the provider's own interest total was not captured, so the rows go unchecked ({})",
            unchecked.join("; ")
        ));
    }
    Ok(Captured { snapshot, note })
}

// ------------------------------------------------------------------ trades

/// One stored month that can stand in for a read: its rows per feed and
/// the day they were read.
struct Reused {
    rows: BTreeMap<String, Vec<Value>>,
    fetched: String,
}

/// The first of the month before `as_of`'s.
fn previous_month_start(as_of: &str) -> String {
    let y: i32 = as_of[..4].parse().unwrap_or(0);
    let m: u32 = as_of[5..7].parse().unwrap_or(1);
    let (y, m) = if m == 1 { (y - 1, 12) } else { (y, m - 1) };
    format!("{y:04}-{m:02}-01")
}

/// A row's day: the first of the feed's day fields present, cut to
/// `YYYY-MM-DD`.
fn row_day<'a>(row: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| row.get(*k).and_then(Value::as_str))
        .filter(|d| d.len() >= 10)
        .map(|d| &d[..10])
}

/// The stored months a pull can reuse instead of reading again. Failing
/// closed: any doubt (another login, a feed at another shape revision, a
/// row that falls in no recorded month, a provider whose account ids can
/// change) reuses nothing. A month is reused only when it ended before the
/// previous month began and was read after it ended; a month whose read
/// warned is read again.
fn reusable(
    stored: Option<&Value>,
    source: &trades::TradeSource,
    login: &Login,
    windows: &[(String, String)],
    as_of: &str,
) -> BTreeMap<String, Reused> {
    let none = BTreeMap::new();
    let Some(stored) = stored else { return none };
    if source.account_list.is_some()
        || stored.get("schema").and_then(Value::as_str) != Some(trades::TRADES_SCHEMA)
        || stored.get("profile").and_then(Value::as_str) != login.profile.as_deref()
    {
        return none;
    }
    let Some(recorded) = stored.get("windows").and_then(Value::as_array) else {
        return none;
    };
    let envelope_as_of = stored.get("as_of").and_then(Value::as_str);
    let mut spans: Vec<(String, String, String, bool)> = Vec::new();
    for w in recorded {
        let (Some(since), Some(until)) = (
            w.get(0).and_then(Value::as_str),
            w.get(1).and_then(Value::as_str),
        ) else {
            return none;
        };
        let Some(fetched) = w.get(2).and_then(Value::as_str).or(envelope_as_of) else {
            return none;
        };
        let warned = w
            .get(3)
            .and_then(Value::as_array)
            .is_some_and(|l| !l.is_empty());
        spans.push((since.into(), until.into(), fetched.into(), warned));
    }
    let mut by_month: BTreeMap<String, BTreeMap<String, Vec<Value>>> = BTreeMap::new();
    for command in source.commands {
        let revision = stored
            .get("revisions")
            .and_then(|r| r.get(command.schema))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if revision != u64::from(command.revision) {
            return none;
        }
        let Some(dto) = stored.get("sources").and_then(|s| s.get(command.schema)) else {
            return none;
        };
        if !feed_warning::of(dto).is_empty() && !spans.iter().any(|s| s.3) {
            return none;
        }
        let Some(items) = dto.get("items").and_then(Value::as_array) else {
            return none;
        };
        for row in items {
            let Some(day) = row_day(row, command.day_keys) else {
                return none;
            };
            let mut hits = spans
                .iter()
                .filter(|s| day >= s.0.as_str() && day <= s.1.as_str());
            let (Some(span), None) = (hits.next(), hits.next()) else {
                return none;
            };
            by_month
                .entry(span.0.clone())
                .or_default()
                .entry(command.schema.to_string())
                .or_default()
                .push(row.clone());
        }
    }
    let before = previous_month_start(as_of);
    windows
        .iter()
        .filter_map(|(since, until)| {
            let span = spans.iter().find(|s| &s.0 == since && &s.1 == until)?;
            let settled = until.as_str() < before.as_str() && span.2.as_str() > until.as_str();
            if !settled || span.3 {
                return None;
            }
            let mut rows = by_month.remove(since).unwrap_or_default();
            for command in source.commands {
                rows.entry(command.schema.to_string()).or_default();
            }
            Some((
                since.clone(),
                Reused {
                    rows,
                    fetched: span.2.clone(),
                },
            ))
        })
        .collect()
}

fn capture_trades(
    login: &Login,
    held: &mut HeldBack,
    year: u16,
    as_of: &str,
    stored: Option<&Value>,
) -> Result<Captured, Failure> {
    let source = trades::source_for(&login.cli).expect("planned from the registry");
    let windows = trades::month_windows(year, &through(year, as_of));
    let reused = reusable(stored, source, login, &windows, as_of);
    // Per feed: each month's rows, newest first as the CLI serves them, in
    // month order; and the first response, the union's base.
    let mut monthly: BTreeMap<&str, Vec<Vec<Value>>> = source
        .commands
        .iter()
        .map(|c| (c.schema, Vec::new()))
        .collect();
    let mut base: BTreeMap<&str, Option<Value>> =
        source.commands.iter().map(|c| (c.schema, None)).collect();
    let mut spans: Vec<Value> = Vec::new();
    let mut fresh = 0usize;
    for (since, until) in &windows {
        if let Some(month) = reused.get(since) {
            for (schema, rows) in &month.rows {
                if let Some(slot) = monthly.get_mut(schema.as_str()) {
                    slot.push(rows.clone());
                }
            }
            spans.push(json!([since, until, month.fetched]));
            continue;
        }
        fresh += 1;
        let mut warned: Vec<feed_warning::FeedWarning> = Vec::new();
        for command in source.commands {
            let args = (command.command)(since, until);
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let refused = |f: Failure| {
                Failure::new(
                    f.status,
                    format!(
                        "{} ({since} to {until}); nothing of {year} was written, since a part of \
                         the year stored as the whole would understate it",
                        f.note
                    ),
                )
            };
            let pulled = read(held, login, &refs, provider::BULK_TIMEOUT).map_err(refused)?;
            let mut dto = login
                .classify(&refs, command.schema, pulled)
                .map_err(refused)?;
            if !dto.is_object() {
                return Err(refused(Failure::new(
                    provider::STATUS_ERROR,
                    format!(
                        "`{}` answered something other than an object",
                        login.shown(&refs)
                    ),
                )));
            }
            let rows = match dto.as_object_mut().and_then(|o| o.remove("items")) {
                Some(Value::Array(rows)) => rows,
                _ => Vec::new(),
            };
            for w in feed_warning::of(&dto) {
                if !warned.contains(&w) {
                    warned.push(w);
                }
            }
            monthly
                .get_mut(command.schema)
                .expect("declared")
                .push(rows);
            let slot = base.get_mut(command.schema).expect("declared");
            match slot {
                Some(b) => merge_warnings(b, &dto),
                None => *slot = Some(dto),
            }
        }
        let month = [(since.clone(), until.clone())];
        let warnings: Vec<Value> = warned
            .iter()
            .filter(|w| feed_warning::taints(w, &month, &[])[0])
            .map(feed_warning::FeedWarning::to_value)
            .collect();
        spans.push(if warnings.is_empty() {
            json!([since, until, as_of])
        } else {
            json!([since, until, as_of, warnings])
        });
    }

    let mut rows = 0usize;
    let mut sources = Map::new();
    for command in source.commands {
        let items = fold(monthly.remove(command.schema).unwrap_or_default());
        rows += items.len();
        let first = base.remove(command.schema).flatten().or_else(|| {
            let mut dto = stored?.get("sources")?.get(command.schema)?.clone();
            dto.as_object_mut()?.remove("warnings");
            Some(dto)
        });
        let mut dto = match first {
            Some(v) if v.is_object() => v,
            _ => json!({ "schema": command.schema }),
        };
        let obj = dto.as_object_mut().expect("an object");
        for field in command.per_response_fields {
            obj.remove(*field);
        }
        obj.insert("items".into(), Value::Array(items));
        sources.insert(command.schema.to_string(), dto);
    }
    let mut snapshot = json!({
        "schema": trades::TRADES_SCHEMA,
        "provider": login.cli,
        "year": year,
        "as_of": as_of,
        "sources": Value::Object(sources),
    });
    if !spans.is_empty() {
        snapshot["windows"] = json!(spans);
    }
    let revisions: Map<String, Value> = source
        .commands
        .iter()
        .filter(|c| c.revision > 0)
        .map(|c| (c.schema.to_string(), json!(c.revision)))
        .collect();
    if !revisions.is_empty() {
        snapshot["revisions"] = Value::Object(revisions);
    }
    stamp(&mut snapshot, login);
    Ok(Captured {
        snapshot,
        note: format!(
            "{rows} transaction(s) for {year}: {fresh} month(s) read, {} reused",
            reused.len()
        ),
    })
}

/// Join a later response's warnings to the base's.
fn merge_warnings(base: &mut Value, more: &Value) {
    let Some(extra) = more.get("warnings").and_then(Value::as_array) else {
        return;
    };
    let list = base
        .as_object_mut()
        .map(|o| o.entry("warnings").or_insert_with(|| json!([])));
    if let Some(Value::Array(list)) = list {
        for w in extra {
            if !list.contains(w) {
                list.push(w.clone());
            }
        }
    }
}

/// The months' rows as one list, newest first like one response. A row
/// served twice (by `id` within its `account_id`) is kept once; a row with
/// no `id` is always kept.
fn fold(monthly: Vec<Vec<Value>>) -> Vec<Value> {
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut items = Vec::new();
    for month in monthly.into_iter().rev() {
        for row in month {
            if let Some(id) = row.get("id").and_then(Value::as_str) {
                let account = row
                    .get("account_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !seen.insert((account.to_string(), id.to_string())) {
                    continue;
                }
            }
            items.push(row);
        }
    }
    items
}

/// The human view.
pub fn render(v: &Value) {
    println!(
        "data root `{}`, {} as of {}{}",
        v["root"]["name"].as_str().unwrap_or("?"),
        v["year"],
        v["as_of"].as_str().unwrap_or("?"),
        if v["dry_run"] == true {
            " (dry run: nothing run)"
        } else {
            ""
        }
    );
    for c in v["captures"].as_array().into_iter().flatten() {
        let status = c["status"].as_str().unwrap_or(if c["runs"] == true {
            "would run"
        } else {
            "skipped"
        });
        println!(
            "  {:9} {:6} {:16} {}",
            c["section"].as_str().unwrap_or(""),
            c["provider"].as_str().unwrap_or(""),
            status,
            c["note"].as_str().unwrap_or("")
        );
        if v["dry_run"] == true && c["runs"] == true {
            for cmd in c["commands"].as_array().into_iter().flatten() {
                println!("      {}", cmd.as_str().unwrap_or(""));
            }
        }
    }
    for p in v["unlinked"].as_array().into_iter().flatten() {
        println!(
            "  --provider {}: no entity links it",
            p.as_str().unwrap_or("")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::test_support::{Harness, PROFILE};
    use crate::provider::test_support::{answer, calls, fake_cli};

    /// A CLI every section reads (from the engine's own registries).
    const ALL: &str = "rhd";
    /// Another, for a second login.
    const OTHER: &str = "alp";
    const YEAR: u16 = 2026;

    struct World {
        h: Harness,
        bins: tempfile::TempDir,
    }

    fn profile() -> ProfileName {
        ProfileName::parse(PROFILE).unwrap()
    }

    fn entity(id: &str, cli: &str, profile: Option<&str>, status: &str) -> Value {
        let mut e = json!({"id": id, "name": format!("Invented {id}"), "kind": "brokerage",
            "status": status, "source_cli": cli});
        if let Some(p) = profile {
            e["source_profile"] = json!(p);
        }
        e
    }

    impl World {
        fn new(entities: &[Value]) -> World {
            let h = Harness::new();
            h.signed_in();
            let (root, _) = Root::open_or_make(&h.cli(), &profile(), h.tmp.path()).unwrap();
            root.write(
                "entities.json",
                &json!({"schema": "tax-entities/v1", "entities": entities}).to_string(),
            )
            .unwrap();
            World {
                h,
                bins: tempfile::tempdir().unwrap(),
            }
        }

        fn root(&self) -> Root {
            Root::open(&self.h.cli(), &profile()).unwrap()
        }

        /// The fake `cli`'s directory (its answers and its call log).
        fn dir(&self, cli: &str) -> std::path::PathBuf {
            self.bins.path().join(format!("{cli}.d"))
        }

        /// A fake `cli` answering every command the registries give it, as
        /// `profile`, with one invented row per trades month.
        fn cli(&self, cli: &str, profile: Option<&str>, as_of: &str) {
            let dir = self.dir(cli);
            std::fs::create_dir_all(&dir).unwrap();
            let bin = fake_cli(&dir, cli);
            std::fs::copy(&bin, self.bins.path().join(cli)).unwrap();
            let line = |args: &[&str]| {
                let mut v: Vec<&str> = Vec::new();
                if let Some(p) = profile {
                    v.extend(["--profile", p]);
                }
                v.extend_from_slice(args);
                v.join(" ")
            };
            if let Some(s) = positions::source_for(cli) {
                for c in s.commands {
                    answer(
                        &dir,
                        &line(c.args),
                        0,
                        &json!({"schema": c.schema, "items": []}).to_string(),
                    );
                }
            }
            if let Some(s) = trades::source_for(cli) {
                for (since, until) in trades::month_windows(YEAR, as_of) {
                    for c in s.commands {
                        let args = (c.command)(&since, &until);
                        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                        let row = json!({"id": format!("t-{since}"), c.day_keys[0]: format!("{}05", &since[..8])});
                        answer(
                            &dir,
                            &line(&refs),
                            0,
                            &json!({"schema": c.schema, "items": [row]}).to_string(),
                        );
                    }
                }
            }
            if let Some(s) = income::source_for(cli) {
                for c in s.commands {
                    let args = (c.command)(&format!("{YEAR}-01-01"), &format!("{YEAR}-12-31"));
                    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                    answer(
                        &dir,
                        &line(&refs),
                        0,
                        &json!({"schema": c.schema, "items": []}).to_string(),
                    );
                }
            }
        }

        /// Have every command of `cli` answer `code` with `body`.
        fn all_answer(&self, cli: &str, code: i32, body: &str) {
            for entry in std::fs::read_dir(self.dir(cli).join("answers")).unwrap() {
                std::fs::write(entry.unwrap().path(), format!("{code}\n{body}")).unwrap();
            }
        }

        fn calls(&self, cli: &str) -> Vec<String> {
            calls(&self.dir(cli))
        }

        fn pull_with(&self, args: &PullArgs, as_of: &str) -> Outcome {
            let env = Env {
                as_of: as_of.into(),
                now: 1_767_225_600,
                bin_dir: Some(self.bins.path().to_path_buf()),
                lock_dir: self.h.tmp.path().to_path_buf(),
            };
            let cli = self.h.cli();
            let checked = check(&cli, args, &env).unwrap();
            let mut yes = |_: &str| Ok(());
            run(&cli, &checked, args, &env, &mut yes).unwrap()
        }

        fn pull(&self, as_of: &str) -> Outcome {
            self.pull_with(
                &PullArgs {
                    profile: Some(PROFILE.into()),
                    ..Default::default()
                },
                as_of,
            )
        }

        /// The data root as tax-engine sees it.
        fn store(&self) -> Store {
            let root = self.root();
            let files: Vec<(String, String)> = root
                .list("")
                .unwrap()
                .into_iter()
                .map(|e| {
                    let text = root.read(&e.rel).unwrap().unwrap();
                    (e.rel, text)
                })
                .collect();
            Store::new(Backend::new(MemoryRoot::new(files)))
        }
    }

    fn statuses(o: &Outcome) -> Vec<(String, String, String)> {
        o.dto["captures"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["section"].as_str().unwrap().to_string(),
                    c["provider"].as_str().unwrap().to_string(),
                    c["status"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect()
    }

    fn row<'a>(o: &'a Outcome, section: &str, cli: &str) -> &'a Value {
        o.dto["captures"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["section"] == section && c["provider"] == cli)
            .unwrap()
    }

    #[test]
    fn each_capture_lands_where_tax_engine_reads_it() {
        let w = World::new(&[entity("e1", ALL, Some("main"), "active")]);
        w.cli(ALL, Some("main"), "2026-03-15");
        let o = w.pull("2026-03-15");
        assert_eq!(o.exit, 0, "{}", o.dto);
        for (_, _, status) in statuses(&o) {
            assert_eq!(status, "ok", "{}", o.dto);
        }
        let store = w.store();
        let latest = positions::read_latest_snapshots(&store, None).unwrap();
        assert_eq!(latest.snapshots.len(), 1);
        assert_eq!(latest.snapshots[0]["provider"], ALL);
        assert_eq!(latest.snapshots[0]["profile"], "main");
        assert_eq!(latest.snapshots[0]["as_of"], "2026-03-15");

        let (snaps, unread) = trades::read_captures(&store, YEAR).unwrap();
        assert!(unread.is_empty());
        assert_eq!(snaps.len(), 1);
        assert!(trades::provider_trades(&snaps[0]).is_some());
        assert_eq!(snaps[0]["windows"].as_array().unwrap().len(), 3);
        assert_eq!(
            trades::capture_as_of(&snaps[0]).as_deref(),
            Some("2026-03-15")
        );
        let (inc, unread) = income::read_captures(&store, YEAR).unwrap();
        assert!(unread.is_empty());
        assert_eq!(inc.len(), 1);

        let status: Value =
            serde_json::from_str(&w.root().read(layout::STATUS_FILE).unwrap().unwrap()).unwrap();
        assert_eq!(status["schema"], STATUS_SCHEMA);
        assert_eq!(status["counts"]["ok"], 3);
    }

    #[test]
    fn a_signed_out_cli_is_asked_once_and_nothing_of_it_is_written() {
        let w = World::new(&[entity("e1", ALL, Some("main"), "active")]);
        w.cli(ALL, Some("main"), "2026-03-15");
        w.all_answer(
            ALL,
            3,
            r#"{"error":{"code":"auth","reason":"session_expired"}}"#,
        );
        let o = w.pull("2026-03-15");
        assert_eq!(o.exit, 3);
        assert_eq!(row(&o, "positions", ALL)["status"], "needs-login");
        assert_eq!(row(&o, "trades", ALL)["status"], "held-back");
        assert_eq!(row(&o, "income", ALL)["status"], "held-back");
        assert_eq!(w.calls(ALL).len(), 1, "{:?}", w.calls(ALL));
        assert!(row(&o, "positions", ALL)["note"]
            .as_str()
            .unwrap()
            .contains("rhd --profile main auth login"));
        let paths: Vec<String> = w
            .root()
            .list("")
            .unwrap()
            .into_iter()
            .map(|e| e.rel)
            .collect();
        assert!(!paths
            .iter()
            .any(|p| p.starts_with("positions/") || p.starts_with("trades/")));
    }

    #[test]
    fn a_keychain_dialog_is_named_and_not_raised_again() {
        let w = World::new(&[entity("e1", ALL, Some("main"), "active")]);
        w.cli(ALL, Some("main"), "2026-03-15");
        w.all_answer(
            ALL,
            3,
            r#"{"error":{"code":"auth","reason":"key_not_read"}}"#,
        );
        let o = w.pull("2026-03-15");
        assert_eq!(o.exit, 3);
        assert_eq!(row(&o, "positions", ALL)["status"], "keychain-dialog");
        assert!(row(&o, "positions", ALL)["note"]
            .as_str()
            .unwrap()
            .contains("Always Allow"));
        assert_eq!(w.calls(ALL).len(), 1);
    }

    #[test]
    fn a_provider_down_leaves_the_stored_capture_as_it_was() {
        let w = World::new(&[entity("e1", ALL, Some("main"), "active")]);
        w.cli(ALL, Some("main"), "2026-03-15");
        w.pull("2026-03-15");
        let rel = trades::rel(YEAR, ALL);
        let before = w.root().read(&rel).unwrap().unwrap();
        w.all_answer(ALL, 5, "");
        let o = w.pull("2026-03-16");
        assert_eq!(o.exit, 5);
        assert_eq!(row(&o, "trades", ALL)["status"], "provider-down");
        assert!(row(&o, "trades", ALL)["note"]
            .as_str()
            .unwrap()
            .contains("nothing of 2026"));
        assert_eq!(w.root().read(&rel).unwrap().unwrap(), before);
    }

    #[test]
    fn nothing_published_yet_is_exit_4() {
        let w = World::new(&[entity("e1", ALL, Some("main"), "active")]);
        w.cli(ALL, Some("main"), "2026-03-15");
        w.all_answer(ALL, 4, "");
        let o = w.pull("2026-03-15");
        assert_eq!(o.exit, 4);
        assert_eq!(row(&o, "income", ALL)["status"], "not-published");
    }

    #[test]
    fn another_logins_capture_is_not_replaced() {
        let w = World::new(&[entity("e1", ALL, Some("main"), "active")]);
        w.cli(ALL, Some("main"), "2026-03-15");
        let rel = trades::rel(YEAR, ALL);
        let theirs = json!({"schema": "tax-trades/v1", "provider": ALL, "year": YEAR,
            "as_of": "2026-02-01", "profile": "partner", "sources": {}});
        w.root().write(&rel, &theirs.to_string()).unwrap();
        let o = w.pull("2026-03-15");
        assert_eq!(row(&o, "trades", ALL)["status"], "other-login");
        assert_eq!(o.exit, 1);
        assert_eq!(w.root().read(&rel).unwrap().unwrap(), theirs.to_string());
        assert!(!w
            .calls(ALL)
            .iter()
            .any(|c| c.contains("2026-01-01") && !c.contains("12-31")));
    }

    #[test]
    fn a_renamed_profile_is_the_same_login() {
        let mut e = entity("e1", ALL, Some("main"), "active");
        e["former_source_profiles"] = json!(["old"]);
        let w = World::new(&[e]);
        w.cli(ALL, Some("main"), "2026-03-15");
        let rel = income::rel(YEAR, ALL);
        w.root()
            .write(
                &rel,
                &json!({"schema": "tax-income/v1", "provider": ALL, "profile": "old"}).to_string(),
            )
            .unwrap();
        let o = w.pull("2026-03-15");
        assert_eq!(row(&o, "income", ALL)["status"], "ok");
    }

    #[test]
    fn two_profiles_of_one_cli_are_refused_and_it_is_not_run() {
        let w = World::new(&[
            entity("e1", ALL, Some("main"), "active"),
            entity("e2", ALL, Some("second"), "active"),
        ]);
        w.cli(ALL, Some("main"), "2026-03-15");
        let o = w.pull("2026-03-15");
        assert_eq!(row(&o, "positions", ALL)["status"], "needs-profile");
        assert!(w.calls(ALL).is_empty());
        assert_eq!(o.exit, 1);
    }

    #[test]
    fn inactive_entities_are_skipped_unless_asked_for() {
        let w = World::new(&[entity("e1", OTHER, None, "closed")]);
        w.cli(OTHER, None, "2026-03-15");
        let o = w.pull("2026-03-15");
        assert_eq!(o.exit, 0);
        assert!(statuses(&o).iter().all(|(_, _, s)| s == "skipped"));
        assert!(w.calls(OTHER).is_empty());
        let args = PullArgs {
            profile: Some(PROFILE.into()),
            include_inactive: true,
            only: vec![Section::Positions],
            ..Default::default()
        };
        let o = w.pull_with(&args, "2026-03-15");
        assert_eq!(row(&o, "positions", OTHER)["status"], "ok");
        assert_eq!(row(&o, "trades", OTHER)["status"], "skipped");
        assert!(row(&o, "positions", OTHER)["note"]
            .as_str()
            .unwrap()
            .contains("--include-inactive"));
    }

    #[test]
    fn a_dry_run_runs_nothing_and_writes_nothing() {
        let w = World::new(&[entity("e1", ALL, Some("main"), "active")]);
        w.cli(ALL, Some("main"), "2026-03-15");
        let args = PullArgs {
            profile: Some(PROFILE.into()),
            dry_run: true,
            ..Default::default()
        };
        let o = w.pull_with(&args, "2026-03-15");
        assert!(w.calls(ALL).is_empty());
        assert!(w.root().read(layout::STATUS_FILE).unwrap().is_none());
        let cmds = row(&o, "positions", ALL)["commands"].as_array().unwrap();
        assert!(cmds[0].as_str().unwrap().starts_with("rhd --profile main "));
    }

    #[test]
    fn settled_months_are_reused_and_the_recent_two_read_again() {
        let w = World::new(&[entity("e1", ALL, Some("main"), "active")]);
        w.cli(ALL, Some("main"), "2026-05-20");
        let only = PullArgs {
            profile: Some(PROFILE.into()),
            only: vec![Section::Trades],
            ..Default::default()
        };
        w.pull_with(&only, "2026-05-20");
        let first = w.calls(ALL).len();
        let o = w.pull_with(&only, "2026-05-21");
        let second: Vec<String> = w.calls(ALL)[first..].to_vec();
        let commands = trades::source_for(ALL).unwrap().commands.len();
        // January to March were read after they ended and lie before April:
        // only April and May are read again.
        assert_eq!(second.len(), 2 * commands, "{second:?}");
        assert!(second
            .iter()
            .all(|c| c.contains("2026-04-") || c.contains("2026-05-")));
        assert!(row(&o, "trades", ALL)["note"]
            .as_str()
            .unwrap()
            .contains("3 reused"));
        let snap: Value =
            serde_json::from_str(&w.root().read(&trades::rel(YEAR, ALL)).unwrap().unwrap())
                .unwrap();
        let windows = snap["windows"].as_array().unwrap();
        assert_eq!(
            windows[0],
            json!(["2026-01-01", "2026-01-31", "2026-05-20"])
        );
        assert_eq!(windows[4][2], "2026-05-21");
        for schema in snap["sources"].as_object().unwrap().keys() {
            let items = snap["sources"][schema]["items"].as_array().unwrap();
            assert_eq!(items.len(), 5, "one invented row a month, kept once");
            assert_eq!(items[0]["id"], "t-2026-05-01", "newest first");
        }
    }

    #[test]
    fn a_warned_month_is_read_again() {
        let w = World::new(&[entity("e1", ALL, Some("main"), "active")]);
        w.cli(ALL, Some("main"), "2026-05-20");
        let only = PullArgs {
            profile: Some(PROFILE.into()),
            only: vec![Section::Trades],
            ..Default::default()
        };
        // February's read warns its rows may be short.
        let source = trades::source_for(ALL).unwrap();
        for c in source.commands {
            let args = (c.command)("2026-02-01", "2026-02-28");
            let mut line = vec!["--profile", "main"];
            line.extend(args.iter().map(String::as_str));
            answer(
                &w.dir(ALL),
                &line.join(" "),
                0,
                &json!({"schema": c.schema, "items": [],
                    "warnings": [{"code": "short-read", "message": "invented"}]})
                .to_string(),
            );
        }
        w.pull_with(&only, "2026-05-20");
        let first = w.calls(ALL).len();
        w.pull_with(&only, "2026-05-21");
        let second: Vec<String> = w.calls(ALL)[first..].to_vec();
        assert!(
            second.iter().any(|c| c.contains("2026-02-01")),
            "{second:?}"
        );
        assert!(
            !second.iter().any(|c| c.contains("2026-01-01")),
            "{second:?}"
        );
    }

    #[test]
    fn bad_arguments_are_refused_before_anything_runs() {
        let h = Harness::new();
        h.signed_in();
        let env = Env {
            as_of: "2026-03-15".into(),
            now: 0,
            bin_dir: None,
            lock_dir: h.tmp.path().to_path_buf(),
        };
        let unknown = PullArgs {
            profile: Some(PROFILE.into()),
            providers: vec!["nosuch".into()],
            ..Default::default()
        };
        assert_eq!(
            check(&h.cli(), &unknown, &env).err().unwrap().exit_code(),
            2
        );
        let future = PullArgs {
            profile: Some(PROFILE.into()),
            year: Some(2027),
            ..Default::default()
        };
        assert_eq!(check(&h.cli(), &future, &env).err().unwrap().exit_code(), 2);
        let none = PullArgs::default();
        assert_eq!(check(&h.cli(), &none, &env).err().unwrap().exit_code(), 2);
    }

    #[test]
    fn no_data_root_is_exit_4() {
        let h = Harness::new();
        h.signed_in();
        let env = Env {
            as_of: "2026-03-15".into(),
            now: 0,
            bin_dir: None,
            lock_dir: h.tmp.path().to_path_buf(),
        };
        let args = PullArgs {
            profile: Some(PROFILE.into()),
            ..Default::default()
        };
        let checked = check(&h.cli(), &args, &env).unwrap();
        let err = run(&h.cli(), &checked, &args, &env, &mut |_: &str| Ok(()))
            .err()
            .unwrap();
        assert_eq!(err.exit_code(), 4);
    }

    #[test]
    fn a_stored_capture_that_does_not_read_is_left_and_not_run() {
        let w = World::new(&[entity("e1", ALL, Some("main"), "active")]);
        w.cli(ALL, Some("main"), "2026-03-15");
        let rel = income::rel(YEAR, ALL);
        w.root().write(&rel, "{ torn").unwrap();
        let o = w.pull("2026-03-15");
        assert_eq!(row(&o, "income", ALL)["status"], "error");
        assert_eq!(row(&o, "positions", ALL)["status"], "ok");
        assert_eq!(w.root().read(&rel).unwrap().as_deref(), Some("{ torn"));
        assert_eq!(o.exit, 1);
    }

    #[test]
    fn a_second_pull_is_refused_while_one_runs() {
        let w = World::new(&[entity("e1", ALL, Some("main"), "active")]);
        w.cli(ALL, Some("main"), "2026-03-15");
        let held = pull_lock(w.h.tmp.path()).unwrap();
        let env = Env {
            as_of: "2026-03-15".into(),
            now: 0,
            bin_dir: Some(w.bins.path().to_path_buf()),
            lock_dir: w.h.tmp.path().to_path_buf(),
        };
        let args = PullArgs {
            profile: Some(PROFILE.into()),
            ..Default::default()
        };
        let cli = w.h.cli();
        let checked = check(&cli, &args, &env).unwrap();
        let err = run(&cli, &checked, &args, &env, &mut |_: &str| Ok(()))
            .err()
            .unwrap();
        assert_eq!(err.reason(), Some(PULL_RUNNING));
        assert!(w.calls(ALL).is_empty());
        drop(held);
        assert_eq!(w.pull("2026-03-15").exit, 0);
    }

    #[test]
    fn the_report_says_the_status_record_was_written() {
        let w = World::new(&[entity("e1", ALL, Some("main"), "active")]);
        w.cli(ALL, Some("main"), "2026-03-15");
        let o = w.pull("2026-03-15");
        assert_eq!(o.dto["status_written"], true);
        assert!(statuses(&o).iter().all(|(_, _, s)| s == "ok"));
        assert!(o.dto["captures"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["written"] == true));
    }

    #[test]
    fn a_capture_drive_did_not_take_costs_only_that_capture() {
        let w = World::new(&[entity("e1", ALL, Some("main"), "active")]);
        w.cli(ALL, Some("main"), "2026-03-15");
        // The first upload (the positions capture) is refused.
        w.h.fake.fail_next(
            "/upload/",
            400,
            "badRequest",
            1,
            pk_cli_drive::google::fake::When::Before,
        );
        let o = w.pull("2026-03-15");
        let positions = row(&o, "positions", ALL);
        assert_eq!(positions["status"], "write-failed", "{}", o.dto);
        assert_eq!(positions["written"], false);
        assert_eq!(row(&o, "trades", ALL)["status"], "ok");
        assert_eq!(row(&o, "income", ALL)["written"], true);
        assert_eq!(o.dto["status_written"], true);
        assert_eq!(o.exit, 5);
        assert!(w.root().read(&trades::rel(YEAR, ALL)).unwrap().is_some());
        assert!(w
            .root()
            .read(&positions::rel("2026-03-15", ALL))
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_status_record_drive_did_not_take_is_reported() {
        let w = World::new(&[entity("e1", ALL, Some("main"), "active")]);
        w.cli(ALL, Some("main"), "2026-03-15");
        w.all_answer(ALL, 5, "");
        // No capture is written, so the first upload is the status record.
        w.h.fake.fail_next(
            "/upload/",
            400,
            "badRequest",
            1,
            pk_cli_drive::google::fake::When::Before,
        );
        let o = w.pull("2026-03-15");
        assert_eq!(o.dto["status_written"], false);
        assert!(o.dto["status_error"].is_string());
        assert_eq!(o.exit, 5);
    }
}
