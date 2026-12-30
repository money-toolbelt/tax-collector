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
use pk_cli_core::info::{AuthInfo, CliInfo};
use pk_cli_core::{output, CliError, CommonArgs};
use pk_cli_drive::google::DriveArgs;

mod drive;

use drive::BIN;

const REPO: &str = "https://github.com/money-toolbelt/tax-collector";

/// The commands this build has, for `info`.
const CAPABILITIES: &[&str] = &["drive"];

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
enum Command {
    /// taxc's own Google Drive sign-in, with the `drive.file` scope only:
    /// `client import --stdin`, `login`, `status`, `logout`, `profiles`.
    /// Every one that acts on an account needs `--profile <NAME>`.
    Drive(DriveArgs),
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
        Command::Drive(args) => drive::cli()?.run(
            &args.command,
            args.profile.as_deref(),
            cli.common.json,
            cli.common.interactive(),
        ),
        Command::Info => {
            // `info` is always JSON: it is for machines.
            let v = serde_json::to_value(info())
                .map_err(|e| CliError::Other(format!("serializing info: {e}")))?;
            output::json(&v);
            Ok(())
        }
    }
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
