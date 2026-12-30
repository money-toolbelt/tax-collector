//! taxc: the Mac side of the tax workspace. It runs provider CLIs, writes
//! what they answer to the owner's Google Drive data root, where tax-portal
//! reads it, and keeps a document index of the existing Tax Docs tree.
//!
//! The commands arrive in phase 2 of the plan (money-toolbelt/tax-portal
//! docs/plan.md). Every command prints one JSON document with `--json`, and
//! exits with the family's codes: 0 ok, 1 other, 2 usage, 3 sign-in,
//! 4 not found or not published, 5 a provider or Google down, 6 a
//! confirmation needed.

use clap::{Parser, Subcommand};
use pk_cli_auth::vault::Vault;
use pk_cli_core::info::{AuthInfo, CliInfo};
use pk_cli_core::{confirm, output, CliError, CommonArgs};
use pk_cli_drive::google::DriveArgs;

mod docs;
mod doctor;
mod drive;
mod gdrv;
mod layout;
mod migrate;
mod process;
mod provider;
mod pull;
mod root;
mod schedule;

use drive::BIN;

const REPO: &str = "https://github.com/money-toolbelt/tax-collector";

/// The commands this build has, for `info`.
const CAPABILITIES: &[&str] = &[
    "auth", "drive", "migrate", "root", "pull", "docs", "schedule", "doctor",
];

/// The Mac collector for a Drive-backed tax workspace.
#[derive(Parser, Debug)]
#[command(
    name = BIN,
    version,
    long_version = pk_cli_core::version!(),
    about,
    long_about = None
)]
struct Cli {
    #[command(flatten)]
    common: CommonArgs,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum AuthCommand {
    /// Read the vault's key from the Keychain once and say what macOS did
    /// (auth-key/v1). The first command to run after installing or
    /// rebuilding taxc: answer its dialog with Always Allow, and the
    /// schedule's runs read the key without asking.
    Key(pk_cli_auth::KeyArgs),
}

#[derive(Subcommand, Debug)]
enum Command {
    /// The Keychain key that seals taxc's vault.
    #[command(subcommand)]
    Auth(AuthCommand),
    /// taxc's own Google Drive sign-in, with the `drive.file` scope only:
    /// `client import --stdin`, `login`, `status`, `logout`, `profiles`.
    /// Every one that acts on an account needs `--profile <NAME>`.
    Drive(DriveArgs),
    /// Copy the predecessor's JSON state, read through gdrv, into a data root
    /// taxc makes in the owner's Drive, and index its documents (linked, not
    /// copied). Reads the predecessor's tree only. Safe to run again.
    Migrate(migrate::MigrateArgs),
    /// Run the provider CLIs the entities link and write their positions,
    /// trades and income into the data root, as tax-engine reads them.
    /// Exit 3 when one needs a sign-in, 5 when one was down, 4 when one has
    /// published nothing yet; the report is printed either way.
    Pull(pull::PullArgs),
    /// The docs index: each document of Tax Docs with its Drive link, the
    /// entities that claim it and when the index goes stale.
    #[command(subcommand)]
    Docs(docs::DocsCommand),
    /// The LaunchAgent that runs `taxc pull` and then `taxc docs index` on a
    /// schedule.
    #[command(subcommand)]
    Schedule(schedule::ScheduleCommand),
    /// Check what a scheduled pull needs: the sign-in, the data root, the
    /// docs index, the last pull, gdrv, the provider CLIs and the schedule.
    /// Exit 1 when a check fails; it changes nothing.
    Doctor {
        /// taxc's Drive profile.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
    },
    /// The tax data root this Drive profile sees: its id, name and files
    /// (tax-data-root/v1). Exit 4 when there is none yet.
    Root {
        /// taxc's Drive profile.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
    },
    /// Machine-readable capability discovery (cli-info/v1).
    Info,
}

fn info() -> CliInfo {
    CliInfo::new(
        BIN,
        env!("CARGO_PKG_VERSION"),
        REPO,
        AuthInfo {
            required: true,
            method: "oauth".into(),
            login_hint: Some(format!("{BIN} drive login --profile <NAME>")),
        },
        CAPABILITIES,
    )
    .with_build(pk_cli_core::build_info!())
}

fn run(cli: &Cli) -> Result<(), CliError> {
    match &cli.command {
        Command::Auth(AuthCommand::Key(args)) => {
            let code = Vault::for_binary(BIN)?
                .check_key(args)?
                .emit(cli.common.json);
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Command::Drive(args) => drive::cli()?.run(
            &args.command,
            args.profile.as_deref(),
            cli.common.json,
            cli.common.interactive(),
        ),
        Command::Migrate(args) => {
            let drive = drive::cli()?;
            let (profile, from) = migrate::check(&drive, args)?;
            if !args.dry_run {
                // Whether it can ask is settled before anything is read; the
                // question itself comes once the plan is known.
                confirm::require_confirmable(
                    args.force,
                    cli.common.interactive(),
                    "a migration writes to the data root",
                )?;
            }
            let gdrv = gdrv::Gdrv::locate()?;
            let lock_dir = root::lock_dir()?;
            let force = args.force;
            let mut ask = |prompt: &str| confirm::confirm(force, prompt);
            let v = migrate::run(
                &drive,
                &gdrv,
                &profile,
                &from,
                args,
                &migrate::Env {
                    now: now(),
                    lock_dir: &lock_dir,
                },
                &mut ask,
            )?;
            output::emit(cli.common.json, migrate::SCHEMA, v, migrate::render);
            Ok(())
        }
        Command::Pull(args) => {
            let drive = drive::cli()?;
            let env = pull::Env::today(now())?;
            let checked = pull::check(&drive, args, &env)?;
            if !args.dry_run {
                confirm::require_confirmable(
                    args.force,
                    cli.common.interactive(),
                    "a pull writes to the data root",
                )?;
            }
            let force = args.force;
            let mut ask = |prompt: &str| confirm::confirm(force, prompt);
            let outcome = pull::run(&drive, &checked, args, &env, &mut ask)?;
            output::emit(cli.common.json, pull::SCHEMA, outcome.dto, pull::render);
            if outcome.exit != 0 {
                std::process::exit(outcome.exit);
            }
            Ok(())
        }
        Command::Docs(docs::DocsCommand::Index(args)) => {
            let drive = drive::cli()?;
            let profile = drive.profile(args.profile.as_deref())?;
            if !args.dry_run {
                confirm::require_confirmable(
                    args.force,
                    cli.common.interactive(),
                    "writing the docs index",
                )?;
            }
            let gdrv = gdrv::Gdrv::locate()?;
            let force = args.force;
            let mut ask = |prompt: &str| confirm::confirm(force, prompt);
            let lock_dir = root::lock_dir()?;
            let v = docs::index(&drive, &gdrv, &profile, args, now(), &lock_dir, &mut ask)?;
            output::emit(cli.common.json, docs::INDEX_SCHEMA, v, docs::render_index);
            Ok(())
        }
        Command::Docs(docs::DocsCommand::Status { profile }) => {
            let drive = drive::cli()?;
            let profile = drive.profile(profile.as_deref())?;
            let v = docs::status(&drive, &profile, now())?;
            output::emit(cli.common.json, docs::STATUS_SCHEMA, v, docs::render_status);
            Ok(())
        }
        Command::Schedule(command) => {
            let drive = drive::cli()?;
            let places = schedule::Places::here()?;
            let v = match command {
                schedule::ScheduleCommand::Install(args) => {
                    let profile = drive.profile(args.common.profile.as_deref())?;
                    confirm::require_confirmable(
                        args.common.force,
                        cli.common.interactive(),
                        "installing a LaunchAgent",
                    )?;
                    confirm::confirm(
                        args.common.force,
                        &format!(
                            "Install a LaunchAgent that runs `{}` (a pull, then the docs \
                             index) every {} h? A scheduled run in progress is stopped.",
                            schedule::command(&profile),
                            args.every_hours
                        ),
                    )?;
                    // The path taxc was run by, not the file a symlink names, so
                    // an upgrade behind the same path keeps the agent working.
                    let exe = std::env::current_exe()
                        .and_then(std::path::absolute)
                        .map_err(|e| CliError::Other(format!("finding taxc's own path: {e}")))?;
                    schedule::install(&places, &profile, &exe, args.every_hours)?
                }
                schedule::ScheduleCommand::Uninstall(args) => {
                    let profile = drive.profile(args.profile.as_deref())?;
                    confirm::gate(
                        &cli.common,
                        args.force,
                        &format!("Remove the scheduled run for `{profile}`?"),
                    )?;
                    schedule::uninstall(&places, &profile)?
                }
                schedule::ScheduleCommand::Status(args) => {
                    let profile = drive.profile(args.profile.as_deref())?;
                    schedule::status(&places, &profile)?
                }
                schedule::ScheduleCommand::Run(args) => {
                    let profile = drive.profile(args.profile.as_deref())?;
                    confirm::require_confirmable(
                        args.force,
                        cli.common.interactive(),
                        "a scheduled run writes to the data root",
                    )?;
                    confirm::confirm(
                        args.force,
                        &format!("Pull and rebuild the docs index for `{profile}`?"),
                    )?;
                    let trimmed =
                        schedule::trim_log(&places.log(&profile), schedule::LOG_KEEP_LINES);
                    let lock_dir = root::lock_dir()?;
                    let (mut v, exit) =
                        schedule::run(&drive, &profile, now(), &lock_dir, gdrv::Gdrv::locate());
                    v["log_trim_error"] = serde_json::json!(trimmed.err().map(|e| e.to_string()));
                    output::emit(
                        cli.common.json,
                        schedule::RUN_SCHEMA,
                        v,
                        schedule::render_run,
                    );
                    if exit != 0 {
                        std::process::exit(exit);
                    }
                    return Ok(());
                }
            };
            output::emit(cli.common.json, schedule::SCHEMA, v, schedule::render);
            Ok(())
        }
        Command::Doctor { profile } => {
            let drive = drive::cli()?;
            let profile = drive.profile(profile.as_deref())?;
            let places = schedule::Places::here()?;
            let env = doctor::Env {
                now: now(),
                bin_dir: None,
                places: &places,
            };
            let v = doctor::run(&drive, &profile, &env)?;
            let failed = v["status"] == "fail";
            output::emit(cli.common.json, doctor::SCHEMA, v, doctor::render);
            if failed {
                std::process::exit(1);
            }
            Ok(())
        }
        Command::Root { profile } => {
            let drive = drive::cli()?;
            let profile = drive.profile(profile.as_deref())?;
            let v = root::show(&drive, &profile)?;
            output::emit(cli.common.json, root::SCHEMA, v, root::render);
            Ok(())
        }
        Command::Info => {
            // `info` is always JSON: it is for machines.
            let v = serde_json::to_value(info())
                .map_err(|e| CliError::Other(format!("serializing info: {e}")))?;
            output::json(&v);
            Ok(())
        }
    }
}

/// Now, in Unix seconds.
fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn main() {
    // With --json, a usage error is the JSON error document.
    let cli: Cli = pk_cli_core::args::parse();
    if let Err(e) = run(&cli) {
        std::process::exit(output::fail(&e, cli.common.json));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_is_one_schema_tagged_document() {
        let v = serde_json::to_value(info()).unwrap();
        assert_eq!(v["schema"], "cli-info/v1");
        assert_eq!(v["name"], "taxc");
        assert_eq!(v["auth"]["required"], true);
        assert_eq!(v["capabilities"], serde_json::json!(CAPABILITIES));
    }

    #[test]
    fn the_command_tree_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
