//! taxc: the Mac side of the tax workspace. It runs provider CLIs, derives
//! pulled figures with tax-core, and uploads the results to the owner's
//! Google Drive data root, where tax-portal reads them.
//!
//! This first version answers `info` only; the commands arrive in phase 2 of
//! the plan (money-toolbelt/tax-portal docs/plan.md).

use std::process::ExitCode;

const USAGE: &str = "usage: taxc info [--json]";

fn info() -> serde_json::Value {
    serde_json::json!({
        "schema": "cli-info/v1",
        "name": "taxc",
        "version": env!("CARGO_PKG_VERSION"),
        "description": env!("CARGO_PKG_DESCRIPTION"),
        "capabilities": [],
        "auth": { "required": false },
    })
}

fn run(args: &[String]) -> Result<String, String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["info"] | ["info", "--json"] => Ok(info().to_string()),
        ["--version"] | ["-V"] => Ok(format!("taxc {}", env!("CARGO_PKG_VERSION"))),
        _ => Err(USAGE.to_string()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(out) => {
            println!("{out}");
            ExitCode::SUCCESS
        }
        Err(usage) => {
            eprintln!("{usage}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn info_is_one_schema_tagged_document() {
        let v: serde_json::Value =
            serde_json::from_str(&run(&args("info --json")).unwrap()).unwrap();
        assert_eq!(v["schema"], "cli-info/v1");
        assert_eq!(v["name"], "taxc");
        assert_eq!(v["auth"]["required"], false);
    }

    #[test]
    fn an_unknown_command_is_a_usage_error() {
        assert_eq!(run(&args("pull")).unwrap_err(), USAGE);
        assert!(run(&[]).is_err());
    }
}
