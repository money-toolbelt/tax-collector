//! The docs index (`docs-index.json`, `tax-docs-index/v1`): each document of
//! the Tax Docs tree with its Drive id and link, so the portal lists them and
//! opens each in Drive under the owner's own session. The app never reads
//! a document's bytes, and the documents are never copied (decision D1).
//!
//! The index says when it was made (`generated_at`) and when it goes stale
//! (`stale_after`, `max_age_hours` later). A reader past `stale_after`
//! treats it as out of date: a document added since is not in it.

use serde_json::{json, Value};

use crate::gdrv::Item;
use crate::layout::{self, Kind};

/// How long an index is current when the settings name no other age.
pub const DEFAULT_MAX_AGE_HOURS: u64 = 7 * 24;

/// The Drive page that opens an item, a file or one of Google's own.
pub fn link(id: &str) -> String {
    format!("https://drive.google.com/open?id={id}")
}

/// One indexed document.
pub fn entry(item: &Item) -> Value {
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
pub fn build(items: &[Item], source_folder: &str, now: i64, max_age_hours: u64) -> Value {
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
        "documents": documents.into_iter().map(entry).collect::<Vec<_>>(),
    })
}

/// The index's age limit from the data root's settings, else the default.
pub fn max_age_hours(settings: Option<&Value>) -> u64 {
    settings
        .and_then(|s| s["docs_index"]["max_age_hours"].as_u64())
        .filter(|h| *h > 0)
        .unwrap_or(DEFAULT_MAX_AGE_HOURS)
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
        let index = build(&items, "folderTaxDocs", 1_767_225_600, 24);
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
}
