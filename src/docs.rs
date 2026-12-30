//! The docs index (`docs-index.json`, `tax-docs-index/v1`): each document of
//! the Tax Docs tree with its Drive id and link, so the portal lists them and
//! opens each in Drive under the owner's own session. The app never reads
//! a document's bytes, and the documents are never copied (decision D1).
//!
//! The index says when it was made (`generated_at`) and when it goes stale
//! (`stale_after`, `max_age_hours` later). A reader past `stale_after`
//! treats it as out of date: a document added since is not in it.

use clap::{Args, Subcommand};
use pk_cli_config::profile::ProfileName;
use pk_cli_core::CliError;
use pk_cli_drive::google::DriveCli;
use serde_json::{json, Value};
use tax_core::store::{entity_matches, file_matches_form, Entity};

use crate::gdrv::{Address, Gdrv, Item};
use crate::layout::{self, Kind};
use crate::root::Root;

/// How long an index is current when the settings name no other age.
pub const DEFAULT_MAX_AGE_HOURS: u64 = 7 * 24;

/// The Drive page that opens an item, a file or one of Google's own.
pub fn link(id: &str) -> String {
    format!("https://drive.google.com/open?id={id}")
}

/// One indexed document, with the entities that claim it (by the engine's
/// own rule, the one the checklist uses) and the forms its filename carries
/// for them.
pub fn entry(item: &Item, entities: &[Entity]) -> Value {
    let mut parts = item.path.split('/');
    let top = parts.next().unwrap_or_default();
    let year = layout::year_of(top).filter(|_| item.path.contains('/'));
    let place = match (year, top) {
        (Some(_), _) => "year",
        (None, "inbox") => "inbox",
        _ => "other",
    };
    let name = item.path.rsplit('/').next().unwrap_or_default();
    let mut v = json!({
        "id": item.id,
        "name": name,
        "path": item.path,
        "year": year,
        "place": place,
        "kind": item.kind,
        "link": link(&item.id),
    });
    let claimed: Vec<&Entity> = entities
        .iter()
        .filter(|e| entity_matches(e, &item.path))
        .collect();
    let mut forms: Vec<&str> = claimed
        .iter()
        .flat_map(|e| e.expected_forms.iter())
        .map(String::as_str)
        .filter(|f| file_matches_form(&item.path, f))
        .collect();
    forms.sort_unstable();
    forms.dedup();
    v["entities"] = json!(claimed.iter().map(|e| e.id.as_str()).collect::<Vec<_>>());
    v["forms"] = json!(forms);
    for (key, value) in [
        ("size", item.size.map(Value::from)),
        ("modified", item.modified.clone().map(Value::from)),
        ("md5", item.md5.clone().map(Value::from)),
    ] {
        if let Some(value) = value {
            v[key] = value;
        }
    }
    v
}

/// The index of every document among `items`, made at `now` (Unix seconds),
/// sorted by path. `source` names the Tax Docs folder it lists.
pub fn build(
    items: &[Item],
    source_folder: &str,
    now: i64,
    max_age_hours: u64,
    entities: &[Entity],
) -> Value {
    let mut documents: Vec<&Item> = items
        .iter()
        .filter(|i| layout::classify(i) == Kind::Document)
        .collect();
    documents.sort_by(|a, b| a.path.cmp(&b.path).then(a.id.cmp(&b.id)));
    let max_age_secs = i64::try_from(max_age_hours.saturating_mul(3600)).unwrap_or(i64::MAX);
    json!({
        "schema": layout::DOCS_INDEX_SCHEMA,
        "generated_at": pk_cli_core::dates::fmt_rfc3339(now),
        "max_age_hours": max_age_hours,
        "stale_after": pk_cli_core::dates::fmt_rfc3339(now.saturating_add(max_age_secs)),
        "source": {"folder": source_folder},
        "count": documents.len(),
        "documents": documents
            .into_iter()
            .map(|d| entry(d, entities))
            .collect::<Vec<_>>(),
    })
}

/// The index's age limit from the data root's settings, else the default.
pub fn max_age_hours(settings: Option<&Value>) -> u64 {
    settings
        .and_then(|s| s["docs_index"]["max_age_hours"].as_u64())
        .filter(|h| *h > 0)
        .unwrap_or(DEFAULT_MAX_AGE_HOURS)
}

/// Whether an index is past its `stale_after` at `now`. One that does not
/// say is stale.
pub fn is_stale(index: &Value, now: i64) -> bool {
    index["stale_after"]
        .as_str()
        .and_then(parse_rfc3339)
        .is_none_or(|after| now > after)
}

/// `YYYY-MM-DDTHH:MM:SSZ` as Unix seconds (the form this crate writes).
pub fn parse_rfc3339(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    if b.len() != 20 || b[10] != b'T' || b[19] != b'Z' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| text.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, s) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let days =
        pk_cli_core::dates::days_from_civil((y, u32::try_from(mo).ok()?, u32::try_from(d).ok()?));
    Some(days * 86_400 + h * 3600 + mi * 60 + s)
}

// ------------------------------------------------------------- the command

#[derive(Subcommand, Debug, Clone)]
pub enum DocsCommand {
    /// Rebuild docs-index.json from the Tax Docs tree, read through gdrv.
    Index(IndexArgs),
    /// When the index was made, and whether it is stale (tax-docs-status/v1).
    Status {
        /// taxc's Drive profile.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
    },
}

#[derive(Args, Debug, Clone, Default)]
pub struct IndexArgs {
    /// taxc's Drive profile: the Google account whose data root holds the
    /// index.
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,
    /// List what the index would hold; write nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Do not ask before writing (needed without a terminal).
    #[arg(long)]
    pub force: bool,
}

/// The DTOs.
pub const INDEX_SCHEMA: &str = "tax-docs-index-run";
pub const STATUS_SCHEMA: &str = "tax-docs-status";

/// The Tax Docs tree the settings name (`tax_docs`).
fn source(root: &Root) -> Result<(Option<Value>, Address), CliError> {
    let missing = || {
        CliError::NotFound(format!(
            "the data root's {} names no Tax Docs tree (`tax_docs`)",
            layout::SETTINGS_FILE
        ))
        .with_remedy(
            "`taxc migrate` writes it; or add `\"tax_docs\": \"gdrive:<profile>/<folder id>\"`",
        )
    };
    let text = root.read(layout::SETTINGS_FILE)?.ok_or_else(missing)?;
    let settings: Value = serde_json::from_str(&text)
        .map_err(|e| CliError::Other(format!("{} is not JSON: {e}", layout::SETTINGS_FILE)))?;
    let address = settings["tax_docs"].as_str().ok_or_else(missing)?;
    let address = Address::parse(address)?;
    Ok((Some(settings), address))
}

/// The entities in the data root, for attribution. None is an empty list.
pub fn entities(root: &Root) -> Result<Vec<Entity>, CliError> {
    let Some(text) = root.read(tax_core::store::ENTITIES_FILE)? else {
        return Ok(Vec::new());
    };
    entities_from(&text)
}

/// The entities in an `entities.json` text.
pub fn entities_from(text: &str) -> Result<Vec<Entity>, CliError> {
    let store = tax_core::store::Store::new(tax_core::drive::Backend::new(
        tax_core::drive::MemoryRoot::new([(
            tax_core::store::ENTITIES_FILE.to_string(),
            text.to_string(),
        )]),
    ));
    store
        .load_entities()
        .map_err(|e| CliError::Other(format!("the data root's {e}")))
}

/// Asked once the index is built and before it is written.
pub type Confirm<'a> = &'a mut dyn FnMut(&str) -> Result<(), CliError>;

/// Rebuild the index: list the Tax Docs tree, attribute each document, and
/// write `docs-index.json` unless a dry run.
pub fn index(
    cli: &DriveCli,
    gdrv: &Gdrv,
    profile: &ProfileName,
    args: &IndexArgs,
    now: i64,
    confirm: Confirm<'_>,
) -> Result<Value, CliError> {
    cli.require_configured(profile)?;
    let root = Root::open(cli, profile)?;
    let (settings, address) = source(&root)?;
    let entities = entities(&root)?;
    let items = gdrv.list_tree(&address)?;
    let index = build(
        &items,
        &address.folder,
        now,
        max_age_hours(settings.as_ref()),
        &entities,
    );
    let previous = root
        .read(layout::DOCS_INDEX_FILE)?
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let unclaimed = index["documents"].as_array().map_or(0, |d| {
        d.iter()
            .filter(|e| e["entities"].as_array().is_none_or(Vec::is_empty))
            .count()
    });
    let mut out = json!({
        "profile": profile.as_str(),
        "source": address.to_string(),
        "dry_run": args.dry_run,
        "count": index["count"],
        "unclaimed": unclaimed,
        "previous_count": previous.as_ref().map(|p| p["count"].clone()),
        "generated_at": index["generated_at"],
        "stale_after": index["stale_after"],
        "written": false,
    });
    if args.dry_run {
        return Ok(out);
    }
    confirm(&format!(
        "Write the docs index of {} document(s) to the data root `{}`?",
        index["count"], root.folder.name
    ))?;
    let text = serde_json::to_string_pretty(&index)
        .map_err(|e| CliError::Other(format!("serializing: {e}")))?;
    root.write(layout::DOCS_INDEX_FILE, &(text + "\n"))?;
    out["written"] = json!(true);
    Ok(out)
}

/// The index's age: when it was made and whether it is stale now. No index
/// is exit 4.
pub fn status(cli: &DriveCli, profile: &ProfileName, now: i64) -> Result<Value, CliError> {
    let root = Root::open(cli, profile)?;
    let text = root.read(layout::DOCS_INDEX_FILE)?.ok_or_else(|| {
        CliError::NotFound(format!("the data root has no {}", layout::DOCS_INDEX_FILE))
            .with_remedy(format!("`taxc docs index --profile {profile}` makes it"))
    })?;
    let index: Value = serde_json::from_str(&text)
        .map_err(|e| CliError::Other(format!("{} is not JSON: {e}", layout::DOCS_INDEX_FILE)))?;
    Ok(json!({
        "profile": profile.as_str(),
        "count": index["count"],
        "generated_at": index["generated_at"],
        "stale_after": index["stale_after"],
        "stale": is_stale(&index, now),
    }))
}

pub fn render_index(v: &Value) {
    println!(
        "{} document(s) in {} ({} claimed by no entity){}",
        v["count"],
        v["source"].as_str().unwrap_or("?"),
        v["unclaimed"],
        if v["written"] == true {
            "; written"
        } else {
            "; dry run, nothing written"
        }
    );
    println!("stale after {}", v["stale_after"].as_str().unwrap_or("?"));
}

pub fn render_status(v: &Value) {
    println!(
        "{} document(s), made {}, stale after {}{}",
        v["count"],
        v["generated_at"].as_str().unwrap_or("?"),
        v["stale_after"].as_str().unwrap_or("?"),
        if v["stale"] == true {
            ": STALE, run `taxc docs index`"
        } else {
            ""
        }
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(path: &str, kind: &str, id: &str) -> Item {
        Item {
            path: path.into(),
            kind: kind.into(),
            id: id.into(),
            parent: Some("p".into()),
            size: (kind == "file").then_some(512),
            modified: Some("2026-03-01T09:30:00Z".into()),
            md5: (kind == "file").then(|| "0123456789abcdef0123456789abcdef".into()),
        }
    }

    #[test]
    fn the_index_lists_documents_with_links_and_says_when_it_goes_stale() {
        let items = vec![
            item("entities.json", "file", "s1"),
            item("2025/Employment/2025_W-2_Example.pdf", "file", "d1"),
            item("inbox/scan.pdf", "file", "d2"),
            item("2025/notes.md", "file", "s2"),
            item("2025/Planning", "document", "g1"),
            item("loose.pdf", "file", "d3"),
        ];
        // 2026-01-01T00:00:00Z
        let index = build(&items, "folderTaxDocs", 1_767_225_600, 24, &[]);
        assert_eq!(index["schema"], "tax-docs-index/v1");
        assert_eq!(index["generated_at"], "2026-01-01T00:00:00Z");
        assert_eq!(index["stale_after"], "2026-01-02T00:00:00Z");
        assert_eq!(index["count"], 4);
        let docs = index["documents"].as_array().unwrap();
        let paths: Vec<&str> = docs.iter().map(|d| d["path"].as_str().unwrap()).collect();
        assert_eq!(
            paths,
            vec![
                "2025/Employment/2025_W-2_Example.pdf",
                "2025/Planning",
                "inbox/scan.pdf",
                "loose.pdf"
            ]
        );
        assert_eq!(docs[0]["year"], 2025);
        assert_eq!(docs[0]["place"], "year");
        assert_eq!(docs[0]["name"], "2025_W-2_Example.pdf");
        assert_eq!(docs[0]["link"], "https://drive.google.com/open?id=d1");
        assert_eq!(docs[0]["size"], 512);
        assert_eq!(docs[1]["kind"], "document");
        assert!(docs[1].get("md5").is_none());
        assert_eq!(docs[2]["place"], "inbox");
        assert_eq!(docs[2]["year"], Value::Null);
        assert_eq!(docs[3]["place"], "other");
    }

    #[test]
    fn the_age_limit_comes_from_the_settings() {
        assert_eq!(max_age_hours(None), DEFAULT_MAX_AGE_HOURS);
        let s = json!({"docs_index": {"max_age_hours": 48}});
        assert_eq!(max_age_hours(Some(&s)), 48);
        let zero = json!({"docs_index": {"max_age_hours": 0}});
        assert_eq!(max_age_hours(Some(&zero)), DEFAULT_MAX_AGE_HOURS);
    }

    fn invented_entity() -> Entity {
        serde_json::from_value(json!({
            "id": "example-employer", "name": "Example Employer", "kind": "employer",
            "expected_forms": ["W-2"], "aliases": ["Employment"]
        }))
        .unwrap()
    }

    #[test]
    fn each_document_names_the_entities_that_claim_it_and_their_forms() {
        let items = vec![
            item("2025/Employment/2025_W-2_Example.pdf", "file", "d1"),
            item("inbox/scan.pdf", "file", "d2"),
        ];
        let index = build(&items, "f", 0, 24, &[invented_entity()]);
        let docs = index["documents"].as_array().unwrap();
        assert_eq!(docs[0]["entities"], json!(["example-employer"]));
        assert_eq!(docs[0]["forms"], json!(["W-2"]));
        assert_eq!(docs[1]["entities"], json!([]));
        assert_eq!(docs[1]["forms"], json!([]));
    }

    #[test]
    fn an_index_goes_stale_after_its_time() {
        let index = build(&[], "f", 1_767_225_600, 24, &[]);
        assert!(!is_stale(&index, 1_767_225_600 + 3600));
        assert!(is_stale(&index, 1_767_225_600 + 25 * 3600));
        assert!(is_stale(&json!({}), 0));
        assert_eq!(parse_rfc3339("2026-01-01T00:00:00Z"), Some(1_767_225_600));
        assert_eq!(parse_rfc3339("2026-01-01"), None);
    }

    mod command {
        use super::super::*;
        use crate::drive::test_support::{Harness, PROFILE};
        use crate::gdrv::test_support::{FakeGdrv, ADDRESS};

        const NOW: i64 = 1_767_225_600;

        fn profile() -> ProfileName {
            ProfileName::parse(PROFILE).unwrap()
        }

        fn setup(settings: Option<Value>) -> (Harness, FakeGdrv) {
            let h = Harness::new();
            h.signed_in();
            let (root, _) = Root::open_or_make(&h.cli(), &profile(), h.tmp.path()).unwrap();
            if let Some(s) = settings {
                root.write(layout::SETTINGS_FILE, &s.to_string()).unwrap();
            }
            root.write(
                "entities.json",
                &json!({"schema": "tax-entities/v1", "entities": [{
                    "id": "example-employer", "name": "Example Employer", "kind": "employer",
                    "expected_forms": ["W-2"], "aliases": ["Employment"]}]})
                .to_string(),
            )
            .unwrap();
            let g = FakeGdrv::new();
            g.file("entities.json", "{}");
            g.document("2026/Employment/2026_W-2_Example.pdf", 640);
            g.document("inbox/scan.pdf", 384);
            (h, g)
        }

        fn run(h: &Harness, g: &FakeGdrv, dry_run: bool) -> Result<Value, CliError> {
            let args = IndexArgs {
                profile: Some(PROFILE.into()),
                dry_run,
                force: true,
            };
            index(&h.cli(), &g.gdrv, &profile(), &args, NOW, &mut |_: &str| {
                Ok(())
            })
        }

        #[test]
        fn the_index_is_rebuilt_from_the_tree_the_settings_name() {
            let (h, g) = setup(Some(
                json!({"tax_docs": ADDRESS, "docs_index": {"max_age_hours": 24}}),
            ));
            let dry = run(&h, &g, true).unwrap();
            assert_eq!(dry["count"], 2);
            assert_eq!(dry["written"], false);
            assert!(
                status(&h.cli(), &profile(), NOW).is_err(),
                "a dry run writes nothing"
            );

            let v = run(&h, &g, false).unwrap();
            assert_eq!(v["written"], true);
            assert_eq!(v["unclaimed"], 1);
            let root = Root::open(&h.cli(), &profile()).unwrap();
            let written: Value =
                serde_json::from_str(&root.read(layout::DOCS_INDEX_FILE).unwrap().unwrap())
                    .unwrap();
            assert_eq!(written["documents"][0]["forms"], json!(["W-2"]));
            assert_eq!(written["source"]["folder"], "folderSource1");
            // Only gdrv's read listing ran.
            assert!(
                g.calls().iter().all(|c| c.starts_with("--json ls -R ")),
                "{:?}",
                g.calls()
            );

            let fresh = status(&h.cli(), &profile(), NOW + 3600).unwrap();
            assert_eq!(fresh["stale"], false);
            let old = status(&h.cli(), &profile(), NOW + 25 * 3600).unwrap();
            assert_eq!(old["stale"], true);
        }

        #[test]
        fn settings_that_name_no_tree_are_exit_4() {
            let (h, g) = setup(None);
            assert_eq!(run(&h, &g, true).unwrap_err().exit_code(), 4);
            assert!(g.calls().is_empty());
        }

        #[test]
        fn no_index_yet_is_exit_4() {
            let (h, _) = setup(None);
            assert_eq!(
                status(&h.cli(), &profile(), NOW).unwrap_err().exit_code(),
                4
            );
        }
    }
}
