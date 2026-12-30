# Working on tax-collector

- `taxc` is a piekstra-family CLI on cli-common's `pk-cli-*` crates. Follow
  cli-common's DESIGN.md: `--json` on every command, one document, the
  family's exit codes, `--profile` required on every command that touches an
  account.
- Public repository. Never commit account numbers, balances, holdings,
  personal figures, or a household's providers and profiles. Fixtures are
  invented.
- Tests never read the real Keychain and never reach Google: they use the fake
  Drive (`pk-cli-drive` feature `fake-google`) and an in-memory key. A black-box
  test runs the binary with `HOME` in a temporary directory and
  `TAXC_KEYCHAIN_SERVICE=piekstra.taxc.hermetic-tests`.
- `make verify` is the gate CI runs.
