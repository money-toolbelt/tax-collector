# tax-collector

`taxc` is the Mac side of a Drive-backed tax workspace. It runs the family's
provider CLIs on a schedule, derives pulled figures with
[tax-engine](https://github.com/money-toolbelt/tax-engine), and uploads the
results to the owner's own Google Drive. There,
[tax-portal](https://github.com/money-toolbelt/tax-portal) reads them in the
browser.

It runs on the Mac only where a provider needs it: a portal session in the
Keychain, a browser sign-in, or a local document's text. Which providers a
household uses, and how often, is a settings file in its Drive data root,
never in this repository.

Status: being built. Phase 2 of the
[plan](https://github.com/money-toolbelt/tax-portal/blob/main/docs/plan.md)
adds:

- `drive login` (`drive.file`);
- `migrate`;
- `pull`;
- `docs index`;
- `schedule install`;
- `doctor`.

```sh
make verify
taxc info --json
```

## License

Copyright (C) 2026 Caleb Piekstra. Licensed under the GNU Affero General
Public License, version 3 only (AGPL-3.0-only); see LICENSE.
