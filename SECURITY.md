# Security

## What taxc holds

- **taxc's Google sign-in**: the Cloud project's Desktop OAuth client and the
  token set, sealed in `~/.config/taxc/vault/`. The vault's key is one Keychain
  item, `piekstra.taxc`. `~/.config/taxc/drive.json` names each profile's
  Google account and scopes, and holds nothing secret.
- **Scope**: `drive.file` only. taxc sees the files its Cloud project's
  clients made, and nothing else in the Drive.
- taxc never prints a token or a client secret, never takes one from argv,
  and never writes one in the clear or to a log. `drive client import` reads
  the client JSON from stdin (preferred), a file the owner names (`--file`,
  which stays on disk until the owner deletes it), or another vault
  (`--from-profile`, `--from-cli`).
- No credential of any kind is a GitHub Actions secret of this repository.

## What this repository holds

Code, documentation and invented fixtures. No account numbers, balances,
holdings, personal figures, or any household's list of providers or profiles.

## Reporting

Report a vulnerability privately through GitHub's security advisories for this
repository.
