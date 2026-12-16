# Contributing to kitline

Thank you for contributing to `leidarljos/kitline`.

## Branching and commits

1. Branch from `develop` using a focused topic branch (`feat/<slug>`, `fix/<slug>`, `docs/<slug>`, `ci/<slug>`).
2. Use Conventional Commits (`feat:`, `fix:`, `perf:`, `refactor:`, `docs:`, `test:`, `build:`, `ci:`, `chore:`, `style:`).
3. Keep release branches clean: merge `develop` into `main` with `--no-ff` and tag SemVer releases as `vX.Y.Z`.
4. Record user-visible changes in `CHANGELOG.org` and summarize the release in `CHANGELOG.md`.

## Verification before opening a pull request

Run these checks before proposing changes:

- `cargo fmt --all --check`
- `cargo clippy --locked --all-targets -- -D warnings`
- `cargo test --locked --workspace`
- `cargo deny check`
- `python3 scripts/check_workflow_pins.py`
- `bash .github/scripts/eessi-link-check.sh --self-test`

GitHub Actions workflows pin every external action to a 40-character commit SHA and declare explicit top-level `permissions:`.

Cap'n Proto schemas use unique bit-63 file IDs (`@0x8...` through `@0xf...`) and enforce bounded `ReaderOptions` on untrusted inputs.

Never commit secrets, credentials, or floating `:latest` container image tags.

## Security issues

Report security vulnerabilities privately as described in [SECURITY.md](SECURITY.md).
