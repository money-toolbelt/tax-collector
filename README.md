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

`taxc auth key` reads that key and nothing else, and says what macOS did
(`auth-key/v1`). It is the first command after installing or rebuilding taxc:
run it at the Mac and answer **Always Allow**. `--no-dialog` exits 3 instead
of asking when the read would need a person.

## The data root

The data root is the one Drive folder holding a household's tax state. taxc
makes it, marked with the public property `taxWorkspace=root`, and finds it by
that mark wherever the owner moves it and whatever they call it, as the
portal does
([data-root.md](https://github.com/money-toolbelt/tax-portal/blob/main/docs/data-root.md)).
Two marked folders are refused, never picked between.

```sh
taxc root --profile <NAME>          # its id, name and files (tax-data-root/v1)
```

| File | What it is |
|---|---|
| `entities.json`, `facts.json`, `estimates/`, `positions/`, `trades/`, … | The predecessor's state, as tax-engine reads it |
| `collector.json` (`tax-collector-settings/v1`) | The owner's settings: where Tax Docs is (`tax_docs`, a gdrv address) and how old the docs index may get (`docs_index.max_age_hours`) |
| `docs-index.json` (`tax-docs-index/v1`) | Each document of Tax Docs with its Drive id and link, the entities that claim it and the forms its filename carries (`entities`, `forms`), what it was attributed with (`attribution`: `entities_md5`, `error`), `generated_at`, and `stale_after`. When a reader treats it as out of date is under [Docs index](#docs-index) |
| `migration.json` (`tax-migration/v1`) | The last migration's time (`migrated_at`), counts, and first source (`first_from`), with `complete: true`. While a first migration has not finished it holds only `started_at`, `from`, `first_from` and `complete: false`. A record without `complete` is a finished one, written before taxc recorded it |

## Migration

```sh
taxc migrate --profile <NAME> --from gdrive:<gdrv profile>/<folder id> --dry-run
taxc migrate --profile <NAME> --from gdrive:<gdrv profile>/<folder id>
```

`--from` is the predecessor's data root as gdrv addresses it: the folder
itself, never a path below it (`gdrv stat` gives a folder's id). taxc's own
`drive.file` sign-in cannot see that folder, so taxc reads it through gdrv, the
family Drive CLI, with gdrv's own sign-in. It runs only gdrv's read commands
(`ls`, `cat`), so the predecessor's tree is never changed.

- **State** is copied: every `.json` and `.md` outside the year folders and
  `inbox/`, each year's `notes.md`, and the estimate records under
  `exports/estimates/`.
- **Documents** are not copied: everything else in the year folders and
  `inbox/`, and Google's own documents. The docs index lists each one, with
  its link, and the portal opens it in Drive.
- **Skipped**: the predecessor's `README.md` marker, its other `exports/`
  reports, and any path that two items share.

Each file is checked before anything is copied: the md5 of the bytes read
must match the listing's, or the run stops (exit 5) before any file is
copied. A first migration has by then written only its source record
(`migration.json` with `complete: false`). A
file the listing gives no md5 for is copied and named in `unverified`. A
`collector.json` that does not read stops the run first, in a dry run too.

A data root has one source. A run whose `--from` differs from the one
`collector.json` records (`tax_docs`), or, when it records none, the one
`migration.json` records (`first_from`), is refused (exit 2,
`other_source`) before the source is listed. A `migration.json` that does
not read stops the run, as a `collector.json` does. A first migration
records its source (`migration.json` with `complete: false`) before it
reads or copies anything, so one stopped part way still keeps to it. A
record without `complete` is a finished one.

It can run again at any time. A file whose md5 matches is `unchanged`, and
its bytes are not read. A file the data root holds with other bytes is
`differs` and left alone unless `--update` is given. `--dry-run` writes
nothing. Run after a migration, it is the file-by-file check that the two
trees match. A migration that writes asks first, naming how many files it
copies and replaces; without a terminal it needs `--force` (exit 6
otherwise).

`tax-migrate/v1` has the same keys in a dry run and a real one: `new`,
`unchanged` and `differs` count the state files; `would_write` is how many
the plan copies; `copied` how many were read and written, and `uploaded` how
many of those Drive did not already hold (both 0 in a dry run); `root` is
`null` until there is a data root, and `root_made` says this run made it;
`docs_index` is `null` in a dry run. An `entities.json` that does not read,
or that Drive fails to give, does not stop a migration: the documents are left unattributed, the index
records why (and so reads as stale), and `docs_index.attribution_error`
says so.

A gdrv failure keeps gdrv's exit code. If gdrv ends but something it
started keeps its output open for more than 2 seconds, taxc stops it and
refuses the answer as possibly short (exit 5). taxc stops the gdrv
processes it runs when it gets SIGINT, SIGTERM or SIGHUP, except a signal
it was started ignoring (`nohup`), which it keeps ignoring. Exit 3 is
gdrv's sign-in or its
Keychain dialog: answer the dialog, and do not run the migration again at
once.

## Docs index

```sh
taxc docs index --profile <NAME> --dry-run   # what the index would hold
taxc docs index --profile <NAME>             # rebuild docs-index.json
taxc docs status --profile <NAME>            # when it was made, and whether it is stale
```

The documents stay where they are, in Tax Docs; the index links each one
(decision D1). `taxc docs index` lists the tree `collector.json` names
(`tax_docs`) through gdrv, with gdrv's read commands only, and writes
`docs-index.json` (`tax-docs-index/v1`). Each document has its Drive id,
name, path, year, place (`year`, `inbox` or `other`), kind, size, time,
md5 and link, the entities that claim it (`entities`, by tax-engine's own
rule, the one its checklist uses) and the forms its filename carries for
them (`forms`). It asks before writing; without a terminal it needs
`--force`. `--dry-run` writes nothing. An `entities.json` that does not
read stops it before the tree is listed. It writes under the pull's lock,
taken after the prompt (so a person's thinking time holds up no scheduled
run), and reads the entities again under it. While a pull or another index
runs on the Mac it is refused (`pull_running`); a dry run takes no lock.

The index records `generated_at`, `stale_after`
(`docs_index.max_age_hours` in `collector.json`, 7 days by default) and
`attribution`: `entities_md5`, the md5 of the `entities.json` it was
attributed with as hex (the md5 of the file's bytes, which is Drive's own
`md5Checksum` for it; `null` when there was none), and `error`, why the
entities did not read (`null` when they did). Any reader of the index (the
portal included) treats it as out of date when one of these holds; `taxc docs
status` (`tax-docs-status/v1`) says which (`stale_reason`):

| `stale_reason` | When |
|---|---|
| `unattributed` | It has no `attribution` (made before taxc wrote one) |
| `attribution_failed` | `attribution.error` is not `null` |
| `entities_changed` | `attribution.entities_md5` is not the md5 of `entities.json` now: changed, added or removed since |
| `expired` | Past `stale_after`, or it gives none in the form `YYYY-MM-DDTHH:MM:SSZ` |

Settings that name no tree, or no index yet, are exit 4.

## Pull

```sh
taxc pull --profile <NAME> --dry-run       # each capture and its commands; nothing runs
taxc pull --profile <NAME>                 # run them and write what they answer
taxc pull --profile <NAME> --only trades --provider <CLI> --year 2025
taxc pull --profile <NAME> --include-inactive   # closed accounts' CLIs too
```

A pull runs the provider CLIs that `entities.json` links (`source_cli`, read
as `source_profile`) and writes each answer into the data root where
tax-engine reads it. A CLI whose entities are all winding down or closed is
skipped unless `--include-inactive` or `--provider <CLI>` names it.

| Section | File | Envelope |
|---|---|---|
| `positions` | `positions/<as of>/<cli>.json` | `tax-position/v1` |
| `trades` | `trades/<year>/<cli>.json`, read a month at a time | `tax-trades/v1` |
| `income` | `income/<year>/<cli>.json` | `tax-income/v1` |

Which commands each CLI runs comes from tax-engine's registries, so the
collector and the engine cannot disagree about a feed. A capture is
all-or-nothing: if any feed it needs fails, nothing of it is written and the
stored one stays. Each capture written carries the login it read
(`profile`), and a file holding another login's capture is not replaced. A
settled trades month (ended before last month began, and read after it
ended) is reused from the stored capture instead of read again, unless its
read warned.

Each capture reports a status, and the run's record goes to
`collector-status.json` in the data root:

| Status | Meaning | Exit |
|---|---|---|
| `ok` | Written | 0 |
| `needs-login` | The CLI exited 3: sign it in (`<cli> auth login`) | 3 |
| `keychain-dialog` | The CLI exited 3, `key_not_read`: answer its dialog with Always Allow, once | 3 |
| `provider-down` | It exited 5 or another code | 5 |
| `write-failed` | Read, but Drive did not take the write; the stored capture is as it was | 5 |
| `no-answer` | It did not answer in time and was stopped | 5 |
| `not-published` | It exited 4: nothing published yet | 4 |
| `needs-profile`, `not-installed`, `other-login`, `error` | Fix what the note says | 1 |
| `held-back` | Not run: the same CLI already asked for a person in this pull | 1 |
| `skipped` | Not asked for (`--only`, `--provider`), or its entities are inactive | 0 |

With `--json` the report is `tax-collector-pull/v1`: `profile`, `root`,
`year`, `as_of`, `dry_run`, `counts` (captures by status), `status_written`
(whether `collector-status.json` took the record), `unlinked` (a
`--provider` no entity links) and `captures`, one row each with `section`,
`provider`, `profile`, `entity_status`, `path`, `commands`, `runs`,
`status`, `note` and `written`. `collector-status.json`
(`tax-collector-status/v1`) holds the same rows. The pull ends with the most
pressing exit of its captures, and the report is printed on stdout whatever
the exit; the `{"error": …}` document is only for a pull that did not run
(a bad argument, no data root, another pull running). taxc never signs a provider in and never runs a CLI again
in the same pull after it asked for a person: each run of a CLI waiting on
the Keychain raises another dialog. A pull that writes asks first; without a
terminal it needs `--force`, settled before anything is read, so a pull that
would have nothing to write is exit 6 without it too. One pull or docs
index runs at a time on a Mac: another is refused (`pull_running`), not
queued. Each
capture is written as soon as it is read.

## Schedule

```sh
taxc schedule install --profile <NAME> [--every-hours 24]
taxc schedule status --profile <NAME>
taxc schedule uninstall --profile <NAME>
taxc schedule run --profile <NAME>        # what the agent runs, by hand
```

`install` writes one LaunchAgent, `com.piekstra.taxc.<NAME>`, to
`~/Library/LaunchAgents` and loads it in the owner's own session
(`launchctl bootstrap gui/<uid>`), never as root. It runs
`taxc --json schedule run --profile <NAME> --force`: a pull, then the docs
index, one after the other. Both hold the pull's lock, so neither runs
while a pull or index started by hand does. A step that fails is reported
and the next still runs. The run's exit is the pull's,
or the index's when the pull's is 0.

The agent runs every `--every-hours` (1 to 168, 24 by default; anything
else is exit 2 before anything asks). It runs with the `PATH` and, when
set, the `XDG_CONFIG_HOME` of the shell that installed it, so it finds the
provider CLIs, gdrv and their config; install again after changing either.
It does not run at load. It names taxc by the absolute path it was
installed from (not the file a symlink points to), so an upgrade in place
keeps it working; `status` and `doctor` say when that file is gone.

Each run appends a summary (`tax-schedule-run/v1`) to
`~/.local/state/taxc/schedule-<NAME>.log`: each step's exit, the pull's
counts, and the index's count. It never holds the captures' rows; those
are in the data root's `collector-status.json`. The directory is 0700 and
the log 0600, and each run keeps the log to its last 2000 lines, whatever
bytes they hold. A log that could not be trimmed is named in the summary's
`log_trim_error`.

Installing again replaces the agent, and stops a scheduled run in
progress (the prompt says so). A load that fails is tried three times, two
seconds apart, while launchd lets go of the old agent. If the new one still
does not load, the one it replaced is put back and loaded again, and the
error says what is loaded. `install`, `uninstall` and `run` ask first, and without a terminal
need `--force`. `status` (`tax-schedule/v1`, the same keys from `install`
and `uninstall`, where `removed` is set) reads the plist and `launchctl
print`: installed, loaded, the taxc it runs and whether it is there, the
interval, the last exit code, and the log's size and time.
`launchctl_error` is set when launchd could not be asked, which is not the
same as not loaded.

A scheduled run has no terminal, so a Keychain read that needs a person waits
60 seconds and ends in exit 3. That run's summary says which step stopped,
and the next run asks again; it does not retry inside a run. After a new
taxc build, run `taxc auth key` at the Mac first and answer its dialog with
Always Allow.

## Doctor

```sh
taxc doctor --profile <NAME>
```

Checks what a scheduled run needs, in order, and says what to do about each
(`tax-doctor/v1`). It changes nothing. Exit 1 when a check fails, 0 when
each is `ok` or `warn`. A check that cannot read Drive fails on its own,
and the others still run. Each check's `remedy` is a command to run, or
`null`; what to do by hand is in its `detail`.

| Check | Looks at |
|---|---|
| `sign-in` | taxc's Drive profile is configured (no Keychain read) |
| `data-root` | exactly one folder carries the mark |
| `settings` | `collector.json` reads and names Tax Docs |
| `docs-index` | `docs-index.json` is there and not stale, by any `stale_reason` |
| `last-pull` | `collector-status.json`: when, and which captures did not come in |
| `entities` | `entities.json` reads (only when it does not) |
| `gdrv` | on `PATH`, and its `--version` |
| `provider:<cli>` | each CLI an entity links: on `PATH`, and its `--version`. A missing CLI that a plain pull does not run (no capture reads it, or its entities are all inactive) is `ok`, with the reason. A name that is not a bare file name is never run: it fails as `provider:"<name>"` |
| `schedule` | the LaunchAgent is installed, the taxc it runs is there, launchd could be asked, it is loaded, and its last exit |

The `data-root` check and those after it read Drive, which may raise taxc's
Keychain dialog once. A CLI's version is read with `--version`, which reads
no Keychain. A pull older than 48 hours is a warning.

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
