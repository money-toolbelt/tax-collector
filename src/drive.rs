//! taxc's own Google Drive sign-in, through pk-cli-drive.
//!
//! The OAuth client is the Desktop client of the Cloud project the portal's
//! Web client also belongs to, so under `drive.file` the portal sees what
//! taxc makes. The client and the tokens are sealed in taxc's vault
//! (`~/.config/taxc/vault/`), whose key is one Keychain item
//! (`piekstra.taxc`). None of them is ever printed, put in argv or written
//! in the clear.

use pk_cli_core::CliError;
use pk_cli_drive::google::{DriveCli, Scope};

/// The binary name: the vault, the config folder and the Keychain item are
/// named after it.
pub const BIN: &str = "taxc";

/// How the Drive commands are mounted, for the remedies they print.
pub const DRIVE_COMMAND: &str = "taxc drive";

/// The only scope taxc asks for (decision D1): the files the Cloud
/// project's clients made, and nothing else in the owner's Drive.
pub const SCOPES: &[Scope] = &[Scope::File];

/// The Drive commands and stores, signed in with `drive.file` only.
pub fn cli() -> Result<DriveCli, CliError> {
    Ok(DriveCli::new(BIN, env!("CARGO_PKG_VERSION"), DRIVE_COMMAND)?.default_scopes(SCOPES))
}

#[cfg(test)]
pub mod test_support {
    //! A `DriveCli` over the fake Drive server and an in-memory key, so a
    //! test signs in and writes without the Keychain or the network.

    use std::sync::Arc;

    use pk_cli_auth::vault::{MemoryKeys, Vault};
    use pk_cli_drive::google::fake::FakeDrive;
    use pk_cli_drive::google::{DriveCli, DriveCommand, LoginArgs, ProfileStore, Retry};

    use super::{BIN, DRIVE_COMMAND, SCOPES};

    pub const PROFILE: &str = "household";

    /// The fake's synthetic Desktop client JSON.
    pub fn client_json() -> &'static str {
        pk_cli_drive::google::fake::CLIENT_JSON
    }

    pub struct Harness {
        pub fake: FakeDrive,
        pub tmp: tempfile::TempDir,
        keys: Arc<MemoryKeys>,
    }

    impl Harness {
        pub fn new() -> Harness {
            Harness {
                fake: FakeDrive::start(),
                tmp: tempfile::tempdir().unwrap(),
                keys: Arc::new(MemoryKeys::default()),
            }
        }

        pub fn cli(&self) -> DriveCli {
            DriveCli::new(BIN, "0.0.0", DRIVE_COMMAND)
                .unwrap()
                .with_vault(Vault::new(
                    Arc::clone(&self.keys),
                    self.tmp.path().join("vault"),
                ))
                .with_profiles(ProfileStore::at(self.tmp.path().join("drive.json")))
                .with_lock(self.tmp.path().join("refresh.lock"))
                .with_endpoints(self.fake.endpoints())
                .with_retry(Retry::IMMEDIATE)
                .default_scopes(SCOPES)
                // The "browser" follows the fake's approval to the loopback
                // listener from another thread: login waits on it.
                .with_browser(|url| {
                    let url = url.to_string();
                    std::thread::spawn(move || {
                        let _ = reqwest::blocking::get(url);
                    });
                    true
                })
        }

        /// Sign `PROFILE` in through the fake, from the client JSON on disk.
        pub fn signed_in(&self) {
            let client = self.tmp.path().join("client.json");
            std::fs::write(&client, client_json()).unwrap();
            self.cli()
                .run(
                    &DriveCommand::Login(LoginArgs {
                        client_file: Some(client),
                        wait: 1,
                        ..LoginArgs::default()
                    }),
                    Some(PROFILE),
                    true,
                    false,
                )
                .expect("sign-in against the fake");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{Harness, PROFILE};
    use pk_cli_config::profile::ProfileName;
    use pk_cli_drive::google::{ClientCommand, DriveCommand, StatusArgs};

    fn name() -> ProfileName {
        ProfileName::parse(PROFILE).unwrap()
    }

    #[test]
    fn a_sign_in_asks_for_drive_file_only_and_stores_the_profile() {
        let h = Harness::new();
        h.signed_in();
        let record = h
            .cli()
            .profiles()
            .get(&name())
            .unwrap()
            .expect("the profile is recorded");
        assert_eq!(
            record.scopes,
            vec!["https://www.googleapis.com/auth/drive.file".to_string()]
        );
        h.cli()
            .run(
                &DriveCommand::Status(StatusArgs { local: true }),
                Some(PROFILE),
                true,
                false,
            )
            .unwrap();
    }

    #[test]
    fn a_client_imported_from_a_file_is_kept_for_the_profile() {
        let h = Harness::new();
        let client = h.tmp.path().join("client.json");
        std::fs::write(&client, super::test_support::client_json()).unwrap();
        h.cli()
            .run(
                &DriveCommand::Client(ClientCommand::Import {
                    file: Some(client),
                    stdin: false,
                    from_profile: None,
                    from_cli: None,
                    cli_profile: None,
                    overwrite: false,
                }),
                Some(PROFILE),
                true,
                false,
            )
            .unwrap();
        assert!(h.cli().profiles().get(&name()).unwrap().is_some());
    }

    #[test]
    fn a_web_clients_json_is_refused_and_nothing_is_stored() {
        let h = Harness::new();
        let secret = format!("GOCSPX-{}", "w".repeat(20));
        let web = serde_json::json!({"web": {
            "client_id": "example.apps.googleusercontent.com",
            "client_secret": secret,
        }});
        let client = h.tmp.path().join("web.json");
        std::fs::write(&client, web.to_string()).unwrap();
        let err = h
            .cli()
            .run(
                &DriveCommand::Client(ClientCommand::Import {
                    file: Some(client),
                    stdin: false,
                    from_profile: None,
                    from_cli: None,
                    cli_profile: None,
                    overwrite: false,
                }),
                Some(PROFILE),
                true,
                false,
            )
            .unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(
            !err.to_string().contains(&secret),
            "the secret is in the error"
        );
        assert!(h.cli().profiles().get(&name()).unwrap().is_none());
        let vault = h.tmp.path().join("vault");
        let sealed = std::fs::read_dir(&vault).map(|d| d.count()).unwrap_or(0);
        assert_eq!(sealed, 0, "something was sealed in the vault");
    }

    #[test]
    fn drive_commands_need_a_profile() {
        let h = Harness::new();
        let err = h
            .cli()
            .run(
                &DriveCommand::Status(StatusArgs { local: true }),
                None,
                true,
                false,
            )
            .unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
    }
}
