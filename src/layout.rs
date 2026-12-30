//! Where things live in a data root, and which files of the predecessor's
//! tree are state (copied) and which are documents (indexed, never copied).
//!
//! The predecessor kept its JSON state in the same `Tax Docs` folder as the
//! documents (tax-engine's `store.rs` has the layout). Under decision D1 the
//! new data root holds the state only; the documents stay where they are and
//! the docs index links to them.

use crate::gdrv::Item;

/// The data root's settings for the collector, the owner's policy.
pub const SETTINGS_FILE: &str = "collector.json";
pub const SETTINGS_SCHEMA: &str = "tax-collector-settings/v1";
/// The document index.
pub const DOCS_INDEX_FILE: &str = "docs-index.json";
pub const DOCS_INDEX_SCHEMA: &str = "tax-docs-index/v1";
/// The last migration's summary.
pub const MIGRATION_FILE: &str = "migration.json";
pub const MIGRATION_SCHEMA: &str = "tax-migration/v1";
/// Each pull's outcome, which the portal shows.
pub const STATUS_FILE: &str = "collector-status.json";

/// Files taxc writes at the top of the data root itself. One of these names
/// in the predecessor's tree is not copied over taxc's own.
pub const OWN_FILES: &[&str] = &[SETTINGS_FILE, DOCS_INDEX_FILE, MIGRATION_FILE, STATUS_FILE];

/// What the migration does with one item of the predecessor's tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// JSON or notes the portal and the engine read: copied.
    State,
    /// A document: listed in the docs index with its Drive link.
    Document,
    /// Neither, with the reason.
    Skip(&'static str),
}

/// A tax-year folder's name: four digits.
pub fn year_of(part: &str) -> Option<u16> {
    (part.len() == 4 && part.chars().all(|c| c.is_ascii_digit()))
        .then(|| part.parse().ok())
        .flatten()
}

/// Sort one item of the predecessor's tree.
pub fn classify(item: &Item) -> Kind {
    if item.kind == "folder" {
        return Kind::Skip("a folder");
    }
    if item.kind == "document" {
        return Kind::Document;
    }
    let path = item.path.as_str();
    let mut parts = path.splitn(2, '/');
    let top = parts.next().unwrap_or_default();
    let rest = parts.next();
    let text_state = path.ends_with(".json") || path.ends_with(".md");
    match (top, rest) {
        ("README.md", None) => Kind::Skip("the predecessor's marker"),
        (name, None) if OWN_FILES.contains(&name) => Kind::Skip("a name taxc writes itself"),
        (year, Some(rest)) if year_of(year).is_some() => {
            if rest == "notes.md" {
                Kind::State
            } else {
                Kind::Document
            }
        }
        ("inbox", Some(_)) => Kind::Document,
        ("exports", Some(rest)) => {
            if rest.starts_with("estimates/") && path.ends_with(".json") {
                Kind::State
            } else {
                Kind::Skip("a report the predecessor generated")
            }
        }
        _ if text_state => Kind::State,
        _ => Kind::Document,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(path: &str, kind: &str) -> Item {
        Item {
            path: path.into(),
            kind: kind.into(),
            id: "x".into(),
            parent: None,
            size: None,
            modified: None,
            md5: None,
        }
    }

    #[test]
    fn state_is_copied_and_documents_are_indexed() {
        for (path, want) in [
            ("entities.json", Kind::State),
            ("facts.json", Kind::State),
            ("checklist.json", Kind::State),
            ("estimates/2026-scenario.json", Kind::State),
            (
                "estimates/2026-scenario.backup-2026-10-01.json",
                Kind::State,
            ),
            ("positions/2026-12-01/example.json", Kind::State),
            ("trades/2026/example.json", Kind::State),
            ("market/properties.json", Kind::State),
            ("replaced/trades/2025/example.json", Kind::State),
            (
                "exports/estimates/2026/2026-12-01T120000Z.json",
                Kind::State,
            ),
            ("2026/notes.md", Kind::State),
            ("2026/Employment/2026_W-2_Example.pdf", Kind::Document),
            ("2026/Filing Notes/playbook.md", Kind::Document),
            ("2026/Example/statement.json", Kind::Document),
            ("inbox/scan.pdf", Kind::Document),
            ("loose.pdf", Kind::Document),
            ("README.md", Kind::Skip("the predecessor's marker")),
            ("docs-index.json", Kind::Skip("a name taxc writes itself")),
            ("collector.json", Kind::Skip("a name taxc writes itself")),
            (
                "exports/8949-2025.csv",
                Kind::Skip("a report the predecessor generated"),
            ),
        ] {
            assert_eq!(classify(&item(path, "file")), want, "{path}");
        }
        assert_eq!(classify(&item("2026/Sheet", "document")), Kind::Document);
        assert_eq!(
            classify(&item("estimates", "folder")),
            Kind::Skip("a folder")
        );
    }

    #[test]
    fn a_year_is_four_digits() {
        assert_eq!(year_of("2026"), Some(2026));
        assert_eq!(year_of("026"), None);
        assert_eq!(year_of("20x6"), None);
        assert_eq!(year_of("inbox"), None);
    }
}
