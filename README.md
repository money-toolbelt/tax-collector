# tax-collector

`taxc` is the Mac side of a Drive-backed tax workspace. It runs the family's
provider CLIs on a schedule and writes what they answer to the owner's own
Google Drive. [tax-portal](https://github.com/money-toolbelt/tax-portal) reads
it there, in the browser, and computes with
[tax-engine](https://github.com/money-toolbelt/tax-engine).

It runs on the Mac only where a provider needs it: a portal session in the
Keychain, a browser sign-in, or a local document's text. Which providers a
household uses, and how often, lives in its Drive data root, never in this
repository.

Status: being built (phase 2 of the
[plan](https://github.com/money-toolbelt/tax-portal/blob/main/docs/plan.md)).

## Sign-in

taxc has a Google sign-in of its own, with the `drive.file` scope only. Under
that scope it sees the files that its Cloud project's clients made, and
nothing else in the Drive. The portal's Web client is in the same project, so
the portal sees what taxc makes.

```sh
# Once: the Cloud project's Desktop client, piped in from where it is kept.
taxc drive client import --profile <NAME> --stdin < client.json
# Then the owner signs in, in the browser window this opens.
taxc drive login --profile <NAME>
taxc drive status --profile <NAME>
```

Every Drive command that acts on an account needs `--profile <NAME>`; only
`drive profiles list` and `drive profiles remove <NAME>` take none. There is
no default profile and no environment variable for one. A profile is one
Google account.

`client import` takes the client JSON from stdin (preferred), from a file
(`--file`), or from another profile or family CLI that holds it
(`--from-profile`, `--from-cli`). A file you pass stays on disk: delete it
once the import succeeds. The client and the tokens are sealed in taxc's vault
(`~/.config/taxc/vault/`), whose key is one Keychain item (`piekstra.taxc`).
taxc never prints them, never takes them from argv, and never writes them in
the clear. Each newly built taxc asks the
Keychain once: answer **Always Allow**. A run with no terminal waits 60 seconds
for that dialog (`TAXC_KEYCHAIN_WAIT`), then exits 3 with reason
`key_not_read`. Do not run it again at once: every run raises another dialog.

## Output and exit codes

Every command prints one JSON document with `--json`, tagged
`"schema": "<name>/v1"`. An error under `--json` is
`{"error": {"code", "message", "reason", "remedy"}}`.

| Exit | Meaning |
|---|---|
| 0 | Done |
| 1 | Another failure |
| 2 | Usage: a bad argument, or no `--profile` |
| 3 | Sign-in needed, or the Keychain did not give the key |
| 4 | Not found, or not published yet |
| 5 | Google or a provider is down |
| 6 | A confirmation is needed and nobody can answer |

## Development

```sh
make verify        # fmt, clippy, tests, smoke
make install       # signed, so the Keychain grant holds for the build
taxc info --json
```

The tests run offline against a fake Drive server on 127.0.0.1 and an
in-memory key. Nothing in `make verify` reads the real Keychain or reaches
Google.

## License

Copyright (C) 2026 Caleb Piekstra. Licensed under the GNU Affero General
Public License, version 3 only (AGPL-3.0-only); see LICENSE.
