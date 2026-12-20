# Changelog

## Unreleased

### Added

- `kitline report` adds `recipe`, `request`, `verify`, and `publish`
  for `kitline.report/1`.
  A private commit can be checked at an exact tree, then published
  with `gh api`, without kitline reading a token.
  Resolution uses `.agent-ci.toml`, a box override,
  `.github/workflows/*.yml`, or project autodetection, and exits 4
  when none apply.
  `request` writes a credential-free bundle, POSIX `ci-run.sh` with
  tree-stamped step banners, `request.json`, `REQUEST.md`, and
  `SHA256SUMS`.
  `verify` checks sums, schema, nonce, trees, logs, overall, and the
  time window (exit codes 0 through 4).
  `publish` supports `--dry-run`, `--prose-gate`, statuses, comments,
  and secret gists (exit codes 5 and 6).
  `request` resolves a relative repository path, derives `owner/name`
  from `origin` when `--repo` is omitted, and refuses a token-shaped
  string in any reachable object, commit message, or path.
  Workflow matrices expand before `runs-on` is classified.
  Cell values are substituted into `env`, `with`, and `run`, including
  `||` fallbacks and bracket keys.
  An unresolved `runs-on` expression is skipped.
  A workflow or matrix secret is not exported, and a step that reads
  it is `needs-secret`.
  History is listed with replace refs and grafts off, so the scan sees
  the objects the bundle packs.
  A `pin:` file matches the repository name exactly.
  Timestamps use a four-digit year.
  A missing report directory is an I/O error.
  `publish` checks the API path, arguments, and comment links before
  it posts.
  `--strict` requires a step that ran.
  `verify` and `publish` refuse a token-shaped string in a report or
  request field, decoded from JSON escapes, before any error or
  summary prints it (exit 6).
  A `pin:` window starts at the beginning of the line, so a `rev`
  written before the name counts.
  A SHA with multibyte characters no longer panics the summary,
  comment, or gist.
  `verify` and `publish` require a 40 or 64 digit hex report `sha`
  and `tree`, and `publish` requires the same of `--also` and
  `--pending --sha` and an `OWNER/NAME` `--repo`, so a report cannot
  steer the `gh api` path.
  An error that quotes a report file name or `SHA256SUMS` path hides
  a token-shaped string or `--redact-env` value.
  A `report.json` nested deeper than 128 levels is invalid (exit 2)
  instead of overflowing the stack.

## 0.6.0 - 2026-12-18

### Added

- `kitline restack BASE..TIP --onto NEW` replays each commit onto a new base, keeps the author and the change id, and prints a round line per commit. The replay and the `--update-ref` move run no repository hook, so the message stays as it was. For the committer, the replay uses the operator's configured identity for any field the caller did not set. It stops at the first conflict, and stops with an error when a commit's change ids disagree. `--update-ref` moves a ref to the new tip. `--allow-unstamped` replays a commit that has no change id and lists that change as `-`.

### Fixed

- Walk full earlier trailer blocks in `kitline-core` so distinct `Kitline-Change` ids above `Signed-off-by` are refused instead of silently masked.
- Harden `kitline restack`, `stamp`, `land`, and `triage` for stable patch-ids, empty and parentless commits, injected `GIT_CONFIG_GLOBAL`/`SYSTEM`/`NOSYSTEM` variables, duplicate-SHA patch lookups, and reliable temp worktree cleanup.

## 0.5.1 - 2026-12-18

### Fixed

- `kitline land` requires `resolution` when `delete` is false (exiting 2 instead of silently replacing hunks or truncating files), allows `delete = true` with `resolution` omitted for modify/delete conflicts, handles bare-repository trunk advancement, halts cleanly when local trunk sync fails after `--push`, checks `git add -A` after hooks, exports `KITLINE_LAND_SHA` to `--check-cmd`, prefers full-ref hook names over basenames, sets `GIT_TERMINAL_PROMPT=0`, follows symlinked temp parents in `atomic_write`, and handles 7-char conflict markers vs Setext headings cleanly.
- `kitline triage` rejects `--check-timeout 0`, records `#+trunk_ref:` in partial plans to invalidate stale resumes across same-SHA trunk switches, refuses symlinks and non-regular files in `load_partial`, and parses `df -k -P` on non-Linux hosts with `LC_ALL=C`, negative BSD available counts, and `%` tokens in filesystem names.

## 0.5.0 - 2026-12-18

### Added

- `kitline land` squash-applies a head in an isolated worktree. Conflict answers are keyed by `(file, ours_sha256, theirs_sha256)`, and an answer that does not match the conflict is rejected as `STALE-ANSWER`. Post-splice hooks run from a snapshot taken before the splice. `--check-cmd` is compared with a baseline of the same command. The commit is verified, and `--push` pushes that commit after the check. Reports are Cap'n Proto or JSON. The verdict is `LANDED`, `NOT-USEFUL`, `UNRESOLVED`, `TEST-FAILED`, `COMMIT-FAILED`, or `PUSH-FAILED`.
- `kitline triage --check-cmd` runs a shell command in a private checkout of a clean merge tree. `--check-timeout` bounds each branch (default 300 seconds, `KITLINE_CHECK_TIMEOUT_SECS`). The result is a `builds` column and the `TriageRow.builds` Cap'n Proto field, apart from the textual `applies` and `conflicts` columns. With no command, the `builds` cell is empty.
- `kitline triage --resume` streams each graded row to `<out>.partial` as that head finishes, and removes the file when the plan is written. A later run reuses a row when the branch, sha, trunk, check command, and keep globs match, including a truncated last line. `KITLINE_MIN_FREE_BYTES` is the free-space floor checked before the run.

### Changed

- The received-kit verifier and packer keep intermediates in private temporary directories (mode `0700`) and remove those directories on error paths. Predictable `.tmp` paths are eliminated.

### Fixed

- `kitline stamp` feeds a large diff without deadlocking the pipe. Shared Git hook-guard compatibility is verified end-to-end.

## 0.4.1 - 2026-12-17

### Changed

- `deedar` is 0.8.2, pinned to git tag `v0.8.2`.

## 0.4.0 - 2026-12-17

### Added

- `kitline triage backups` lists managed prune backups. `--prune` previews deletions and `--prune --apply` removes backups past the age, count, or size cap. `--include-scratch` also lists or removes orphaned `kitline-triage-*` and `kitline-merge-*` temp directories.

### Changed

- `kitline triage prune` writes a manifest only when every dropped head is already on the trunk. Heads that are not ancestors are stored in a thin bundle against that trunk. `--full-bundle` writes a self-contained bundle, and `--no-bundle` writes the manifest only.
- Prune backups default to `$XDG_DATA_HOME/kitline/backups` or `$HOME/.local/share/kitline/backups` (`KITLINE_BACKUP_DIR`). After `--apply`, backups older than 14 days, past 20 files, or past 100 MB are deleted. The backup written by that run is kept.

### Fixed

- `kitline triage` writes `kitline.pid` in scratch directories, removes per-worker `merge-*` object directories when the parallel merge phase finishes, and sweeps stale scratch directories at startup.

## 0.3.6 - 2026-12-16

### Fixed

- `kitline triage` keeps a local head or the primary remote when another remote is at the same tip or strictly contains it. Same-tip ties inside one ref class still keep the earlier name.

## 0.3.5 - 2026-12-16

### Changed

- `toml` is 1.2.
- GitHub Actions references are pinned to the current release SHAs.

## 0.3.4 - 2026-12-16

### Performance & Reliability

- Replace `Vec<bool>` with a compact `Vec<u64>` bitset in `store::ancestors` and compute `ahead_behind` with hardware `count_ones`.
- Deduplicate `prefetch_merges` with a `HashSet` and parallelize independent head classification in `triage::plan` with a bounded thread pool.
- Add configurable git subprocess timeouts (`KITLINE_GIT_TIMEOUT_SECS`, default 120s) with non-blocking pipe draining and exponential backoff across `kitline-core` and `triage`.
- Publish plans and scratch alternates atomically via temp file + `sync_all` + `rename` + parent-directory `fsync`.

## 0.3.3 - 2026-12-16

### Added

- `kitline triage prune --chunk` batches SHA-leased atomic remote branch deletions (default 50; `0` for one push).
- `kitline triage prune --local-only` restricts local prunes to `refs/heads/*`, leaving `refs/remotes/*` untouched.
- `kitline triage prune --skip-checked-out` skips branches checked out in the primary or linked worktrees with a stderr warning instead of aborting.

### Changed

- `--include` and `--exclude` globs starting with `refs/` match full ref names (`refs/heads/*`, `refs/remotes/origin/*`); other globs continue matching short branch names.
- `kitline triage prune --remote <remote>` selects only `refs/remotes/<remote>/*` (falling back to `refs/heads/*` on mirror plans), deduplicates by short name, and leaves other remotes untouched.
- Local `kitline triage prune` refuses to delete any branch checked out in a linked worktree before creating backups or modifying refs unless `--skip-checked-out` is passed.

## 0.3.2 - 2026-12-16

### Added

- `kitline triage --jobs` probes independent merge-tree pairs in parallel.
- `kitline triage --max-list` caps the `conflicts`, `dropped`, and patch-equal cells. Extra entries are written as `,+N more`.

### Changed

- `kitline triage` grades each distinct tip once and skips a merge-tree probe when that tip is not ahead of the trunk.
- Patch ids for the reachable history are diffed in parallel with merge-tree probes.
- Read-only conflict probes use Git's built-in 3-way text merge, so a configured external merge driver is not started for every file.
- `KITLINE_GIT`, when set to a non-empty path, is the git executable kitline runs.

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
