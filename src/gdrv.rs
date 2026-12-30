//! Reading the predecessor's data root and the Tax Docs tree through `gdrv`,
//! the family Drive CLI, with its own sign-in on the Mac.
//!
//! taxc's sign-in has `drive.file`, which cannot see folders the app did not
//! make (plan §4), so a read of anything else goes through `gdrv … --json`.
//! taxc never holds gdrv's credential, and runs only gdrv's read commands:
//! [`READ_COMMANDS`] is the whole list, checked before every spawn, so no
//! code path here can write, move or trash anything there.
//!
//! gdrv's exit codes carry the cause: 3 is its sign-in or its Keychain
//! dialog, and is never retried (each run would raise another dialog);
//! 4 is not found; 5 is Google down.

use std::path::PathBuf;
use std::time::Duration;

use pk_cli_core::CliError;
use serde::Deserialize;

use crate::process;

/// The only gdrv commands taxc runs.
pub const READ_COMMANDS: &[&str] = &["ls", "cat", "stat", "--version"];

/// A listing of a whole tree can take a while on a large Drive.
const LIST_TIMEOUT: Duration = Duration::from_secs(600);
/// One file. gdrv itself waits up to 60 s for a Keychain dialog first.
const CAT_TIMEOUT: Duration = Duration::from_secs(180);

/// A folder in someone's Drive as gdrv addresses it:
/// `gdrive:<profile>/<folder id>[/<path>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    pub profile: String,
    pub folder: String,
    pub path: String,
}

impl Address {
    pub fn parse(text: &str) -> Result<Address, CliError> {
        let bad = || {
            CliError::Usage(format!(
                "`{text}` is not a gdrv folder address: gdrive:<profile>/<folder id>[/<path>]"
            ))
        };
        let rest = text.strip_prefix("gdrive:").ok_or_else(bad)?;
        let (profile, rest) = rest.split_once('/').ok_or_else(bad)?;
        let (folder, path) = rest.split_once('/').unwrap_or((rest, ""));
        let plain = |s: &str| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        };
        if !plain(profile) || !plain(folder) {
            return Err(bad());
        }
        Ok(Address {
            profile: profile.into(),
            folder: folder.into(),
            path: path.trim_matches('/').into(),
        })
    }

    /// One item by its own Drive id, in the same profile.
    pub fn item(&self, id: &str) -> String {
        format!("gdrive:{}/{id}", self.profile)
    }
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "gdrive:{}/{}", self.profile, self.folder)?;
        if !self.path.is_empty() {
            write!(f, "/{}", self.path)?;
        }
        Ok(())
    }
}

/// One item of `gdrv ls -R --json` (`drive-entry-list/v1`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Item {
    /// Its path under the listed folder.
    pub path: String,
    /// `file`, `folder` or `document` (one of Google's own: Docs, Sheets).
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    /// RFC 3339.
    #[serde(default)]
    pub modified: Option<String>,
    #[serde(default)]
    pub md5: Option<String>,
}

/// The listing schema taxc reads.
const LISTING_SCHEMA: &str = "drive-entry-list/v1";

#[derive(Deserialize)]
struct Listing {
    #[serde(default)]
    schema: String,
    /// `whole` lists every item, Google's own documents included; `bytes`
    /// leaves those out.
    #[serde(default)]
    listing: String,
    items: Vec<Item>,
}

#[derive(Deserialize)]
struct FileDoc {
    encoding: String,
    content: String,
    #[serde(default)]
    md5: Option<String>,
}

/// One file's text, and the md5 Drive gave for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    pub content: String,
    pub md5: Option<String>,
}

/// The gdrv binary taxc runs.
#[derive(Debug, Clone)]
pub struct Gdrv {
    bin: PathBuf,
}

impl Gdrv {
    /// gdrv on `PATH`, or exit 2 naming where to get it.
    pub fn locate() -> Result<Gdrv, CliError> {
        process::locate("gdrv")
            .map(|bin| Gdrv { bin })
            .ok_or_else(|| {
                CliError::Usage("gdrv is not on PATH".into()).with_remedy(
                    "install the family Drive CLI (piekstra/drive-cli) and sign it in with \
                     `gdrv login --profile <NAME>`",
                )
            })
    }

    #[cfg(test)]
    pub fn at(bin: PathBuf) -> Gdrv {
        Gdrv { bin }
    }

    /// Every file and document below `address` (`ls -R`), by path.
    pub fn list_tree(&self, address: &Address) -> Result<Vec<Item>, CliError> {
        let addr = address.to_string();
        let out = self.run(&["--json", "ls", "-R", &addr], LIST_TIMEOUT)?;
        let listing: Listing = serde_json::from_slice(&out).map_err(|e| {
            CliError::Other(format!("`gdrv ls -R {addr}` did not answer a listing: {e}"))
        })?;
        if listing.schema != LISTING_SCHEMA || listing.listing != "whole" {
            return Err(CliError::Other(format!(
                "`gdrv ls -R {addr}` answered `{}` with listing `{}`, not a whole \
                 `{LISTING_SCHEMA}`; nothing was read further",
                listing.schema, listing.listing
            ))
            .with_remedy("update gdrv, or check that this taxc reads its version"));
        }
        Ok(listing.items)
    }

    /// One file's text, by its own id. A file that is not UTF-8 text is
    /// exit 1: taxc copies state, never a document's bytes.
    pub fn cat(&self, address: &Address, id: &str) -> Result<Text, CliError> {
        let addr = address.item(id);
        let out = self.run(&["--json", "cat", &addr], CAT_TIMEOUT)?;
        let doc: FileDoc = serde_json::from_slice(&out).map_err(|e| {
            CliError::Other(format!("`gdrv cat {addr}` did not answer a file: {e}"))
        })?;
        if doc.encoding != "utf-8" {
            return Err(CliError::Other(format!(
                "`{addr}` is not text (gdrv read it as {})",
                doc.encoding
            )));
        }
        Ok(Text {
            content: doc.content,
            md5: doc.md5,
        })
    }

    fn run(&self, args: &[&str], timeout: Duration) -> Result<Vec<u8>, CliError> {
        let command = args
            .iter()
            .find(|a| !a.starts_with("--json"))
            .copied()
            .unwrap_or_default();
        if !READ_COMMANDS.contains(&command) {
            return Err(CliError::Other(format!(
                "taxc runs only gdrv's read commands, not `{command}`"
            )));
        }
        let shown = format!("gdrv {}", args.join(" "));
        let ran = process::run(&self.bin, args, None, timeout)
            .map_err(|e| CliError::Other(format!("`{shown}` could not start: {e}")))?;
        if ran.timed_out {
            return Err(CliError::Upstream(format!(
                "`{shown}` did not finish in {} s and was stopped",
                timeout.as_secs()
            )));
        }
        if ran.cut_off {
            return Err(CliError::Upstream(format!(
                "`{shown}` ended, but something it started kept its output open, and was \
                 stopped; its answer may be short, so it is not used"
            )));
        }
        match ran.code {
            Some(0) => Ok(ran.stdout),
            code => Err(failure(&shown, code, &ran.stdout, &ran.stderr)),
        }
    }
}

/// gdrv's error document: `{"error": {"code", "message", "reason", "remedy"}}`.
fn failure(shown: &str, code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> CliError {
    let doc: Option<serde_json::Value> = serde_json::from_slice(stdout).ok();
    let field = |k: &str| {
        doc.as_ref()
            .and_then(|d| d["error"][k].as_str())
            .map(str::to_string)
    };
    let message = field("message").unwrap_or_else(|| {
        let text = String::from_utf8_lossy(stderr);
        text.lines().last().unwrap_or("no message").to_string()
    });
    let text = format!("`{shown}`: {message}");
    let err = match code {
        Some(2) => CliError::Usage(text),
        Some(3) => CliError::Auth(text),
        Some(4) => CliError::NotFound(text),
        Some(5) => CliError::Upstream(text),
        Some(n) => CliError::Other(format!("{text} (exit {n})")),
        None => CliError::Other(format!("{text} (stopped by a signal)")),
    };
    match (code, field("remedy")) {
        // A sign-in or a Keychain dialog: never run it again by itself.
        (Some(3), remedy) => err.with_remedy(format!(
            "{}; do not run it again at once, since each run raises another Keychain dialog",
            remedy.unwrap_or_else(|| {
                "sign gdrv in, or answer its Keychain dialog with Always Allow".into()
            })
        )),
        (_, Some(remedy)) => err.with_remedy(remedy),
        (_, None) => err,
    }
}

#[cfg(test)]
pub mod test_support {
    //! A stand-in `gdrv`: a shell script answering `ls -R` and `cat` from
    //! files a test writes, and logging every call.

    use serde_json::json;

    use super::Gdrv;
    use crate::process::test_support::script;

    pub struct FakeGdrv {
        pub dir: tempfile::TempDir,
        pub gdrv: Gdrv,
        items: std::cell::RefCell<Vec<serde_json::Value>>,
    }

    pub const ADDRESS: &str = "gdrive:owner/folderSource1";

    const BODY: &str = r#"
d="$FAKE_GDRV_DIR"
echo "$*" >> "$d/calls.log"
if [ -f "$d/leak" ]; then sleep 30 & fi
if [ -f "$d/fail" ]; then cat "$d/fail.json"; exit "$(cat "$d/fail")"; fi
cmd=""; addr=""
for a in "$@"; do
  case "$a" in
    --json|-R) ;;
    gdrive:*) addr="$a" ;;
    *) [ -z "$cmd" ] && cmd="$a" ;;
  esac
done
case "$cmd" in
  ls) cat "$d/ls.json" ;;
  cat)
    id="${addr##*/}"
    if [ -f "$d/files/$id" ]; then cat "$d/files/$id"; else
      echo '{"error":{"code":"not_found","message":"no such file"}}'; exit 4; fi ;;
  --version) echo "gdrv 0.5.0" ;;
  *) echo '{"error":{"code":"usage","message":"unknown"}}'; exit 2 ;;
esac
"#;

    impl FakeGdrv {
        pub fn new() -> FakeGdrv {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("files")).unwrap();
            let body = BODY.replace("$FAKE_GDRV_DIR", &dir.path().display().to_string());
            let bin = script(dir.path(), "gdrv", &body);
            let fake = FakeGdrv {
                gdrv: Gdrv::at(bin),
                dir,
                items: Default::default(),
            };
            fake.save();
            fake
        }

        fn save(&self) {
            let listing = std::fs::read_to_string(self.dir.path().join("listing"))
                .unwrap_or_else(|_| "whole".into());
            let doc = json!({
                "schema": "drive-entry-list/v1",
                "location": ADDRESS,
                "recursive": true,
                "listing": listing,
                "items": *self.items.borrow(),
            });
            std::fs::write(self.dir.path().join("ls.json"), doc.to_string()).unwrap();
        }

        /// A file at `path` with `content`; its id.
        pub fn file(&self, path: &str, content: &str) -> String {
            let id = format!("src{}", self.items.borrow().len() + 1);
            let md5 = format!("{:x}", md5_of(content.as_bytes()));
            self.items.borrow_mut().push(json!({
                "path": path, "type": "file", "id": id, "parent": "folderSource1",
                "size": content.len(), "modified": "2026-11-02T10:00:00Z", "md5": md5,
            }));
            let doc = json!({
                "schema": "drive-file/v1", "location": format!("{ADDRESS}/{path}"),
                "size": content.len(), "encoding": "utf-8", "content": content, "md5": md5,
            });
            std::fs::write(self.dir.path().join("files").join(&id), doc.to_string()).unwrap();
            self.save();
            id
        }

        /// A file with bytes taxc never reads (a PDF); its id.
        pub fn document(&self, path: &str, size: u64) -> String {
            let id = format!("src{}", self.items.borrow().len() + 1);
            self.items.borrow_mut().push(json!({
                "path": path, "type": "file", "id": id, "parent": "folderSource1",
                "size": size, "modified": "2026-03-01T09:30:00Z",
                "md5": "0123456789abcdef0123456789abcdef",
            }));
            self.save();
            id
        }

        /// One of Google's own documents (no bytes, no md5); its id.
        pub fn google_doc(&self, path: &str) -> String {
            let id = format!("src{}", self.items.borrow().len() + 1);
            self.items.borrow_mut().push(json!({
                "path": path, "type": "document", "id": id, "parent": "folderSource1",
                "modified": "2026-03-01T09:30:00Z",
            }));
            self.save();
            id
        }

        /// The file `id` is listed but no longer served: `cat` answers exit 4.
        pub fn unserve(&self, id: &str) {
            std::fs::remove_file(self.dir.path().join("files").join(id)).unwrap();
        }

        /// Each later call leaves something running that holds its output.
        pub fn leak(&self) {
            std::fs::write(self.dir.path().join("leak"), "").unwrap();
        }

        /// A listing in another mode than `whole`.
        pub fn listing_mode(&self, mode: &str) {
            std::fs::write(self.dir.path().join("listing"), mode).unwrap();
            self.save();
        }

        /// Have `cat` of `id` answer `content` (and `md5`, `encoding`)
        /// instead of what the listing says it holds.
        pub fn serve(&self, id: &str, content: &str, md5: Option<&str>, encoding: &str) {
            let mut doc = json!({
                "schema": "drive-file/v1", "location": format!("{ADDRESS}/{id}"),
                "size": content.len(), "encoding": encoding, "content": content,
            });
            if let Some(m) = md5 {
                doc["md5"] = json!(m);
            }
            std::fs::write(self.dir.path().join("files").join(id), doc.to_string()).unwrap();
        }

        /// Change a listed item's field.
        pub fn set(&self, id: &str, field: &str, value: serde_json::Value) {
            for item in self.items.borrow_mut().iter_mut() {
                if item["id"] == id {
                    item[field] = value.clone();
                }
            }
            self.save();
        }

        /// Every later call fails with `code` and this error document.
        pub fn fail(&self, code: i32, reason: &str) {
            std::fs::write(
                self.dir.path().join("fail.json"),
                json!({"error": {"code": "x", "message": format!("fake {reason}"),
                    "reason": reason, "remedy": "fake remedy"}})
                .to_string(),
            )
            .unwrap();
            std::fs::write(self.dir.path().join("fail"), code.to_string()).unwrap();
        }

        /// Every command line gdrv was run with.
        pub fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("calls.log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    /// The md5 of `bytes`, as Drive and gdrv print it.
    pub fn md5_of(bytes: &[u8]) -> md5::Digest {
        md5::compute(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{FakeGdrv, ADDRESS};
    use super::*;

    #[test]
    fn addresses_parse_and_print() {
        let a = Address::parse("gdrive:owner/abcDEF_123-x/Tax Docs/2025").unwrap();
        assert_eq!(a.profile, "owner");
        assert_eq!(a.folder, "abcDEF_123-x");
        assert_eq!(a.path, "Tax Docs/2025");
        assert_eq!(a.to_string(), "gdrive:owner/abcDEF_123-x/Tax Docs/2025");
        assert_eq!(a.item("f1"), "gdrive:owner/f1");
        for bad in [
            "owner/abc",
            "gdrive:owner",
            "gdrive:/abc",
            "gdrive:o w/abc",
            "gdrive:o/a;b",
        ] {
            assert_eq!(Address::parse(bad).unwrap_err().exit_code(), 2, "{bad}");
        }
    }

    #[test]
    fn a_tree_is_listed_and_a_file_read_by_its_id() {
        let fake = FakeGdrv::new();
        let id = fake.file("entities.json", "{\"schema\":\"tax-entities/v1\"}\n");
        fake.document("2025/W-2.pdf", 640);
        let addr = Address::parse(ADDRESS).unwrap();
        let items = fake.gdrv.list_tree(&addr).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].path, "entities.json");
        assert_eq!(items[1].kind, "file");
        let text = fake.gdrv.cat(&addr, &id).unwrap();
        assert!(text.content.starts_with("{\"schema\""));
        assert_eq!(
            fake.calls(),
            vec![
                format!("--json ls -R {ADDRESS}"),
                format!("--json cat gdrive:owner/{id}")
            ]
        );
    }

    #[test]
    fn gdrvs_exit_codes_carry_through_and_a_sign_in_is_never_retried() {
        let fake = FakeGdrv::new();
        let addr = Address::parse(ADDRESS).unwrap();
        fake.fail(3, "key_not_read");
        let err = fake.gdrv.list_tree(&addr).unwrap_err();
        assert_eq!(err.exit_code(), 3);
        assert!(err
            .remedy()
            .unwrap_or_default()
            .contains("do not run it again"));
        assert_eq!(fake.calls().len(), 1, "a sign-in failure was retried");
        for (code, want) in [(4, 4), (5, 5), (2, 2), (7, 1)] {
            fake.fail(code, "x");
            assert_eq!(fake.gdrv.list_tree(&addr).unwrap_err().exit_code(), want);
        }
    }

    #[test]
    fn only_read_commands_are_ever_run() {
        let fake = FakeGdrv::new();
        for write in [
            vec!["--json", "cp", "a", "b"],
            vec!["rm", "--force", "x"],
            vec!["mv", "a", "b"],
            vec!["mkdir", "x"],
        ] {
            let err = fake.gdrv.run(&write, CAT_TIMEOUT).unwrap_err();
            assert_eq!(err.exit_code(), 1);
        }
        assert!(fake.calls().is_empty(), "a write command reached gdrv");
    }

    #[test]
    fn an_answer_whose_output_was_held_open_is_not_used() {
        let fake = test_support::FakeGdrv::new();
        fake.file("entities.json", "{}");
        fake.leak();
        let address = Address::parse(test_support::ADDRESS).unwrap();
        let err = fake.gdrv.list_tree(&address).unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
        assert!(err.to_string().contains("may be short"), "{err}");
    }
}
