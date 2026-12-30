# Changelog

## Unreleased

### Added

- `kitline report request` accepts `[[tag]]` entries for the project and
  its siblings. Release checks see the selected tags, including their
  original annotations, even when the supplied clones have no tags.
- `kitline land --merge` makes a merge commit for each branch in place of
  a squash, so that a forge marks each pull request as merged. It stops at
  the first conflict. After the conflict is resolved, the same command
  goes on with the rest. With `--push` it also pushes a merge made by
  hand.
- `kitline land --into BRANCH` lands on a side branch and leaves the trunk
  where it is.
- A plan node that cannot land on its own base, but whose head is inside
  another open node for the same trunk, is covered by that node. The
  report says `covered by: ID` in place of a refusal, and what waited for
  the covered node waits for `ID`.

### Changed

- The `capnp` crate is 0.28.8. `crates/kitline-core/src/kitline_capnp.rs` is
  regenerated from `schema/kitline.capnp` with capnpc 0.28.5 and capnp 1.5.0.
  The schema is unchanged, so the wire format is unchanged. capnp 0.28 passes
  the capability table into `imbue` directly and has no `CapTableReader` or
  `CapTableBuilder`, which the capnpc 0.27 bindings named. `claimdag` and
  `deedar` still link capnp 0.27.3.

### Fixed

- `kitline land --merge --push` fetches the tip of the remote when this clone does not have it.
  When someone else had pushed on top of a merge made by hand, the next run pushed the older tip and reported a failed push.
- The plan drops a cover that a pin or a contract holds, and takes the next open node that contains the head.
  A trunk with a pull request of its own can be a cover.
  A head inside a cover that lands on another branch waits for that cover when it needs something the cover brings in, and the cover of such a waiting head comes in with a larger cover.
- `kitline land --merge` takes an annotated tag as the commit it names, and `--into` refuses a symbolic branch.
- `kitline triage` keeps a landed branch in DROP when a later trunk commit
  changes the same lines, and moves it to REST when the trunk took the
  work back.
- The encoded log upload stays within 8 MiB. Large steps retain excerpts
  and the digest of the full log in the report archive.
- What waited for a covered plan node now waits for the outermost cover.
  A cover inside a larger one has no wave of its own, so those nodes had
  waited for the inner cover.
- `kitline report verify` and `publish` take a relative `--request DIR`
  when the request has a sibling bundle.
- The planner accepts a pin on `origin/develop` or `origin/main` in a
  clone that has no local branch of that name. It refused such a pin as
  absent.
- A pin on a commit that is in the clone, but on no trunk and in no
  planned branch, is refused with that reason instead of `pin sha absent`.
- The report of `--public` no longer names private nodes and their
  repositories in the batch list, notes, reasons and manual steps.

## 0.8.0 - 2026-12-25

There is no 0.7.1. Its fixes are in this release.

### Changed

- **Breaking:** `kitline report request` bundles only the commits after
  a base, and `ci-run.sh` takes the rest from a clone. What to change:
  - Run `sh ci-run.sh OUT_DIR CLONE`, where `CLONE` is a clone of the
    repository that has the base. A call without it exits 2.
  - Add `NAME=CLONE` for each sibling of the request.
  - Put a clone on each runner that has none. Such a runner can no
    longer run a request.
  - Pass `--base REV` to `request` when the repository has neither the
    default branch of `origin` nor `origin/BRANCH`.
  - A script of your own that clones `repo.bundle` has to fetch it into
    a clone that has the base.
- The base is where the commit left the default branch of `origin`, or
  `--base REV`. A clone that does not have the base stops `ci-run.sh`
  with the name of the missing commit.

### Fixed

- `kitline report request` works behind a git guard that refuses a
  bundle of a whole repository.
- `kitline triage prune --full-bundle` says that nothing was deleted
  when git refuses the bundle, and names the normal backup and
  `--no-bundle`.
- `kitline triage prune --bundle FILE` takes a relative path from the
  current directory, not from the repository.
- `kitline restack` works behind a git guard that refuses another
  `core.hooksPath`. With `KITLINE_GIT_CONFIG=operator` it leaves the
  hooks path alone, so the hooks in effect run. It stops when a hook
  changes a commit's `Kitline-Change` line or author. In the default
  mode restack still runs no hook, and the error names the variable
  when the guard refuses.
- `kitline restack` writes the `Kitline-Change` line into a new commit
  whose change id was only in the `change-id` header, as jj writes it.
  git drops that header, so the id was lost without a word.
- `kitline --workspace` lists the pins of every node, also when several
  nodes share one clone.
- A stacked node that does not contain its parent's tip is scheduled in a
  later wave than its parent.
- A branch pin matches its upstream node also when that node writes its
  base as `refs/heads/NAME` or `refs/remotes/origin/NAME`.
- The script gives `gh` a branch name also when `base` is written as a
  ref.
- The script pushes a head before it opens the pull request for it, and
  can run again when `gh` failed after the push.
- Records and `wrap-file` pins are read against every node of a
  repository, and a bump commits the `Cargo.lock` it changed.
- A node that waits for a closed, refused, or held node is in no wave.
- `Depends-on:` matches whole node ids.
- A manifest with several branch pins has all of them rewritten, and
  each Cargo pin is reported on its own line.
- A bump of a git pin updates the tracked `Cargo.lock` too.
- Cargo pins are also read from workspace and target tables, and so
  are git pins with a `tag` or with no ref, which follow the default
  branch.
- Pins are also read from `*.pin` files such as `schema.pin` and from
  `third_party/NAME/PIN`.

## 0.7.0 - 2026-12-24

### Added

- Check full commit IDs with `kitline kit verify --expect BASE..TIP` before using the store.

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
  `publish` supports `--dry-run`, `--prose-gate`, statuses, and
  comments (exit codes 5 and 6).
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
  A SHA with multibyte characters no longer panics the summary
  or comment.
  `verify` and `publish` require a 40 or 64 digit hex report `sha`
  and `tree`, and `publish` requires the same of `--also` and
  `--pending --sha` and an `OWNER/NAME` `--repo`, so a report cannot
  steer the `gh api` path.
  An error that quotes a report file name or `SHA256SUMS` path hides
  a token-shaped string or `--redact-env` value.
  A `report.json` nested deeper than 128 levels is invalid (exit 2)
  instead of overflowing the stack.

### Fixed

- Give each quickstart run its own directory and keep the configured Git identity and signing settings.
- Verify branch tips by their exact bytes when the ref name is not valid UTF-8.
- Require each kit checksum exactly once and refuse symlinks or special files among the five members.
- Report missing change IDs together and check the pinned series with `kitline kit preflight BASE..TIP`.
- Keep hidden steps out of the public schedule and node labels on one line.
- Bound Git pipeline waits and check batch sizes before reading object data.
- Check that a patch series starts at its stated base and ends at its tip.
- Reject `.` and `..` as review or patch set identifiers.
- Commit comments and statuses carry no log content or tails.
  `kitline report publish` commits one scrubbed, backtick-fenced
  Markdown file per report (`<owner>/<repo>/<sha>.md`) when a private
  logs repository is configured via `--logs-repo`,
  `KITLINE_REPORT_LOGS_REPO`, or `logs_repo` in `recipe.toml`.
  Code sets no default.
  It updates existing files by blob SHA and links status `target_url`
  and comments there.
  Step logs are read only from inside the report directory, so a
  skipped step's log path outside it is an invalid report (exit 2).
  `--dry-run` prints the planned `PUT` with content byte length and
  SHA-256 instead of the log body.
  Single-line rendered comment and status fields are sanitized against
  newlines and fence runs.
- `publish --json` and `--dry-run` scan output raw and across every
  decoded string literal (duplicate keys, UTF-16 surrogates, and deep
  nesting included), failing closed on unscannable bodies.
  A secret match exits 6 with empty stdout and a stderr line naming
  only the matched prefix or env label, never the value.
  Failing `gh api` stderr decodes `\u` escapes before redacting.
- `verify --strict` and `publish --strict` require `--request` with
  `recipe.toml` and exit 2 without it.
  `publish --pending --strict` exits 2 because pending runs have no
  report to check.
- Steps that read a secret workflow `env` entry through
  `${{ env.NAME }}` in `with:` or `env:` become `needs-secret`.
- `ci-run.sh` writes to a relative output directory where asked and
  closes the timeout watchdog's pipes so its `sleep` cannot keep the
  runner's pipes open.
  A step with a timeout runs in its own session (`setsid`, or `perl`
  when `setsid` is missing).
  On timeout the runner freezes every process in that session
  (matching its process group or session id) and in the step's process
  tree before it signals any of them.
  It sends `SIGTERM` only to the leaves, waits up to one second
  (returning early once the original leaves have exited), then sends
  `SIGKILL` to every frozen process and to the step's process group,
  polling and killing any remaining processes in that tree, group, or
  session for up to 3 seconds before copying and hashing the log.
  This stops a `SIGTERM`-ignoring parent and any in-session writer
  forked from a handler, including one that calls `setpgid`.
  Two escapes remain on a host without cgroup or PID-namespace
  isolation: a process that calls `setsid` after its parent has
  exited, and, when neither `setsid` nor `perl` is available, a leaf
  handler that forks a reparented writer (since the step stays in the
  runner's process group and only the process tree is stopped).
- Errors for a bad logs repository now name its source and run before
  any API call, including under `--pending`.
  `--logs-repo (or KITLINE_REPORT_LOGS_REPO) must be OWNER/NAME` exits
  1, and `logs_repo in recipe.toml must be OWNER/NAME` exits 2.
  `report publish --help` no longer prints the value of
  `KITLINE_REPORT_LOGS_REPO`.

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
