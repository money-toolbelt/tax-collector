//! The data root: the one folder in the owner's Drive that holds a
//! household's tax state, made by taxc under `drive.file`.
//!
//! taxc and the portal find it the same way (tax-portal docs/data-root.md):
//! the folder carrying the public property `taxWorkspace=root`, wherever it
//! is and whatever it is called. None means nothing is migrated yet. Two are
//! refused, never picked between: a household has exactly one.

use pk_cli_config::profile::ProfileName;
use pk_cli_core::{CliError, Reason};
use pk_cli_drive::google::{Drive, DriveCli, DriveSpec, Mark, MarkedFolder};
use pk_cli_drive::{FileEntry, RemoteRead, RemoteStore};

/// The mark's key and value, as the portal's query names them.
pub const MARK_KEY: &str = "taxWorkspace";
pub const MARK_VALUE: &str = "root";
/// The name a new data root gets. The owner may rename it.
pub const NEW_ROOT_NAME: &str = "Tax workspace";

/// More than one folder carries the mark.
pub const SEVERAL_ROOTS: Reason = Reason::Provider("several_data_roots");
/// No folder carries it.
pub const NO_ROOT: Reason = Reason::Provider("no_data_root");

pub fn mark() -> Mark {
    Mark::new(MARK_KEY, MARK_VALUE).expect("the data root's mark is plain")
}

/// What the mark finds.
pub enum Found {
    None,
    One(MarkedFolder),
}

/// The data root this profile's sign-in sees, if any. Two or more is exit 1
/// (`several_data_roots`), naming each by id.
pub fn find(cli: &DriveCli, profile: &ProfileName) -> Result<Found, CliError> {
    let mut found = cli.marked_folders(profile, &mark())?;
    match found.len() {
        0 => Ok(Found::None),
        1 => Ok(Found::One(found.pop().expect("one"))),
        n => Err(CliError::Other(format!(
            "{n} folders in Drive profile `{profile}` are marked as the tax data root (ids {}); \
             nothing was read or written",
            found
                .iter()
                .map(|f| f.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .because(SEVERAL_ROOTS)
        .with_remedy(
            "keep one: move the others to the Drive trash, or remove their `taxWorkspace` \
             property; `taxc root --profile <NAME>` then names the one left",
        )),
    }
}

/// The data root, opened for reading and writing.
pub struct Root {
    pub folder: MarkedFolder,
    drive: Drive,
}

impl Root {
    /// The one data root, or exit 4 (`no_data_root`) naming `taxc migrate`.
    pub fn open(cli: &DriveCli, profile: &ProfileName) -> Result<Root, CliError> {
        match find(cli, profile)? {
            Found::One(folder) => Root::at(cli, profile, folder),
            Found::None => Err(CliError::NotFound(format!(
                "Drive profile `{profile}` sees no tax data root"
            ))
            .because(NO_ROOT)
            .with_remedy(format!(
                "make it with `taxc migrate --profile {profile} --from <gdrv address>`"
            ))),
        }
    }

    /// The data root, made when there is none. `made` says which.
    ///
    /// Two taxc runs on this Mac making it at once would make two: the look
    /// and the make hold a lock file beside taxc's config. Once made, the
    /// mark is looked for again, and a second root (one made elsewhere at
    /// the same moment) stops the run before anything is written to either.
    pub fn open_or_make(
        cli: &DriveCli,
        profile: &ProfileName,
        lock_dir: &std::path::Path,
    ) -> Result<(Root, bool), CliError> {
        let _lock = make_lock(lock_dir)?;
        match find(cli, profile)? {
            Found::One(folder) => Ok((Root::at(cli, profile, folder)?, false)),
            Found::None => {
                let made = cli.make_marked_folder(profile, NEW_ROOT_NAME, &mark())?;
                match find(cli, profile)? {
                    Found::One(folder) if folder.id == made.id => {
                        Ok((Root::at(cli, profile, folder)?, true))
                    }
                    // Drive's search has not caught up with the new folder.
                    Found::None => Ok((Root::at(cli, profile, made)?, true)),
                    Found::One(other) => Err(CliError::Other(format!(
                        "a data root (id {}) was made while this run made another (id {}); \
                         nothing was written",
                        other.id, made.id
                    ))
                    .because(SEVERAL_ROOTS)
                    .with_remedy("move the empty one to the Drive trash, then run it again")),
                }
            }
        }
    }

    /// The data root at a folder [`find`] gave.
    pub fn at(
        cli: &DriveCli,
        profile: &ProfileName,
        folder: MarkedFolder,
    ) -> Result<Root, CliError> {
        let spec = DriveSpec::new(profile.clone(), folder.id.clone())?;
        Ok(Root {
            drive: cli.drive(&spec)?,
            folder,
        })
    }

    /// A file's text; `None` when there is none.
    pub fn read(&self, rel: &str) -> Result<Option<String>, CliError> {
        self.drive.cat(rel)
    }

    /// Every file under `rel` (`""` for all), with size, time and md5.
    pub fn list(&self, rel: &str) -> Result<Vec<FileEntry>, CliError> {
        self.drive.list_entries(rel)
    }

    /// Write one file, replacing the one at its path in place.
    pub fn write(&self, rel: &str, content: &str) -> Result<(), CliError> {
        self.drive.write(rel, content)
    }

    /// Write many files, folders made as needed. A file whose md5 already
    /// matches is not sent; the count is of those sent.
    pub fn write_many(&self, files: &[(&str, &[u8])]) -> Result<usize, CliError> {
        self.drive.write_many(files)
    }
}

/// Where the lock lives: taxc's config directory.
pub fn lock_dir() -> Result<std::path::PathBuf, CliError> {
    let config = pk_cli_config::ConfigStore::new(crate::drive::BIN).path()?;
    config
        .parent()
        .map(std::path::Path::to_path_buf)
        .ok_or_else(|| CliError::Other("taxc's config path has no directory".into()))
}

/// The lock held while a data root is looked for and made.
fn make_lock(dir: &std::path::Path) -> Result<std::fs::File, CliError> {
    std::fs::create_dir_all(dir).map_err(|e| CliError::Other(format!("{}: {e}", dir.display())))?;
    let path = dir.join("data-root.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| CliError::Other(format!("{}: {e}", path.display())))?;
    file.lock()
        .map_err(|e| CliError::Other(format!("locking {}: {e}", path.display())))?;
    Ok(file)
}

/// The DTO of `taxc root`, `tax-data-root/v1`.
pub const SCHEMA: &str = "tax-data-root";

/// The data root's id, name and files, each with its size, time and md5.
pub fn show(cli: &DriveCli, profile: &ProfileName) -> Result<serde_json::Value, CliError> {
    let root = Root::open(cli, profile)?;
    let mut files = root.list("")?;
    files.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(serde_json::json!({
        "profile": profile.as_str(),
        "id": root.folder.id,
        "name": root.folder.name,
        "count": files.len(),
        "files": files.iter().map(|f| serde_json::json!({
            "path": f.rel,
            "size": f.size,
            "md5": f.md5,
            "modified": f.modified.map(pk_cli_core::dates::fmt_rfc3339),
        })).collect::<Vec<_>>(),
    }))
}

pub fn render(v: &serde_json::Value) {
    println!(
        "data root `{}` ({}): {} file(s)",
        v["name"].as_str().unwrap_or("?"),
        v["id"].as_str().unwrap_or("?"),
        v["count"]
    );
    for f in v["files"].as_array().into_iter().flatten() {
        println!("  {}", f["path"].as_str().unwrap_or(""));
    }
}

/// Check a path from outside taxc (a listing of another folder) before it is
/// written under the data root: forward slashes, no empty, `.` or `..` part.
pub fn safe_rel(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && rel
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != ".." && !p.contains('\\'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::test_support::{Harness, PROFILE};
    use pk_cli_drive::google::fake::MY_DRIVE;

    fn profile() -> ProfileName {
        ProfileName::parse(PROFILE).unwrap()
    }

    #[test]
    fn the_root_is_made_once_with_the_portals_mark_and_found_again() {
        let h = Harness::new();
        h.signed_in();
        let cli = h.cli();
        assert!(matches!(find(&cli, &profile()).unwrap(), Found::None));
        let err = Root::open(&cli, &profile()).err().unwrap();
        assert_eq!(err.exit_code(), 4);
        assert_eq!(err.reason(), Some(NO_ROOT));

        let (root, made) = Root::open_or_make(&cli, &profile(), h.tmp.path()).unwrap();
        assert!(made);
        assert_eq!(root.folder.name, NEW_ROOT_NAME);
        assert_eq!(root.folder.parents, vec![MY_DRIVE.to_string()]);
        assert_eq!(
            h.fake
                .properties(&root.folder.id)
                .get(MARK_KEY)
                .map(String::as_str),
            Some(MARK_VALUE)
        );
        root.write("estimates/2026-scenario.json", "{}\n").unwrap();

        let (again, made) = Root::open_or_make(&cli, &profile(), h.tmp.path()).unwrap();
        assert!(!made);
        assert_eq!(again.folder.id, root.folder.id);
        assert_eq!(
            again
                .read("estimates/2026-scenario.json")
                .unwrap()
                .as_deref(),
            Some("{}\n")
        );
        let listed = again.list("").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].rel, "estimates/2026-scenario.json");
        assert!(listed[0].md5.is_some());
    }

    #[test]
    fn show_names_the_root_and_its_files() {
        let h = Harness::new();
        h.signed_in();
        let cli = h.cli();
        assert_eq!(show(&cli, &profile()).unwrap_err().exit_code(), 4);
        let (root, _) = Root::open_or_make(&cli, &profile(), h.tmp.path()).unwrap();
        root.write("b.json", "{}").unwrap();
        root.write("a/c.json", "{}").unwrap();
        let v = show(&cli, &profile()).unwrap();
        assert_eq!(v["id"], root.folder.id.as_str());
        assert_eq!(v["count"], 2);
        assert_eq!(v["files"][0]["path"], "a/c.json");
        assert_eq!(v["files"][1]["md5"], "99914b932bd37a50b983c5e7c90ae93b");
    }

    #[test]
    fn two_marked_roots_are_refused_not_picked() {
        let h = Harness::new();
        h.signed_in();
        let cli = h.cli();
        Root::open_or_make(&cli, &profile(), h.tmp.path()).unwrap();
        let second = h.fake.add_folder(MY_DRIVE, "Copy of Tax workspace");
        h.fake.set_property(&second, MARK_KEY, MARK_VALUE);
        let err = Root::open(&cli, &profile()).err().unwrap();
        assert_eq!(err.reason(), Some(SEVERAL_ROOTS));
        assert_eq!(err.exit_code(), 1);
        let err = Root::open_or_make(&cli, &profile(), h.tmp.path())
            .err()
            .unwrap();
        assert_eq!(err.reason(), Some(SEVERAL_ROOTS));
    }

    #[test]
    fn outside_paths_are_checked_before_they_are_written() {
        for ok in [
            "entities.json",
            "estimates/2026-scenario.json",
            "a b/c.json",
        ] {
            assert!(safe_rel(ok), "{ok}");
        }
        for bad in ["", "/x.json", "a//b", "../x", "a/./b", "a/..", "a\\b"] {
            assert!(!safe_rel(bad), "{bad}");
        }
    }

    #[test]
    fn making_the_root_waits_for_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let held = make_lock(dir.path()).unwrap();
        assert!(dir.path().join("data-root.lock").is_file());
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        std::thread::scope(|s| {
            let flag = done.clone();
            let path = dir.path();
            let t = s.spawn(move || {
                let second = make_lock(path);
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                second.is_ok()
            });
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert!(!done.load(std::sync::atomic::Ordering::SeqCst), "it waited");
            drop(held);
            assert!(t.join().unwrap(), "then took the lock");
        });
    }
}
