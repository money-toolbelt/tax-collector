//! The docs index (`docs-index.json`, `tax-docs-index/v1`): each document of
//! the Tax Docs tree with its Drive id and link, so the portal lists them and
//! opens each in Drive under the owner's own session. The app never reads
//! a document's bytes, and the documents are never copied (decision D1).
//!
//! A reader treats the index as out of date when any of these holds (the
//! reasons [`stale_reason`] gives):
//!
//! | Reason | When |
//! |---|---|
//! | `unattributed` | It has no `attribution` object (made before taxc wrote one) |
//! | `attribution_failed` | `attribution.error` is not null: the entities did not read when it was made |
//! | `entities_changed` | `attribution.entities_md5` is not the md5 of the data root's `entities.json` now, as hex: the md5 of the file's bytes, which is Drive's own `md5Checksum` for it. `null` there means there was no `entities.json`, so one there now differs too, and so does one removed |
//! | `expired` | Now is past `stale_after` (`generated_at` plus `max_age_hours`), or `stale_after` is not `YYYY-MM-DDTHH:MM:SSZ` |
//!
//! A document added to Tax Docs after `generated_at` is not in the index;
//! `stale_after` bounds how long that can go unnoticed.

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
    attribution: &Attribution,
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
        "attribution": {
            "entities_md5": attribution.md5,
            "error": attribution.error,
        },
        "count": documents.len(),
        "documents": documents
            .into_iter()
            .map(|d| entry(d, &attribution.entities))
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

/// Why an index is out of date at `now`, if it is. `entities_md5` is the
/// md5 of the data root's `entities.json` now (`None` when there is none).
///
/// | Reason | When |
/// |---|---|
/// | `unattributed` | It says nothing of the entities it was attributed with |
/// | `attribution_failed` | The entities did not read when it was made |
/// | `entities_changed` | `entities.json` is not the one it was attributed with |
/// | `expired` | Past its `stale_after`, or it gives none that reads |
pub fn stale_reason(index: &Value, now: i64, entities_md5: Option<&str>) -> Option<&'static str> {
    let attribution = &index["attribution"];
    if !attribution.is_object() {
        return Some("unattributed");
    }
    if !attribution["error"].is_null() {
        return Some("attribution_failed");
    }
    if attribution["entities_md5"].as_str() != entities_md5 {
        return Some("entities_changed");
    }
    let expired = index["stale_after"]
        .as_str()
        .and_then(parse_rfc3339)
        .is_none_or(|after| now > after);
    expired.then_some("expired")
}

/// `YYYY-MM-DDTHH:MM:SSZ` as Unix seconds (the form this crate writes).
/// Anything else, a field out of range included, is `None`.
pub fn parse_rfc3339(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    if b.len() != 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'Z'
    {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<u32> {
        let field = text.get(r)?;
        field
            .bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| field.parse().ok())?
    };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, s) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let month_days = match mo {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if d == 0 || d > month_days || h > 23 || mi > 59 || s > 59 {
        return None;
    }
    let days = pk_cli_core::dates::days_from_civil((i64::from(y), mo, d));
    Some(days * 86_400 + i64::from(h) * 3600 + i64::from(mi) * 60 + i64::from(s))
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

/// What an index's documents are attributed with: the data root's entities,
/// the md5 of the `entities.json` they came from, and why they did not
/// read, if they did not.
#[derive(Debug, Default)]
pub struct Attribution {
    pub entities: Vec<Entity>,
    pub md5: Option<String>,
    pub error: Option<String>,
}

impl Attribution {
    /// The data root's entities. One that does not read is recorded in
    /// `error`, with no entities; a Drive failure is an error.
    pub fn read(root: &Root) -> Result<Attribution, CliError> {
        let Some(text) = root.read(tax_core::store::ENTITIES_FILE)? else {
            return Ok(Attribution::default());
        };
        let md5 = Some(text_md5(&text));
        Ok(match entities_from(&text) {
            Ok(entities) => Attribution {
                entities,
                md5,
                error: None,
            },
            Err(e) => Attribution {
                entities: Vec::new(),
                md5,
                error: Some(e.to_string()),
            },
        })
    }
}

/// The md5 of a text, as hex.
pub fn text_md5(text: &str) -> String {
    format!("{:x}", md5::compute(text.as_bytes()))
}

/// The md5 of the data root's `entities.json` now, if there is one.
pub fn entities_md5(root: &Root) -> Result<Option<String>, CliError> {
    Ok(root
        .read(tax_core::store::ENTITIES_FILE)?
        .map(|t| text_md5(&t)))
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
#[allow(clippy::too_many_arguments)]
pub fn index(
    cli: &DriveCli,
    gdrv: &Gdrv,
    profile: &ProfileName,
    args: &IndexArgs,
    now: i64,
    lock_dir: &std::path::Path,
    confirm: Confirm<'_>,
) -> Result<Value, CliError> {
    cli.require_configured(profile)?;
    let root = Root::open(cli, profile)?;
    let (settings, address) = source(&root)?;
    let attribution = Attribution::read(&root)?;
    if let Some(error) = &attribution.error {
        return Err(
            CliError::Other(format!("{error}; nothing was written")).with_remedy(format!(
                "put {} right in Drive",
                tax_core::store::ENTITIES_FILE
            )),
        );
    }
    let items = gdrv.list_tree(&address)?;
    let mut index = build(
        &items,
        &address.folder,
        now,
        max_age_hours(settings.as_ref()),
        &attribution,
    );
    let previous = root
        .read(layout::DOCS_INDEX_FILE)?
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    // The run's report, from the index it describes.
    let report = |index: &Value, written: bool| {
        let unclaimed = index["documents"].as_array().map_or(0, |d| {
            d.iter()
                .filter(|e| e["entities"].as_array().is_none_or(Vec::is_empty))
                .count()
        });
        json!({
            "profile": profile.as_str(),
            "source": address.to_string(),
            "dry_run": args.dry_run,
            "count": index["count"],
            "unclaimed": unclaimed,
            "previous_count": previous.as_ref().map(|p| p["count"].clone()),
            "generated_at": index["generated_at"],
            "stale_after": index["stale_after"],
            "written": written,
        })
    };
    if args.dry_run {
        return Ok(report(&index, false));
    }
    confirm(&format!(
        "Write the docs index of {} document(s) to the data root `{}`?",
        index["count"], root.folder.name
    ))?;
    // Written under the lock every writer of the data root holds (a pull,
    // or another index), taken after the prompt so a person's thinking time
    // holds up no scheduled run. The entities are read again under it.
    let _running = crate::pull::pull_lock(lock_dir)?;
    let now_attribution = Attribution::read(&root)?;
    if now_attribution.md5 != attribution.md5 {
        if let Some(error) = &now_attribution.error {
            return Err(
                CliError::Other(format!("{error}; nothing was written")).with_remedy(format!(
                    "put {} right in Drive",
                    tax_core::store::ENTITIES_FILE
                )),
            );
        }
        index = build(
            &items,
            &address.folder,
            now,
            max_age_hours(settings.as_ref()),
            &now_attribution,
        );
    }
    let text = serde_json::to_string_pretty(&index)
        .map_err(|e| CliError::Other(format!("serializing: {e}")))?;
    root.write(layout::DOCS_INDEX_FILE, &(text + "\n"))?;
    Ok(report(&index, true))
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
    let reason = stale_reason(&index, now, entities_md5(&root)?.as_deref());
    Ok(json!({
        "profile": profile.as_str(),
        "count": index["count"],
        "generated_at": index["generated_at"],
        "stale_after": index["stale_after"],
        "stale": reason.is_some(),
        "stale_reason": reason,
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
        match v["stale_reason"].as_str() {
            Some(reason) => format!(": STALE ({reason}), run `taxc docs index`"),
            None => String::new(),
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
        let index = build(
            &items,
            "folderTaxDocs",
            1_767_225_600,
            24,
            &Attribution::default(),
        );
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
        let attribution = Attribution {
            entities: vec![invented_entity()],
            md5: Some("m".into()),
            error: None,
        };
        let index = build(&items, "f", 0, 24, &attribution);
        assert_eq!(index["attribution"]["entities_md5"], "m");
        let docs = index["documents"].as_array().unwrap();
        assert_eq!(docs[0]["entities"], json!(["example-employer"]));
        assert_eq!(docs[0]["forms"], json!(["W-2"]));
        assert_eq!(docs[1]["entities"], json!([]));
        assert_eq!(docs[1]["forms"], json!([]));
    }

    #[test]
    fn an_index_goes_stale_after_its_time() {
        let index = build(&[], "f", 1_767_225_600, 24, &Attribution::default());
        assert_eq!(stale_reason(&index, 1_767_225_600 + 3600, None), None);
        assert_eq!(
            stale_reason(&index, 1_767_225_600 + 25 * 3600, None),
            Some("expired")
        );
        let mut undated = index.clone();
        undated["stale_after"] = json!("2026-13-45T99:99:99Z");
        assert_eq!(stale_reason(&undated, 0, None), Some("expired"));
    }

    #[test]
    fn an_index_goes_stale_when_its_attribution_does() {
        let at = 1_767_225_600;
        let made = |md5: Option<&str>, error: Option<&str>| {
            let a = Attribution {
                entities: Vec::new(),
                md5: md5.map(str::to_string),
                error: error.map(str::to_string),
            };
            build(&[], "f", at, 24, &a)
        };
        let index = made(Some("aa"), None);
        assert_eq!(stale_reason(&index, at, Some("aa")), None);
        assert_eq!(
            stale_reason(&index, at, Some("bb")),
            Some("entities_changed")
        );
        assert_eq!(stale_reason(&index, at, None), Some("entities_changed"));
        assert_eq!(
            stale_reason(&made(None, None), at, Some("aa")),
            Some("entities_changed"),
            "entities added after the index"
        );
        assert_eq!(
            stale_reason(&made(Some("aa"), Some("torn")), at, Some("aa")),
            Some("attribution_failed")
        );
        assert_eq!(
            stale_reason(&json!({"stale_after": "2099-01-01T00:00:00Z"}), at, None),
            Some("unattributed")
        );
    }

    #[test]
    fn only_the_form_this_crate_writes_is_a_time() {
        assert_eq!(parse_rfc3339("2026-01-01T00:00:00Z"), Some(1_767_225_600));
        assert_eq!(parse_rfc3339("2024-02-29T23:59:59Z"), Some(1_709_251_199));
        for bad in [
            "2026-01-01",
            "2026-13-01T00:00:00Z",
            "2026-00-01T00:00:00Z",
            "2026-02-29T00:00:00Z",
            "2026-04-31T00:00:00Z",
            "2026-01-01T24:00:00Z",
            "2026-01-01T00:60:00Z",
            "2026-01-01T00:00:60Z",
            "+026-01-01T00:00:00Z",
            "2026-+1-01T00:00:00Z",
            "2026/01/01T00:00:00Z",
            "2026-01-01T00:00:00+",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad}");
        }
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
            index(
                &h.cli(),
                &g.gdrv,
                &profile(),
                &args,
                NOW,
                h.tmp.path(),
                &mut |_: &str| Ok(()),
            )
        }

        #[test]
        fn the_index_is_rebuilt_from_the_tree_the_settings_name() {
            let (h, g) = setup(Some(
                json!({"tax_docs": ADDRESS, "docs_index": {"max_age_hours": 24}}),
            ));
            let dry = run(&h, &g, true).unwrap();
            assert_eq!(dry["count"], 2);
            assert_eq!(dry["written"], false);
            assert_eq!(
                status(&h.cli(), &profile(), NOW).unwrap_err().exit_code(),
                4,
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
            assert_eq!(fresh["stale_reason"], Value::Null);
            let old = status(&h.cli(), &profile(), NOW + 25 * 3600).unwrap();
            assert_eq!(old["stale"], true);
            assert_eq!(old["stale_reason"], "expired");

            // An entity added a day later makes it stale at once.
            root.write(
                "entities.json",
                &json!({"schema": "tax-entities/v1", "entities": []}).to_string(),
            )
            .unwrap();
            let changed = status(&h.cli(), &profile(), NOW + 3600).unwrap();
            assert_eq!(changed["stale_reason"], "entities_changed");
        }

        #[test]
        fn an_index_declined_at_the_prompt_is_not_written() {
            let (h, g) = setup(Some(json!({"tax_docs": ADDRESS})));
            let args = IndexArgs {
                profile: Some(PROFILE.into()),
                dry_run: false,
                force: false,
            };
            let err = index(
                &h.cli(),
                &g.gdrv,
                &profile(),
                &args,
                NOW,
                h.tmp.path(),
                &mut |_: &str| Err(CliError::Other("declined".into())),
            )
            .unwrap_err();
            assert!(err.to_string().contains("declined"), "{err}");
            assert_eq!(
                status(&h.cli(), &profile(), NOW).unwrap_err().exit_code(),
                4
            );
        }

        #[test]
        fn an_index_is_not_written_while_a_pull_runs() {
            let (h, g) = setup(Some(json!({"tax_docs": ADDRESS})));
            let held = crate::pull::pull_lock(h.tmp.path()).unwrap();
            let err = run(&h, &g, false).unwrap_err();
            assert_eq!(err.reason(), Some(crate::pull::PULL_RUNNING));
            assert_eq!(
                status(&h.cli(), &profile(), NOW).unwrap_err().exit_code(),
                4,
                "nothing was written"
            );
            run(&h, &g, true).expect("a dry run takes no lock");
            drop(held);
            run(&h, &g, false).unwrap();
        }

        #[test]
        fn the_lock_is_taken_after_the_prompt_and_the_entities_read_again() {
            let (h, g) = setup(Some(json!({"tax_docs": ADDRESS})));
            let args = IndexArgs {
                profile: Some(PROFILE.into()),
                dry_run: false,
                force: false,
            };
            let lock_dir = h.tmp.path().to_path_buf();
            let cli = h.cli();
            // While the prompt waits, nothing is locked, and the entities
            // change.
            let mut ask = |_: &str| {
                let probe = crate::pull::pull_lock(&lock_dir);
                assert!(probe.is_ok(), "the prompt held the lock");
                drop(probe);
                let root = Root::open(&cli, &profile()).unwrap();
                root.write(
                    "entities.json",
                    &json!({"schema": "tax-entities/v1", "entities": []}).to_string(),
                )
                .unwrap();
                Ok(())
            };
            let out = index(&cli, &g.gdrv, &profile(), &args, NOW, &lock_dir, &mut ask).unwrap();
            // Before the prompt one document was claimed; the entities now
            // claim none, and the report says what was written.
            assert_eq!(out["unclaimed"], 2, "{out}");
            assert_eq!(out["written"], true);
            let root = Root::open(&h.cli(), &profile()).unwrap();
            let written: Value =
                serde_json::from_str(&root.read(layout::DOCS_INDEX_FILE).unwrap().unwrap())
                    .unwrap();
            assert_eq!(out["generated_at"], written["generated_at"]);
            assert_eq!(out["count"], written["count"]);
            let fresh = status(&h.cli(), &profile(), NOW).unwrap();
            assert_eq!(
                fresh["stale_reason"],
                Value::Null,
                "the index is attributed with the entities as written"
            );
        }

        #[test]
        fn entities_that_do_not_read_stop_the_index() {
            let (h, g) = setup(Some(json!({"tax_docs": ADDRESS})));
            let root = Root::open(&h.cli(), &profile()).unwrap();
            root.write("entities.json", "{ torn").unwrap();
            let err = run(&h, &g, false).unwrap_err();
            assert!(err.to_string().contains("nothing was written"), "{err}");
            assert!(g.calls().is_empty(), "the tree is not listed");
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
