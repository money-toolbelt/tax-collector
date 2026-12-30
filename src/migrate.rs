//! `taxc migrate`: copy the predecessor's JSON state into a data root taxc
//! makes in the owner's Drive, and index the documents instead of copying
//! them (decision D1).
//!
//! The predecessor's tree is read through gdrv, with gdrv's own sign-in, and
//! only read: [`crate::gdrv`] runs nothing but `ls`, `cat`, `stat` and
//! `--version`. The new data root is written through taxc's `drive.file`
//! sign-in, so the app owns every file the portal reads.
//!
//! It can run again at any time. A file whose md5 already matches is
//! `unchanged` and not read. A file the data root has with other bytes is
//! `differs` and left as it is, unless `--update` replaces it: once the
//! portal writes to the data root, its copy is the newer one. `--dry-run`
//! lists what would be written and writes nothing; run after a migration, it
//! is the file-by-file check that the two match.

use std::collections::BTreeMap;

use clap::Args;
use pk_cli_config::profile::ProfileName;
use pk_cli_core::CliError;
use pk_cli_drive::google::DriveCli;
use serde_json::{json, Value};

use crate::docs;
use crate::gdrv::{Address, Gdrv, Item};
use crate::layout::{self, Kind};
use crate::root::{self, Found, Root};

/// The DTO `--json` prints, `tax-migrate/v1`.
pub const SCHEMA: &str = "tax-migrate";

/// At most this many gdrv reads at once.
const READERS: usize = 4;

#[derive(Args, Debug, Clone)]
pub struct MigrateArgs {
    /// taxc's Drive profile: the Google account whose data root this writes.
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,
    /// The predecessor's data root, read through gdrv:
    /// `gdrive:<gdrv profile>/<folder id>`.
    #[arg(long, value_name = "ADDRESS")]
    pub from: String,
    /// List what would be written; write nothing and make no folder.
    #[arg(long)]
    pub dry_run: bool,
    /// Replace files the data root holds with other bytes. Without it they
    /// are reported and left as they are.
    #[arg(long)]
    pub update: bool,
    /// Do not ask before writing (needed without a terminal).
    #[arg(long)]
    pub force: bool,
}

/// The arguments checked before anything is read: the profile (by
/// `cli`'s rules: required, one that exists) and the source address.
pub fn check(cli: &DriveCli, args: &MigrateArgs) -> Result<(ProfileName, Address), CliError> {
    let from = Address::parse(&args.from)?;
    let profile = cli.profile(args.profile.as_deref())?;
    Ok((profile, from))
}

/// One state file's fate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    New,
    Unchanged,
    Differs,
}

impl Fate {
    fn as_str(self) -> &'static str {
        match self {
            Fate::New => "new",
            Fate::Unchanged => "unchanged",
            Fate::Differs => "differs",
        }
    }
}

pub fn run(
    cli: &DriveCli,
    gdrv: &Gdrv,
    profile: &ProfileName,
    from: &Address,
    args: &MigrateArgs,
    now: i64,
) -> Result<Value, CliError> {
    cli.require_configured(profile)?;
    let items = gdrv.list_tree(from)?;

    // Sort the tree. Two items at one path cannot both be copied; neither is.
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    for i in &items {
        *seen.entry(i.path.as_str()).or_default() += 1;
    }
    let mut state: Vec<&Item> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    let mut documents = 0usize;
    for item in &items {
        match layout::classify(item) {
            Kind::State if seen[item.path.as_str()] > 1 => skipped.push(json!({
                "path": item.path, "why": "two items share this path in the predecessor's tree",
            })),
            Kind::State if !root::safe_rel(&item.path) => {
                skipped.push(json!({"path": item.path, "why": "a path taxc will not write"}))
            }
            Kind::State => state.push(item),
            Kind::Document => documents += 1,
            Kind::Skip(why) => {
                if item.kind != "folder" {
                    skipped.push(json!({"path": item.path, "why": why}));
                }
            }
        }
    }

    // What the data root holds now.
    let existing = if args.dry_run {
        match root::find(cli, profile)? {
            Found::One(folder) => Some(Root::at(cli, profile, folder)?),
            Found::None => None,
        }
    } else {
        Some(Root::open_or_make(cli, profile)?.0)
    };
    let held: BTreeMap<String, Option<String>> = match &existing {
        Some(root) => root.list("")?.into_iter().map(|e| (e.rel, e.md5)).collect(),
        None => BTreeMap::new(),
    };
    let fates: Vec<(&Item, Fate)> = state
        .iter()
        .map(|item| {
            let fate = match held.get(&item.path) {
                None => Fate::New,
                Some(md5) if md5.is_some() && *md5 == item.md5 => Fate::Unchanged,
                Some(_) => Fate::Differs,
            };
            (*item, fate)
        })
        .collect();
    let to_copy: Vec<&Item> = fates
        .iter()
        .filter(|(_, f)| *f == Fate::New || (*f == Fate::Differs && args.update))
        .map(|(i, _)| *i)
        .collect();

    let count = |want: Fate| fates.iter().filter(|(_, f)| *f == want).count();
    let files: Vec<Value> = fates
        .iter()
        .map(|(i, f)| {
            let action = match f {
                Fate::New => "copy",
                Fate::Differs if args.update => "replace",
                Fate::Differs => "leave",
                Fate::Unchanged => "none",
            };
            json!({"path": i.path, "state": f.as_str(), "action": action})
        })
        .collect();

    let mut out = json!({
        "profile": profile.as_str(),
        "from": from.to_string(),
        "dry_run": args.dry_run,
        "root": existing.as_ref().map(|r| json!({"id": r.folder.id, "name": r.folder.name})),
        "state_files": fates.len(),
        "new": count(Fate::New),
        "unchanged": count(Fate::Unchanged),
        "differs": count(Fate::Differs),
        "documents": documents,
        "skipped": skipped,
        "files": files,
    });
    if args.dry_run {
        out["would_write"] = json!(to_copy.len());
        return Ok(out);
    }
    let root = existing.expect("made above unless a dry run");

    // Read what is to be copied, a few at a time, and check each against the
    // md5 the listing named.
    let read = read_all(gdrv, from, &to_copy)?;
    let batch: Vec<(&str, &[u8])> = read
        .iter()
        .map(|(rel, text)| (rel.as_str(), text.as_bytes()))
        .collect();
    let sent = root.write_many(&batch)?;

    // The settings: written once, from then on the owner's.
    let settings_text = root.read(layout::SETTINGS_FILE)?;
    let settings: Option<Value> = match &settings_text {
        Some(text) => Some(serde_json::from_str(text).map_err(|e| {
            CliError::Other(format!("{} is not JSON: {e}", layout::SETTINGS_FILE))
                .with_remedy("put it right in Drive, or move it away to have taxc write a new one")
        })?),
        None => None,
    };
    if settings.is_none() {
        let fresh = json!({
            "schema": layout::SETTINGS_SCHEMA,
            "tax_docs": from.to_string(),
            "docs_index": {"max_age_hours": docs::DEFAULT_MAX_AGE_HOURS},
        });
        root.write(layout::SETTINGS_FILE, &pretty(&fresh)?)?;
    }

    let index = docs::build(
        &items,
        &from.folder,
        now,
        docs::max_age_hours(settings.as_ref()),
    );
    root.write(layout::DOCS_INDEX_FILE, &pretty(&index)?)?;

    let record = json!({
        "schema": layout::MIGRATION_SCHEMA,
        "migrated_at": pk_cli_core::dates::fmt_rfc3339(now),
        "from": from.to_string(),
        "copied": read.len(),
        "unchanged": count(Fate::Unchanged),
        "left_differing": if args.update { 0 } else { count(Fate::Differs) },
        "documents_indexed": documents,
    });
    root.write(layout::MIGRATION_FILE, &pretty(&record)?)?;

    out["copied"] = json!(read.len());
    out["uploaded"] = json!(sent);
    out["settings_written"] = json!(settings.is_none());
    out["docs_index"] = json!({
        "count": index["count"],
        "generated_at": index["generated_at"],
        "stale_after": index["stale_after"],
    });
    Ok(out)
}

/// Each item's text, read through gdrv at most [`READERS`] at a time. The
/// first failure stops the copy before anything is written.
fn read_all(
    gdrv: &Gdrv,
    from: &Address,
    items: &[&Item],
) -> Result<Vec<(String, String)>, CliError> {
    let mut out = Vec::with_capacity(items.len());
    for chunk in items.chunks(READERS) {
        let results: Vec<Result<(String, String), CliError>> = std::thread::scope(|s| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|item| s.spawn(move || read_one(gdrv, from, item)))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(CliError::Other("a read panicked".into())))
                })
                .collect()
        });
        for r in results {
            out.push(r?);
        }
    }
    Ok(out)
}

fn read_one(gdrv: &Gdrv, from: &Address, item: &Item) -> Result<(String, String), CliError> {
    let text = gdrv.cat(from, &item.id)?;
    if let (Some(listed), Some(read)) = (&item.md5, &text.md5) {
        if listed != read {
            return Err(CliError::Upstream(format!(
                "{} changed while it was being copied; nothing was written",
                item.path
            ))
            .with_remedy("run the migration again"));
        }
    }
    Ok((item.path.clone(), text.content))
}

fn pretty(v: &Value) -> Result<String, CliError> {
    serde_json::to_string_pretty(v)
        .map(|s| s + "\n")
        .map_err(|e| CliError::Other(format!("serializing: {e}")))
}

/// The human view of the DTO.
pub fn render(v: &Value) {
    let dry = v["dry_run"].as_bool().unwrap_or(false);
    let root = match &v["root"] {
        Value::Null => "no data root yet (one would be made)".to_string(),
        r => format!(
            "data root `{}` ({})",
            r["name"].as_str().unwrap_or("?"),
            r["id"].as_str().unwrap_or("?")
        ),
    };
    println!("{root}");
    println!(
        "state files: {} — new {}, unchanged {}, differs {}",
        v["state_files"], v["new"], v["unchanged"], v["differs"]
    );
    println!("documents to index: {}", v["documents"]);
    for f in v["files"].as_array().into_iter().flatten() {
        if f["action"] != "none" {
            println!(
                "  {:8} {}",
                f["action"].as_str().unwrap_or(""),
                f["path"].as_str().unwrap_or("")
            );
        }
    }
    for s in v["skipped"].as_array().into_iter().flatten() {
        println!(
            "  skipped  {} ({})",
            s["path"].as_str().unwrap_or(""),
            s["why"].as_str().unwrap_or("")
        );
    }
    if dry {
        println!(
            "dry run: would write {} file(s); nothing written",
            v["would_write"]
        );
    } else {
        println!(
            "copied {} file(s); docs index of {} document(s), stale after {}",
            v["copied"],
            v["docs_index"]["count"],
            v["docs_index"]["stale_after"].as_str().unwrap_or("?")
        );
        if v["differs"].as_u64().unwrap_or(0) > 0
            && !v["files"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|f| f["action"] == "replace")
        {
            println!("files that differ were left as they are; `--update` replaces them");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::test_support::{Harness, PROFILE};
    use crate::gdrv::test_support::{FakeGdrv, ADDRESS};

    const NOW: i64 = 1_767_225_600; // 2026-01-01T00:00:00Z

    fn args(dry_run: bool, update: bool) -> MigrateArgs {
        MigrateArgs {
            profile: Some(PROFILE.into()),
            from: ADDRESS.into(),
            dry_run,
            update,
            force: true,
        }
    }

    fn migrate(h: &Harness, g: &FakeGdrv, dry_run: bool, update: bool) -> Value {
        let a = args(dry_run, update);
        let (profile, from) = check(&h.cli(), &a).unwrap();
        run(&h.cli(), &g.gdrv, &profile, &from, &a, NOW).unwrap()
    }

    /// An invented predecessor tree: state, notes, documents, a report.
    fn tree(g: &FakeGdrv) {
        g.file("README.md", "managed by the predecessor\n");
        g.file(
            "entities.json",
            "{\"schema\":\"tax-entities/v1\",\"entities\":[]}\n",
        );
        g.file(
            "estimates/2026-scenario.json",
            "{\"schema\":\"estimate-scenario/v1\",\"tax_year\":2026}\n",
        );
        g.file(
            "positions/2026-12-01/example.json",
            "{\"schema\":\"tax-position/v1\"}\n",
        );
        g.file("2026/notes.md", "- 2026-03-01 an invented note\n");
        g.document("2026/Employment/2026_W-2_Example.pdf", 768);
        g.document("inbox/scan.pdf", 384);
        g.google_doc("2026/Planning");
        g.document("exports/8949-2025.csv", 100);
    }

    fn state_paths(h: &Harness) -> Vec<String> {
        let root = Root::open(&h.cli(), &ProfileName::parse(PROFILE).unwrap()).unwrap();
        let mut paths: Vec<String> = root.list("").unwrap().into_iter().map(|e| e.rel).collect();
        paths.sort();
        paths
    }

    #[test]
    fn a_dry_run_lists_the_plan_and_writes_nothing() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        tree(&g);
        let v = migrate(&h, &g, true, false);
        assert_eq!(v["root"], Value::Null);
        assert_eq!(v["state_files"], 4);
        assert_eq!(v["new"], 4);
        assert_eq!(v["documents"], 3);
        assert_eq!(v["would_write"], 4);
        let skipped: Vec<&str> = v["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["path"].as_str().unwrap())
            .collect();
        assert_eq!(skipped, vec!["README.md", "exports/8949-2025.csv"]);
        assert!(matches!(
            root::find(&h.cli(), &ProfileName::parse(PROFILE).unwrap()).unwrap(),
            Found::None
        ));
        // Only the listing was read: no file's bytes.
        assert_eq!(g.calls(), vec![format!("--json ls -R {ADDRESS}")]);
    }

    #[test]
    fn a_migration_copies_state_indexes_documents_and_runs_again_as_a_no_op() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        tree(&g);
        let v = migrate(&h, &g, false, false);
        assert_eq!(v["copied"], 4);
        assert_eq!(v["settings_written"], true);
        assert_eq!(v["docs_index"]["count"], 3);
        assert_eq!(
            state_paths(&h),
            vec![
                "2026/notes.md",
                "collector.json",
                "docs-index.json",
                "entities.json",
                "estimates/2026-scenario.json",
                "migration.json",
                "positions/2026-12-01/example.json",
            ]
        );
        let root = Root::open(&h.cli(), &ProfileName::parse(PROFILE).unwrap()).unwrap();
        assert_eq!(
            root.read("estimates/2026-scenario.json")
                .unwrap()
                .as_deref(),
            Some("{\"schema\":\"estimate-scenario/v1\",\"tax_year\":2026}\n")
        );
        let index: Value =
            serde_json::from_str(&root.read("docs-index.json").unwrap().unwrap()).unwrap();
        assert_eq!(index["schema"], "tax-docs-index/v1");
        assert_eq!(index["generated_at"], "2026-01-01T00:00:00Z");
        let settings: Value =
            serde_json::from_str(&root.read("collector.json").unwrap().unwrap()).unwrap();
        assert_eq!(settings["tax_docs"], ADDRESS);

        // Every gdrv call was a read.
        for call in g.calls() {
            assert!(
                call.starts_with("--json ls -R ") || call.starts_with("--json cat "),
                "{call}"
            );
        }

        // Again: nothing new, nothing read but the listing.
        let before = g.calls().len();
        let again = migrate(&h, &g, false, false);
        assert_eq!(again["new"], 0);
        assert_eq!(again["unchanged"], 4);
        assert_eq!(again["copied"], 0);
        assert_eq!(again["settings_written"], false);
        assert_eq!(g.calls().len(), before + 1);
        // And the dry run after it is the file-by-file check.
        let check = migrate(&h, &g, true, false);
        assert_eq!(check["unchanged"], 4);
        assert_eq!(check["would_write"], 0);
    }

    #[test]
    fn a_file_that_differs_is_left_unless_update_is_given() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        tree(&g);
        migrate(&h, &g, false, false);
        let root = Root::open(&h.cli(), &ProfileName::parse(PROFILE).unwrap()).unwrap();
        root.write(
            "entities.json",
            "{\"schema\":\"tax-entities/v1\",\"entities\":[\"edited\"]}\n",
        )
        .unwrap();

        let v = migrate(&h, &g, false, false);
        assert_eq!(v["differs"], 1);
        assert_eq!(v["copied"], 0);
        assert!(root
            .read("entities.json")
            .unwrap()
            .unwrap()
            .contains("edited"));

        let v = migrate(&h, &g, false, true);
        assert_eq!(v["copied"], 1);
        let root = Root::open(&h.cli(), &ProfileName::parse(PROFILE).unwrap()).unwrap();
        assert!(!root
            .read("entities.json")
            .unwrap()
            .unwrap()
            .contains("edited"));
    }

    #[test]
    fn a_gdrv_sign_in_failure_stops_before_anything_is_made() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        tree(&g);
        g.fail(3, "key_not_read");
        let a = args(false, false);
        let (profile, from) = check(&h.cli(), &a).unwrap();
        let err = run(&h.cli(), &g.gdrv, &profile, &from, &a, NOW).unwrap_err();
        assert_eq!(err.exit_code(), 3);
        assert_eq!(g.calls().len(), 1);
        assert!(matches!(
            root::find(&h.cli(), &profile).unwrap(),
            Found::None
        ));
    }

    #[test]
    fn a_bad_source_or_profile_is_refused_before_anything_runs() {
        let h = Harness::new();
        h.signed_in();
        let mut a = args(true, false);
        a.from = "Tax Docs".into();
        assert_eq!(check(&h.cli(), &a).unwrap_err().exit_code(), 2);
        for profile in [None, Some("Bad Name"), Some("nobody")] {
            let mut a = args(true, false);
            a.profile = profile.map(str::to_string);
            assert_eq!(
                check(&h.cli(), &a).unwrap_err().exit_code(),
                2,
                "{profile:?}"
            );
        }
    }
}
