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

/// `--from` is not the source the data root records.
pub const OTHER_SOURCE: pk_cli_core::Reason = pk_cli_core::Reason::Provider("other_source");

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

/// The arguments checked before anything is read: the source address (a
/// bare folder: the layout is read from the predecessor's top level) and the
/// profile (by `cli`'s rules: required, one that exists).
pub fn check(cli: &DriveCli, args: &MigrateArgs) -> Result<(ProfileName, Address), CliError> {
    let from = Address::parse(&args.from)?;
    if !from.path.is_empty() {
        return Err(CliError::Usage(format!(
            "`{}` names a path below a folder; --from takes the predecessor's data root \
             itself, gdrive:<profile>/<folder id>",
            args.from
        ))
        .with_remedy("`gdrv stat <address>` gives a folder's own id"));
    }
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

/// The run's clock and where its lock lives.
pub struct Env<'a> {
    pub now: i64,
    pub lock_dir: &'a std::path::Path,
}

/// Asked once the plan is known and before anything is made or written,
/// with the sentence a person would confirm.
pub type Confirm<'a> = &'a mut dyn FnMut(&str) -> Result<(), CliError>;

pub fn run(
    cli: &DriveCli,
    gdrv: &Gdrv,
    profile: &ProfileName,
    from: &Address,
    args: &MigrateArgs,
    env: &Env<'_>,
    confirm: Confirm<'_>,
) -> Result<Value, CliError> {
    let now = env.now;
    cli.require_configured(profile)?;
    // What the data root holds now. Nothing is made yet.
    let existing = match root::find(cli, profile)? {
        Found::One(folder) => Some(Root::at(cli, profile, folder)?),
        Found::None => None,
    };
    // The settings are the owner's once written, and the migration record
    // names the source; either one that does not read stops the run here.
    let read_record = |file: &str| -> Result<Option<Value>, CliError> {
        let Some(root) = &existing else {
            return Ok(None);
        };
        match root.read(file)? {
            Some(text) => serde_json::from_str(&text).map(Some).map_err(|e| {
                CliError::Other(format!(
                    "{file} in the data root is not JSON: {e}; nothing was read or written"
                ))
                .with_remedy("put it right in Drive, or move it away")
            }),
            None => Ok(None),
        }
    };
    let settings = read_record(layout::SETTINGS_FILE)?;
    let previous = read_record(layout::MIGRATION_FILE)?;
    // One data root, one source: a run from another folder than the one
    // the root records would mix two trees as one household's. Checked
    // before the source is listed.
    let recorded_in = |v: &Option<Value>, keys: &[&str]| {
        keys.iter()
            .find_map(|k| v.as_ref()?.get(*k)?.as_str().map(str::to_string))
    };
    let recorded = recorded_in(&settings, &["tax_docs"])
        .or_else(|| recorded_in(&previous, &["first_from", "from"]));
    if let Some(recorded) = &recorded {
        if *recorded != from.to_string() {
            return Err(CliError::Usage(format!(
                "this data root was migrated from {recorded}, not {from}; nothing was read \
                 or written"
            ))
            .because(OTHER_SOURCE)
            .with_remedy(format!(
                "run it with --from {recorded}; to move the data root to another source, \
                 change `tax_docs` in {} first",
                layout::SETTINGS_FILE
            )));
        }
    }
    let first_from =
        recorded_in(&previous, &["first_from", "from"]).unwrap_or_else(|| from.to_string());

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
        "root_made": false,
        "state_files": fates.len(),
        "new": count(Fate::New),
        "unchanged": count(Fate::Unchanged),
        "differs": count(Fate::Differs),
        "documents": documents,
        "would_write": to_copy.len(),
        "copied": 0,
        "uploaded": 0,
        "unverified": [],
        "settings_written": false,
        "docs_index": null,
        "skipped": skipped,
        "files": files,
    });
    if args.dry_run {
        return Ok(out);
    }

    let replaced = to_copy.len() - count(Fate::New);
    let mut ask = format!(
        "Copy {} new file(s) from {from} into the tax data root of Drive profile `{profile}`",
        count(Fate::New)
    );
    if replaced > 0 {
        ask.push_str(&format!(", replacing {replaced} it holds with other bytes"));
    }
    if existing.is_none() {
        ask.push_str(", in a new folder");
    }
    ask.push_str(", and write its docs index?");
    confirm(&ask)?;

    let (root, made) = match existing {
        Some(root) => (root, false),
        None => {
            let (root, made) = Root::open_or_make(cli, profile, env.lock_dir)?;
            if !made {
                return Err(CliError::Other(
                    "a data root appeared while this run was planning; nothing was written".into(),
                )
                .with_remedy("run it again to plan against that one"));
            }
            (root, made)
        }
    };
    out["root"] = json!({"id": root.folder.id, "name": root.folder.name});
    out["root_made"] = json!(made);

    // The source is recorded before anything is copied, so a run stopped
    // part way leaves a data root that still refuses another source.
    if recorded.is_none() {
        let started = json!({
            "schema": layout::MIGRATION_SCHEMA,
            "started_at": pk_cli_core::dates::fmt_rfc3339(now),
            "from": from.to_string(),
            "first_from": first_from,
            "complete": false,
        });
        root.write(layout::MIGRATION_FILE, &pretty(&started)?)?;
    }

    // Read what is to be copied, a few at a time, each checked against the
    // listing's md5 before anything is written.
    let read = read_all(gdrv, from, &to_copy)?;
    let unverified: Vec<&str> = read
        .iter()
        .filter(|r| !r.verified)
        .map(|r| r.path.as_str())
        .collect();
    let batch: Vec<(&str, &[u8])> = read
        .iter()
        .map(|r| (r.path.as_str(), r.content.as_bytes()))
        .collect();
    let sent = root.write_many(&batch)?;

    if settings.is_none() {
        let fresh = json!({
            "schema": layout::SETTINGS_SCHEMA,
            "tax_docs": from.to_string(),
            "docs_index": {"max_age_hours": docs::DEFAULT_MAX_AGE_HOURS},
        });
        root.write(layout::SETTINGS_FILE, &pretty(&fresh)?)?;
    }

    // The entities just copied attribute the documents. Ones that do not
    // read, or a Drive failure reading them, do not stop a migration whose
    // state is already written: the index records why (so it reads as
    // stale), and so does the output.
    let attribution = docs::Attribution::read(&root).unwrap_or_else(|e| docs::Attribution {
        error: Some(format!("reading {}: {e}", tax_core::store::ENTITIES_FILE)),
        ..docs::Attribution::default()
    });
    let index = docs::build(
        &items,
        &from.folder,
        now,
        docs::max_age_hours(settings.as_ref()),
        &attribution,
    );
    root.write(layout::DOCS_INDEX_FILE, &pretty(&index)?)?;

    let record = json!({
        "schema": layout::MIGRATION_SCHEMA,
        "migrated_at": pk_cli_core::dates::fmt_rfc3339(now),
        "from": from.to_string(),
        "first_from": first_from,
        "complete": true,
        "copied": read.len(),
        "unverified": unverified,
        "unchanged": count(Fate::Unchanged),
        "left_differing": if args.update { 0 } else { count(Fate::Differs) },
        "documents_indexed": documents,
    });
    root.write(layout::MIGRATION_FILE, &pretty(&record)?)?;

    out["copied"] = json!(read.len());
    out["uploaded"] = json!(sent);
    out["unverified"] = json!(unverified);
    out["settings_written"] = json!(settings.is_none());
    out["docs_index"] = json!({
        "count": index["count"],
        "generated_at": index["generated_at"],
        "stale_after": index["stale_after"],
        "attribution_error": attribution.error,
    });
    Ok(out)
}

/// One file read for the copy.
struct Read {
    path: String,
    content: String,
    /// Its md5 matched the listing's; `false` when the listing had none.
    verified: bool,
}

/// Each item's text, read through gdrv at most [`READERS`] at a time. The
/// first failure stops the copy before anything is written.
fn read_all(gdrv: &Gdrv, from: &Address, items: &[&Item]) -> Result<Vec<Read>, CliError> {
    let mut out = Vec::with_capacity(items.len());
    for chunk in items.chunks(READERS) {
        let results: Vec<Result<Read, CliError>> = std::thread::scope(|s| {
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

/// One file's text, its md5 computed here from the bytes about to be
/// written and checked against the listing's.
fn read_one(gdrv: &Gdrv, from: &Address, item: &Item) -> Result<Read, CliError> {
    let text = gdrv.cat(from, &item.id)?;
    let actual = format!("{:x}", md5::compute(text.content.as_bytes()));
    for named in [&item.md5, &text.md5].into_iter().flatten() {
        if !named.eq_ignore_ascii_case(&actual) {
            return Err(CliError::Upstream(format!(
                "{} read back with other bytes than the listing names (it may have changed \
                 while it was being copied); nothing was written",
                item.path
            ))
            .with_remedy("run the migration again"));
        }
    }
    Ok(Read {
        path: item.path.clone(),
        content: text.content,
        verified: item.md5.is_some(),
    })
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
        if let Some(e) = v["docs_index"]["attribution_error"].as_str() {
            println!(
                "the documents were not attributed to entities ({e}); the index reads as stale \
                 until `taxc docs index` runs with entities.json put right"
            );
        }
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

    fn attempt(h: &Harness, g: &FakeGdrv, dry_run: bool, update: bool) -> Result<Value, CliError> {
        let a = args(dry_run, update);
        let (profile, from) = check(&h.cli(), &a).unwrap();
        let mut yes = |_: &str| Ok(());
        run(
            &h.cli(),
            &g.gdrv,
            &profile,
            &from,
            &a,
            &Env {
                now: NOW,
                lock_dir: h.tmp.path(),
            },
            &mut yes,
        )
    }

    fn migrate(h: &Harness, g: &FakeGdrv, dry_run: bool, update: bool) -> Value {
        attempt(h, g, dry_run, update).unwrap()
    }

    fn profile() -> ProfileName {
        ProfileName::parse(PROFILE).unwrap()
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
        assert_eq!(v["docs_index"]["attribution_error"], Value::Null);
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
        let err = run(
            &h.cli(),
            &g.gdrv,
            &profile,
            &from,
            &a,
            &Env {
                now: NOW,
                lock_dir: h.tmp.path(),
            },
            &mut |_: &str| Ok(()),
        )
        .unwrap_err();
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
        for from in ["Tax Docs", "gdrive:owner/folderSource1/2025"] {
            let mut a = args(true, false);
            a.from = from.into();
            assert_eq!(check(&h.cli(), &a).unwrap_err().exit_code(), 2, "{from}");
        }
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

    /// The state files in the data root, if there is one.
    fn held(h: &Harness) -> Vec<String> {
        match root::find(&h.cli(), &profile()).unwrap() {
            Found::None => Vec::new(),
            Found::One(_) => state_paths(h),
        }
    }

    #[test]
    fn a_file_that_reads_back_with_other_bytes_stops_the_run_before_any_copy() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        tree(&g);
        let id = g.file("facts.json", "{\"schema\":\"tax-facts/v1\"}\n");
        // gdrv serves other bytes than the listing's md5 names, and says
        // nothing of its own md5.
        g.serve(&id, "{\"schema\":\"tax-facts/v1\",\"cut", None, "utf-8");
        let err = attempt(&h, &g, false, false).unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
        assert!(err.to_string().contains("facts.json"));
        // Only the source record, written before anything is read.
        assert_eq!(held(&h), vec!["migration.json"]);
    }

    #[test]
    fn a_file_gdrv_does_not_give_as_text_stops_the_run() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        tree(&g);
        let id = g.file("facts.json", "{}");
        g.serve(&id, "e30=", None, "base64");
        let err = attempt(&h, &g, false, false).unwrap_err();
        assert_eq!(err.exit_code(), 1, "{err}");
        assert_eq!(held(&h), vec!["migration.json"]);
    }

    #[test]
    fn a_file_the_listing_gives_no_md5_for_is_copied_and_named_unverified() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        let id = g.file("entities.json", "{}");
        g.set(&id, "md5", Value::Null);
        let v = migrate(&h, &g, false, false);
        assert_eq!(v["copied"], 1);
        assert_eq!(v["unverified"], json!(["entities.json"]));
    }

    #[test]
    fn shared_and_unsafe_paths_are_skipped_not_copied() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        g.file("entities.json", "{}");
        g.file("facts.json", "{\"a\":1}");
        g.file("facts.json", "{\"a\":2}");
        g.file("../outside.json", "{}");
        let v = migrate(&h, &g, false, false);
        let skipped: Vec<&str> = v["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["path"].as_str().unwrap())
            .collect();
        assert_eq!(skipped, vec!["facts.json", "facts.json", "../outside.json"]);
        assert_eq!(v["copied"], 1);
        assert!(!state_paths(&h)
            .iter()
            .any(|p| p.contains("facts") || p.contains("outside")));
    }

    #[test]
    fn a_listing_that_is_not_whole_is_refused() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        tree(&g);
        g.listing_mode("bytes");
        let err = attempt(&h, &g, true, false).unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert!(err.to_string().contains("whole"), "{err}");
    }

    #[test]
    fn settings_that_do_not_read_stop_the_run_before_any_copy() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        g.file("entities.json", "{}");
        migrate(&h, &g, false, false);
        let root = Root::open(&h.cli(), &profile()).unwrap();
        root.write(layout::SETTINGS_FILE, "{ not json").unwrap();
        g.file("facts.json", "{}");
        for dry_run in [true, false] {
            let err = attempt(&h, &g, dry_run, false).unwrap_err();
            assert!(err.to_string().contains("collector.json"), "{err}");
        }
        assert!(!state_paths(&h).contains(&"facts.json".to_string()));
    }

    #[test]
    fn the_question_names_the_plan_and_a_no_writes_nothing() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        tree(&g);
        let a = args(false, false);
        let (profile, from) = check(&h.cli(), &a).unwrap();
        let mut asked = Vec::new();
        let mut no = |q: &str| {
            asked.push(q.to_string());
            Err(CliError::ConfirmationRequired("cancelled".into()))
        };
        let err = run(
            &h.cli(),
            &g.gdrv,
            &profile,
            &from,
            &a,
            &Env {
                now: NOW,
                lock_dir: h.tmp.path(),
            },
            &mut no,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 6);
        assert_eq!(asked.len(), 1);
        assert!(asked[0].starts_with("Copy 4 new file(s)"), "{}", asked[0]);
        assert!(asked[0].contains("in a new folder"), "{}", asked[0]);
        assert!(matches!(
            root::find(&h.cli(), &profile).unwrap(),
            Found::None
        ));
    }

    #[test]
    fn a_dry_run_and_a_run_print_the_same_keys() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        tree(&g);
        let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        let dry = migrate(&h, &g, true, false);
        let real = migrate(&h, &g, false, false);
        assert_eq!(keys(&dry), keys(&real));
        assert_eq!(real["root_made"], true);
    }

    #[test]
    fn a_second_source_is_refused() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        tree(&g);
        migrate(&h, &g, false, false);
        let mut a = args(false, false);
        a.from = "gdrive:owner/folderSource2".into();
        let (profile, from) = check(&h.cli(), &a).unwrap();
        let env = Env {
            now: NOW,
            lock_dir: h.tmp.path(),
        };
        let listed = g.calls().len();
        for dry_run in [true, false] {
            a.dry_run = dry_run;
            let err = run(
                &h.cli(),
                &g.gdrv,
                &profile,
                &from,
                &a,
                &env,
                &mut |_: &str| Ok(()),
            )
            .unwrap_err();
            assert_eq!(err.exit_code(), 2);
            assert_eq!(err.reason(), Some(OTHER_SOURCE));
        }
        assert_eq!(g.calls().len(), listed, "the other source was not listed");
        let root = Root::open(&h.cli(), &profile).unwrap();
        let record: Value =
            serde_json::from_str(&root.read(layout::MIGRATION_FILE).unwrap().unwrap()).unwrap();
        assert_eq!(record["first_from"], ADDRESS);
    }

    #[test]
    fn a_first_run_stopped_part_way_still_keeps_to_its_source() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        tree(&g);
        let gone = g.file("positions/2026-12-02/example.json", "{}\n");
        g.unserve(&gone);
        let mut a = args(false, false);
        let (profile, from) = check(&h.cli(), &a).unwrap();
        let env = Env {
            now: NOW,
            lock_dir: h.tmp.path(),
        };
        let mut yes = |_: &str| Ok(());
        let err = run(&h.cli(), &g.gdrv, &profile, &from, &a, &env, &mut yes).unwrap_err();
        assert_eq!(err.exit_code(), 4, "{err}");
        let root = Root::open(&h.cli(), &profile).unwrap();
        let record: Value =
            serde_json::from_str(&root.read(layout::MIGRATION_FILE).unwrap().unwrap()).unwrap();
        assert_eq!(record["first_from"], ADDRESS);
        assert_eq!(record["complete"], false);
        assert!(root.read(layout::SETTINGS_FILE).unwrap().is_none());

        a.from = "gdrive:owner/folderSource2".into();
        let (profile, other) = check(&h.cli(), &a).unwrap();
        let err = run(&h.cli(), &g.gdrv, &profile, &other, &a, &env, &mut yes).unwrap_err();
        assert_eq!(err.reason(), Some(OTHER_SOURCE));
    }

    #[test]
    fn entities_drive_does_not_give_leave_the_index_marked_too() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        tree(&g);
        // A first run reads nothing from the data root before the copy, so
        // the first download is the entities' read for attribution.
        h.fake.fail_next(
            "alt=media",
            400,
            "badRequest",
            1,
            pk_cli_drive::google::fake::When::Before,
        );
        let v = migrate(&h, &g, false, false);
        assert_eq!(v["copied"], 4);
        let error = v["docs_index"]["attribution_error"].as_str().unwrap();
        assert!(error.starts_with("reading entities.json"), "{error}");
        let root = Root::open(&h.cli(), &ProfileName::parse(PROFILE).unwrap()).unwrap();
        let record: Value =
            serde_json::from_str(&root.read(layout::MIGRATION_FILE).unwrap().unwrap()).unwrap();
        assert_eq!(record["complete"], true);
    }

    #[test]
    fn entities_that_do_not_read_leave_the_index_marked_and_say_so() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        g.file("entities.json", "{ torn\n");
        g.document("inbox/scan.pdf", 384);
        let v = migrate(&h, &g, false, false);
        assert!(v["docs_index"]["attribution_error"].is_string(), "{v}");
        let root = Root::open(&h.cli(), &ProfileName::parse(PROFILE).unwrap()).unwrap();
        let index: Value =
            serde_json::from_str(&root.read(layout::DOCS_INDEX_FILE).unwrap().unwrap()).unwrap();
        assert!(index["attribution"]["error"].is_string());
        let md5 = docs::entities_md5(&root).unwrap();
        assert_eq!(
            docs::stale_reason(&index, NOW, md5.as_deref()),
            Some("attribution_failed")
        );
    }

    #[test]
    fn a_root_made_while_the_plan_waited_stops_the_run() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        tree(&g);
        let a = args(false, false);
        let (profile, from) = check(&h.cli(), &a).unwrap();
        let env = Env {
            now: NOW,
            lock_dir: h.tmp.path(),
        };
        // Another run makes the data root while this one asks.
        let mut meanwhile = |_: &str| {
            let other = h
                .fake
                .add_folder(pk_cli_drive::google::fake::MY_DRIVE, "Tax workspace");
            h.fake
                .set_property(&other, root::MARK_KEY, root::MARK_VALUE);
            Ok(())
        };
        let err = run(&h.cli(), &g.gdrv, &profile, &from, &a, &env, &mut meanwhile).unwrap_err();
        assert!(err.to_string().contains("appeared"), "{err}");
        let root = Root::open(&h.cli(), &profile).unwrap();
        assert!(root.list("").unwrap().is_empty(), "nothing written");
    }

    #[test]
    fn a_migration_record_that_does_not_read_stops_the_run() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        tree(&g);
        migrate(&h, &g, false, false);
        let root = Root::open(&h.cli(), &profile()).unwrap();
        root.write(layout::SETTINGS_FILE, "{\"tax_docs\": null}")
            .unwrap();
        root.write(layout::MIGRATION_FILE, "{ torn").unwrap();
        let err = attempt(&h, &g, true, false).unwrap_err();
        assert!(err.to_string().contains("migration.json"), "{err}");
    }

    #[test]
    fn a_source_recorded_only_in_the_migration_record_is_kept_to() {
        let h = Harness::new();
        h.signed_in();
        let g = FakeGdrv::new();
        tree(&g);
        migrate(&h, &g, false, false);
        let root = Root::open(&h.cli(), &profile()).unwrap();
        root.write(layout::SETTINGS_FILE, "{\"tax_docs\": 7}")
            .unwrap();
        let mut a = args(true, false);
        a.from = "gdrive:owner/folderSource2".into();
        let (profile, from) = check(&h.cli(), &a).unwrap();
        let env = Env {
            now: NOW,
            lock_dir: h.tmp.path(),
        };
        let err = run(
            &h.cli(),
            &g.gdrv,
            &profile,
            &from,
            &a,
            &env,
            &mut |_: &str| Ok(()),
        )
        .unwrap_err();
        assert_eq!(err.reason(), Some(OTHER_SOURCE));
    }
}
