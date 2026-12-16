# Changelog

## 0.3.1 - 2026-12-16

### Fixed

- `kitline triage` warns when the local trunk branch is behind its remote-tracking ref and reports how many commits the local trunk lacks.

## 0.3.0 - 2026-12-16

### Added

- `kitline triage` grades tree-equal and rewritten-root heads.
- `kitline triage check` fails when a non-KEEP head remains or a literal `--keep` name is missing.
- `kitline triage prune` backs up DROP heads and deletes them in one SHA-leased step.

### Changed

- GitHub Actions references are pinned to full commit SHAs.
- `deny.toml` sets the cargo-deny advisory, license, ban, and source policy.
- Repository hygiene covers editor settings, security policy, contributing guide, cocogitto, rustfmt, clippy, Dependabot, and citation metadata.

Full history is in [CHANGELOG.org](CHANGELOG.org).
