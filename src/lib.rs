mod emit;
mod gitutil;
mod gixview;
mod kit_cmd;
mod land;
mod landed;
mod model;
mod plan;
mod report_cmd;
mod restack;
mod scan;
mod stamp;
mod store;
mod triage;

const HELP: &str = "\
kitline grades a pile of branches, lands them safely, stamps a change, and packs or verifies a kit.

  kitline triage <repo> [--trunk main] [--out plan.org] [--keep GLOB] [--resume] [--check-cmd CMD] [--check-timeout SECS] [--capnp | --capnp-out FILE]
  kitline triage verify <plan.org>
  kitline triage check <repo> [--trunk main] [--keep GLOB]...
  kitline triage prune <plan.org> [--remote NAME] [--chunk N] [--local-only] [--skip-checked-out] [--bundle FILE] [--manifest FILE] [--backup-dir DIR] [--full-bundle | --no-bundle] [--apply]
  kitline triage backups [--dir DIR] [--prune] [--apply] [--max-age DAYS] [--max-mb N] [--keep N] [--all] [--include-scratch]
  kitline land [--repo PATH] [--trunk main] [--into BRANCH] [--merge] [--remote origin] [--plan plan.org | --branch REF]... [--answers FILE] [--hook FILE] [--hooks-dir DIR] [--check-cmd CMD] [--check-timeout SECS] [--baseline FILE] [--push] [--stop-on-error] [--dump-conflicts DIR] [--out FILE] [--json | --capnp | --capnp-out FILE]
  kitline kit preflight BASE..TIP [--repo PATH]
  kitline kit make <base..tip> --out <dir> [--repo PATH] [--store PATH | --no-deed] [--capnp]
  kitline kit verify <kit-dir> [--repo PATH] [--expect BASE..TIP] [--store PATH | --no-deed] [--freeze] [--capnp]
  kitline kit diff <kit-a> <kit-b> [--json]
  kitline kit provenance <kit-dir> [--builder URI]
  kitline stamp [-m TEXT | -F FILE] [--change-id ID | --from REV [--repo PATH]] [--capnp]
  kitline track [REV] [--repo PATH] [--strict] [--capnp]
  kitline restack BASE..TIP --onto NEW [--repo DIR] [--update-ref REF] [--allow-unstamped]
  kitline report recipe <repo-dir> --sha SHA [--workflows-only] [--out FILE]
  kitline report request <repo-dir> --sha SHA --out DIR [--base REV] [--branch B]
      [--recipe FILE] [--sibling NAME=PATH]... [--standards PATH]
      [--kit KITDIR] [--max-part-mb 50]
  kitline report verify <out-dir> [--request DIR] [--repo PATH] [--json] [--strict]
  kitline report publish <out-dir> --repo OWNER/REPO [--also SHA]...
      [--status] [--comment] [--comment-on fail|always] [--logs-repo OWNER/NAME]
      [--prose-gate CMD] [--redact-env NAME]... [--pending]
      [--request DIR] [--repo-dir PATH] [--strict] [--dry-run] [--json]
  kitline --workspace FILE --report FILE --script FILE [--tickets] [--capnp-out FILE]
  kitline --version

triage writes plan.org with KEEP, DROP, REBASE, REST, UNSORTED, STACKS, ORDER,
and RUNS. DROP is already upstream. STACKS groups the rest. ORDER lists them
parent before child. --check-cmd runs a build check on clean merge trees into
the builds column, separate from textual applies/conflicts. --resume continues
from <out>.partial for matching (branch, sha) rows when the trunk ref still matches.
land squash-applies branches in a disposable worktree with hash-keyed conflict
splicing (STALE-ANSWER on hash mismatch), snapshotted hooks, baseline-compared
checks, and verified commit/push. Verdicts: LANDED, NOT-USEFUL, UNRESOLVED,
TEST-FAILED, COMMIT-FAILED, PUSH-FAILED. --into lands on a side branch that starts
at the trunk. --merge makes a merge commit per branch, so a forge marks each pull
request as merged. It stops at the first branch that does not land, and the same
command goes on from there.
prune writes a manifest of the heads it deletes. A head already on the trunk
adds no bundle. Any other head is stored as a thin bundle against that trunk.
`--full-bundle` writes the old self-contained bundle; when git refuses it,
nothing is deleted. backups lists those
files and deletes ones past the age, count, and size caps.
verify re-checks DROP, that order, cited commits, each branch tip,
ahead and behind, and the snapshot. `#+include` and `#+exclude`
select the heads in that snapshot. A glob that starts with `refs/` matches the full ref.
kit preflight reports resolved commits and missing change IDs without writing a kit or deed.
kit make writes kit.bundle, series.mbox, manifest.toml, MSG.txt, and SHA256SUMS.
kit verify checks sums, bundle, mbox, git am, and revision. With --expect it checks both full commit IDs before using a store. --freeze records the result.
stamp prints a message carrying Kitline-Change. track prints that id (or patch-id fallback unless --strict).
restack replays BASE..TIP onto NEW, keeps each change id, and prints one line per commit.
A replay is unchanged, replayed, empty, or conflict. Empty means the commit was kept but its tree matches its new parent.
report resolves a recipe, stages a credential-free request, verifies a kitline.report/1
directory, and publishes an agent-ci status through gh, optionally committing scrubbed
logs to a private logs repository. It does not read GH_TOKEN. A request bundles
only the commits after its base. Its runner takes the rest from a clone:
sh ci-run.sh OUT_DIR CLONE [NAME=SIBLING_CLONE]...
";

pub fn run() -> i32 {
    let mut args = std::env::args_os().skip(1);
    let Some(first) = args.next() else {
        eprint!("{HELP}");
        return 2;
    };
    let Some(first) = first.to_str() else {
        eprintln!("kitline: argument is not utf-8");
        return 1;
    };
    match first {
        "triage" => triage::run(),
        "land" => land::run_land(),
        "kit" => kit_cmd::run_kit(),
        "stamp" => stamp::run_stamp(),
        "track" => stamp::run_track(),
        "restack" => restack::run(),
        "report" => report_cmd::run_report(),
        "-h" | "--help" | "help" => {
            print!("{HELP}");
            0
        }
        "-V" | "--version" => {
            println!("kitline {}", env!("CARGO_PKG_VERSION"));
            0
        }
        _ => plan::run(),
    }
}
