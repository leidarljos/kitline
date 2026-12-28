//! Build, verify, and publish agent-CI reports (`kitline.report/1`).

use clap::{Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::gitutil;

mod tags;

pub const SCHEMA_V1: &str = "kitline.report/1";
pub const EXIT_PASS: i32 = 0;
pub const EXIT_USAGE: i32 = 1;
pub const EXIT_INVALID: i32 = 2;
pub const EXIT_FAIL: i32 = 3;
pub const EXIT_INFRA: i32 = 4;
pub const EXIT_API: i32 = 5;
pub const EXIT_POLICY: i32 = 6;

const DEFAULT_OVERRIDE_DIR: &str = "/workspace/agent-ci/recipes";
const MAX_COMMENT_CHARS: usize = 60_000;
const TIME_SLACK_MS: i64 = 1_000;
const MAX_JSON_DEPTH: usize = 128;

#[derive(Parser)]
#[command(
    name = "kitline report",
    about = "Resolve recipes, stage requests, verify, and publish agent-CI reports"
)]
struct ReportCli {
    #[command(subcommand)]
    cmd: Action,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum CommentOn {
    Fail,
    Always,
}

#[derive(Subcommand)]
enum Action {
    /// Print the resolved recipe for a repository commit.
    Recipe {
        /// Path to the local Git repository.
        repo_dir: PathBuf,
        /// Commit SHA or revision to resolve the recipe at.
        #[arg(long)]
        sha: String,
        /// Only derive from .github/workflows/*.yml, ignoring .agent-ci.toml and autodetect.
        #[arg(long)]
        workflows_only: bool,
        /// Write the resolved TOML recipe to a file instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Repository slug (OWNER/REPO) used when looking up box-side overrides.
        #[arg(long)]
        repo: Option<String>,
        /// Directory holding box-side recipe overrides.
        #[arg(long, default_value = DEFAULT_OVERRIDE_DIR)]
        override_dir: PathBuf,
    },
    /// Stage a credential-free request directory for an agent-CI run.
    Request {
        /// Path to the local Git repository.
        repo_dir: PathBuf,
        /// Commit SHA or revision to test.
        #[arg(long)]
        sha: String,
        /// Output staging directory.
        #[arg(long)]
        out: PathBuf,
        /// Commit that the runner's clone has. The bundle holds only what comes
        /// after it. Default: where SHA left origin's default branch, or
        /// origin/BRANCH when that is not known.
        #[arg(long)]
        base: Option<String>,
        /// Branch name recorded in request.json.
        #[arg(long, default_value = "develop")]
        branch: String,
        /// Repository slug (OWNER/REPO) recorded in request.json.
        #[arg(long)]
        repo: Option<String>,
        /// Explicit recipe TOML file to stage instead of resolving from the repo.
        #[arg(long)]
        recipe: Option<PathBuf>,
        /// Private sibling dependency in NAME=PATH form (repeatable).
        #[arg(long = "sibling")]
        siblings: Vec<String>,
        /// Path to a standards repository or bundle to stage as standards.bundle.
        #[arg(long)]
        standards: Option<PathBuf>,
        /// Optional pre-land kit directory to apply on top of SHA before bundling.
        #[arg(long)]
        kit: Option<PathBuf>,
        /// Split repo.bundle into parts when larger than this many MiB.
        #[arg(long, default_value_t = 50)]
        max_part_mb: u64,
        /// Directory holding box-side recipe overrides.
        #[arg(long, default_value = DEFAULT_OVERRIDE_DIR)]
        override_dir: PathBuf,
    },
    /// Verify a completed agent-CI report directory.
    Verify {
        /// Directory containing report.json, SHA256SUMS, and logs/.
        out_dir: PathBuf,
        /// Request directory staged by `kitline report request`.
        #[arg(long)]
        request: Option<PathBuf>,
        /// Local repository path for verifying the commit tree hash.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Emit machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
        /// Require one executed step and every recipe step to run, none skipped.
        /// Needs --request (with recipe.toml).
        #[arg(long)]
        strict: bool,
    },
    /// Verify and publish an agent-CI report via `gh api`.
    Publish {
        /// Directory containing report.json, SHA256SUMS, and logs/ (omitted with --pending).
        out_dir: Option<PathBuf>,
        /// GitHub repository in OWNER/REPO form.
        #[arg(long)]
        repo: String,
        /// Commit SHA (required with --pending).
        #[arg(long)]
        sha: Option<String>,
        /// Additional commit SHAs with the same tree to receive the commit status.
        #[arg(long = "also")]
        also: Vec<String>,
        /// Request directory staged by `kitline report request`.
        #[arg(long)]
        request: Option<PathBuf>,
        /// Local repository path for tree checks during verify and --also.
        #[arg(long)]
        repo_dir: Option<PathBuf>,
        /// Require one executed step and every recipe step to run, none skipped.
        /// Needs --request (with recipe.toml); rejected with --pending.
        #[arg(long)]
        strict: bool,
        /// Post the "agent-ci" commit status (enabled by default if no action flag is set).
        #[arg(long)]
        status: bool,
        /// Post a commit comment summarizing the report.
        #[arg(long)]
        comment: bool,
        /// Private OWNER/NAME repo where scrubbed logs are committed
        /// (or set KITLINE_REPORT_LOGS_REPO, or logs_repo in recipe.toml).
        #[arg(long, env = "KITLINE_REPORT_LOGS_REPO", hide_env_values = true)]
        logs_repo: Option<String>,
        /// When to post a commit comment: on non-PASS runs only, or always.
        #[arg(long, value_enum, default_value_t = CommentOn::Fail)]
        comment_on: CommentOn,
        /// Shell command that lints human narrative text from REPORT.md on stdin.
        #[arg(long)]
        prose_gate: Option<String>,
        /// Environment variable names whose values must not appear in published text.
        #[arg(long = "redact-env")]
        redact_env: Vec<String>,
        /// Post a pending "agent-ci" commit status for --sha without a report directory.
        #[arg(long)]
        pending: bool,
        /// Print planned API requests as JSON without calling `gh api`.
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
        /// Override the `gh` executable path (defaults to $KITLINE_GH or "gh").
        #[arg(long)]
        gh_bin: Option<PathBuf>,
    },
}

#[derive(Debug)]
struct CmdErr {
    code: i32,
    msg: String,
}

impl CmdErr {
    fn new(code: i32, msg: impl Into<String>) -> Self {
        Self {
            code,
            msg: msg.into(),
        }
    }
}

pub fn run_report() -> i32 {
    let mut argv = vec!["kitline report".to_string()];
    for arg in std::env::args_os().skip(2) {
        match arg.to_str() {
            Some(s) => argv.push(s.to_string()),
            None => {
                eprintln!("report: argument is not utf-8");
                return EXIT_USAGE;
            }
        }
    }
    let cli = match ReportCli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(err) => {
            if err.use_stderr() {
                eprint!("{err}");
                return EXIT_USAGE;
            }
            print!("{err}");
            return EXIT_PASS;
        }
    };
    match dispatch(cli.cmd) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("report: {}", scrub_error_msg(&err.msg, &[]));
            err.code
        }
    }
}

/// Error text can quote report file names and `SHA256SUMS` paths that no
/// field scan has seen yet.
fn scrub_error_msg(msg: &str, env_secrets: &[(String, String)]) -> String {
    if find_secret_in_response(msg, env_secrets).is_some() {
        scrub_with_env(msg, env_secrets)
    } else {
        msg.to_string()
    }
}

fn dispatch(cmd: Action) -> Result<i32, CmdErr> {
    match cmd {
        Action::Recipe {
            repo_dir,
            sha,
            workflows_only,
            out,
            repo,
            override_dir,
        } => cmd_recipe(
            &repo_dir,
            &sha,
            workflows_only,
            out.as_deref(),
            repo.as_deref(),
            &override_dir,
        ),
        Action::Request {
            repo_dir,
            sha,
            out,
            base,
            branch,
            repo,
            recipe,
            siblings,
            standards,
            kit,
            max_part_mb,
            override_dir,
        } => cmd_request(RequestOpts {
            repo_dir,
            sha,
            out,
            base,
            branch,
            repo,
            recipe,
            siblings,
            standards,
            kit,
            max_part_mb,
            override_dir,
        }),
        Action::Verify {
            out_dir,
            request,
            repo,
            json,
            strict,
        } => cmd_verify(&out_dir, request.as_deref(), repo.as_deref(), json, strict),
        Action::Publish {
            out_dir,
            repo,
            sha,
            also,
            request,
            repo_dir,
            strict,
            status,
            comment,
            logs_repo,
            comment_on,
            prose_gate,
            redact_env,
            pending,
            dry_run,
            json,
            gh_bin,
        } => cmd_publish(PublishOpts {
            out_dir,
            repo,
            sha,
            also,
            request,
            repo_dir,
            strict,
            status,
            comment,
            logs_repo,
            comment_on,
            prose_gate,
            redact_env,
            pending,
            dry_run,
            json,
            gh_bin,
        }),
    }
}

// ---------------------------------------------------------------------------
// Recipe data model and resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Recipe {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default = "default_timeout")]
    pub timeout: String,
    #[serde(default = "default_max_jobs")]
    pub max_jobs: usize,
    #[serde(default)]
    pub tools: BTreeMap<String, ToolSpec>,
    #[serde(default)]
    pub sibling: Vec<SiblingSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tag: Vec<tags::TagSpec>,
    #[serde(default)]
    pub job: Vec<JobSpec>,
    #[serde(default)]
    pub skip: Vec<SkipSpec>,
    #[serde(default)]
    pub standards: Option<StandardsSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logs_repo: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ToolSpec {
    Version(String),
    FromFile { file: String },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SiblingSpec {
    pub name: String,
    pub repo: String,
    pub rev: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct JobSpec {
    pub name: String,
    #[serde(default = "default_os")]
    pub os: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub step: Vec<StepSpec>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct StepSpec {
    pub name: String,
    pub run: String,
    #[serde(default)]
    pub network: bool,
    #[serde(default)]
    pub timeout: Option<String>,
    #[serde(default)]
    pub allow_fail: bool,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SkipSpec {
    pub job: String,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct StandardsSpec {
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub blocking: bool,
}

fn default_version() -> u32 {
    1
}

fn default_timeout() -> String {
    "45m".to_string()
}

fn default_max_jobs() -> usize {
    4
}

fn default_os() -> String {
    "linux".to_string()
}

struct ResolvedRecipe {
    source: &'static str,
    recipe: Recipe,
    toml_text: String,
}

fn parse_recipe_toml(text: &str) -> Result<Recipe, CmdErr> {
    let recipe: Recipe = toml::from_str(text)
        .map_err(|e| CmdErr::new(EXIT_USAGE, format!("invalid recipe TOML: {e}")))?;
    if recipe.version != 1 {
        return Err(CmdErr::new(
            EXIT_USAGE,
            format!("unsupported recipe version {}", recipe.version),
        ));
    }
    Ok(recipe)
}

fn render_recipe_toml(recipe: &Recipe) -> Result<String, CmdErr> {
    toml::to_string_pretty(recipe)
        .map_err(|e| CmdErr::new(EXIT_USAGE, format!("failed to serialize recipe: {e}")))
}

fn cmd_recipe(
    repo_dir: &Path,
    sha: &str,
    workflows_only: bool,
    out: Option<&Path>,
    repo_slug: Option<&str>,
    override_dir: &Path,
) -> Result<i32, CmdErr> {
    let full_sha = resolve_sha(repo_dir, sha)?;
    let resolved = resolve_recipe(repo_dir, &full_sha, workflows_only, repo_slug, override_dir)?;
    if let Some(path) = out {
        fs::write(path, &resolved.toml_text)
            .map_err(|e| CmdErr::new(EXIT_USAGE, format!("write {}: {e}", path.display())))?;
    } else {
        print!("{}", resolved.toml_text);
    }
    Ok(EXIT_PASS)
}

fn resolve_sha(repo_dir: &Path, spec: &str) -> Result<String, CmdErr> {
    gitutil::rev(repo_dir, spec).ok_or_else(|| {
        CmdErr::new(
            EXIT_USAGE,
            format!("commit {spec} not found in {}", repo_dir.display()),
        )
    })
}

fn resolve_recipe(
    repo_dir: &Path,
    sha: &str,
    workflows_only: bool,
    repo_slug: Option<&str>,
    override_dir: &Path,
) -> Result<ResolvedRecipe, CmdErr> {
    if !workflows_only {
        if let Some(raw) = git_show_file(repo_dir, sha, ".agent-ci.toml") {
            let recipe = parse_recipe_toml(&raw)?;
            return Ok(ResolvedRecipe {
                source: ".agent-ci.toml",
                recipe,
                toml_text: raw,
            });
        }
        if let Some((recipe, raw)) = load_box_override(repo_dir, repo_slug, override_dir)? {
            return Ok(ResolvedRecipe {
                source: "override",
                recipe,
                toml_text: raw,
            });
        }
    }
    if let Some(recipe) = derive_from_workflows(repo_dir, sha)? {
        let toml_text = render_recipe_toml(&recipe)?;
        return Ok(ResolvedRecipe {
            source: "workflows",
            recipe,
            toml_text,
        });
    }
    if !workflows_only {
        if let Some(recipe) = autodetect_recipe(repo_dir, sha) {
            let toml_text = render_recipe_toml(&recipe)?;
            return Ok(ResolvedRecipe {
                source: "autodetect",
                recipe,
                toml_text,
            });
        }
    }
    Err(CmdErr::new(EXIT_INFRA, "no recipe"))
}

fn git_show_file(repo_dir: &Path, sha: &str, rel_path: &str) -> Option<String> {
    let spec = format!("{sha}:{rel_path}");
    let out = gitutil::git(repo_dir, &["show", &spec]);
    if out.status == 0 {
        Some(out.stdout)
    } else {
        None
    }
}

fn load_box_override(
    repo_dir: &Path,
    repo_slug: Option<&str>,
    override_dir: &Path,
) -> Result<Option<(Recipe, String)>, CmdErr> {
    let mut candidates = Vec::new();
    if let Some(slug) = repo_slug {
        let flat = slug.replace('/', "-");
        candidates.push(override_dir.join(format!("{flat}.toml")));
        if let Some((_, name)) = slug.rsplit_once('/') {
            candidates.push(override_dir.join(format!("{name}.toml")));
        }
    }
    if let Some(name) = repo_dir.file_name().and_then(|s| s.to_str()) {
        let clean = name.strip_suffix(".git").unwrap_or(name);
        candidates.push(override_dir.join(format!("{clean}.toml")));
    }
    for path in candidates {
        if path.is_file() {
            let raw = fs::read_to_string(&path)
                .map_err(|e| CmdErr::new(EXIT_USAGE, format!("read {}: {e}", path.display())))?;
            let recipe = parse_recipe_toml(&raw)?;
            return Ok(Some((recipe, raw)));
        }
    }
    Ok(None)
}

fn autodetect_recipe(repo_dir: &Path, sha: &str) -> Option<Recipe> {
    let listing = gitutil::ok(repo_dir, &["ls-tree", "--name-only", sha])?;
    let files: Vec<&str> = listing.lines().collect();
    let steps = if files.contains(&"pixi.toml") {
        vec![
            simple_step("install", "pixi install --frozen", true),
            simple_step("test", "pixi run test", false),
        ]
    } else if files.contains(&"Cargo.toml") {
        vec![simple_step("test", "cargo test --workspace", true)]
    } else if files.contains(&"pyproject.toml") {
        vec![
            simple_step("install", "pip install -e .[dev]", true),
            simple_step("test", "pytest", false),
        ]
    } else if files.contains(&"Makefile") {
        vec![simple_step("test", "make test", false)]
    } else {
        return None;
    };
    Some(Recipe {
        version: 1,
        timeout: default_timeout(),
        max_jobs: default_max_jobs(),
        tools: BTreeMap::new(),
        sibling: Vec::new(),
        job: vec![JobSpec {
            name: "test".to_string(),
            os: "linux".to_string(),
            env: BTreeMap::new(),
            step: steps,
        }],
        skip: Vec::new(),
        standards: None,
        logs_repo: None,
        tag: Vec::new(),
    })
}

fn simple_step(name: &str, run: &str, network: bool) -> StepSpec {
    StepSpec {
        name: name.to_string(),
        run: run.to_string(),
        network,
        timeout: None,
        allow_fail: false,
        env: BTreeMap::new(),
    }
}

// ---------------------------------------------------------------------------
// Workflow-to-recipe derivation (GitHub Actions YAML subset)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct WfStep {
    name: Option<String>,
    run: Option<String>,
    uses: Option<String>,
    with: BTreeMap<String, String>,
    env: BTreeMap<String, String>,
}

#[derive(Default)]
struct WfMatrix {
    axes: BTreeMap<String, Vec<String>>,
    include: Vec<BTreeMap<String, String>>,
    exclude: Vec<BTreeMap<String, String>>,
}

#[derive(Default)]
struct WfJob {
    id: String,
    runs_on: String,
    env: BTreeMap<String, String>,
    matrix: WfMatrix,
    steps: Vec<WfStep>,
}

fn derive_from_workflows(repo_dir: &Path, sha: &str) -> Result<Option<Recipe>, CmdErr> {
    let listing = match gitutil::ok(
        repo_dir,
        &["ls-tree", "-r", "--name-only", sha, ".github/workflows"],
    ) {
        Some(text) => text,
        None => return Ok(None),
    };
    let mut paths: Vec<String> = listing
        .lines()
        .filter(|l| l.ends_with(".yml") || l.ends_with(".yaml"))
        .map(ToString::to_string)
        .collect();
    paths.sort();
    if paths.is_empty() {
        return Ok(None);
    }
    let mut recipe = Recipe {
        version: 1,
        timeout: default_timeout(),
        max_jobs: default_max_jobs(),
        tools: BTreeMap::new(),
        sibling: Vec::new(),
        job: Vec::new(),
        skip: Vec::new(),
        standards: None,
        logs_repo: None,
        tag: Vec::new(),
    };
    for rel in paths {
        if let Some(yaml) = git_show_file(repo_dir, sha, &rel) {
            let env = parse_workflow_env(&yaml);
            let jobs = parse_workflow_jobs(&yaml);
            apply_workflow_jobs(&mut recipe, &env, jobs);
        }
    }
    if recipe.job.is_empty() && recipe.skip.is_empty() {
        return Ok(None);
    }
    Ok(Some(recipe))
}

fn apply_workflow_jobs(
    recipe: &mut Recipe,
    workflow_env: &BTreeMap<String, String>,
    wf_jobs: Vec<WfJob>,
) {
    for wf in wf_jobs {
        for cell in workflow_cells(&wf.matrix) {
            apply_workflow_cell(recipe, workflow_env, &wf, &cell);
        }
    }
}

fn apply_workflow_cell(
    recipe: &mut Recipe,
    workflow_env: &BTreeMap<String, String>,
    wf: &WfJob,
    cell: &BTreeMap<String, String>,
) {
    let job_name = matrix_cell_name(&wf.id, cell);
    let runs_on = subst_matrix_expr(&wf.runs_on, cell);
    if expr_unresolved(&runs_on) {
        recipe.skip.push(SkipSpec {
            job: job_name,
            reason: "skipped: unsupported runs-on expression".to_string(),
        });
        return;
    }
    if !runs_on_is_linux(&runs_on) {
        recipe.skip.push(SkipSpec {
            job: job_name,
            reason: "skipped: os".to_string(),
        });
        return;
    }
    if recipe.job.len() >= recipe.max_jobs {
        recipe.skip.push(SkipSpec {
            job: job_name,
            reason: format!("exceeds max_jobs ({})", recipe.max_jobs),
        });
        return;
    }
    let merged = merged_env(workflow_env, &wf.env);
    let job_env = linux_job_env(&merged, cell);
    let steps = convert_workflow_steps(recipe, &job_name, &wf.steps, &merged, cell);
    if steps.is_empty() {
        return;
    }
    recipe.job.push(JobSpec {
        name: job_name,
        os: "linux".to_string(),
        env: job_env,
        step: steps,
    });
}

fn merged_env(
    base: &BTreeMap<String, String>,
    over: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env = base.clone();
    for (key, value) in over {
        env.insert(key.clone(), value.clone());
    }
    env
}

fn linux_job_env(
    merged: &BTreeMap<String, String>,
    cell: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for (key, value) in merged {
        let substituted = subst_matrix_expr(value, cell);
        if value_mentions_secret(value) || value_mentions_secret(&substituted) {
            continue;
        }
        env.insert(key.clone(), substituted);
    }
    for (key, value) in cell {
        let substituted = subst_matrix_expr(value, cell);
        if value_mentions_secret(value) || value_mentions_secret(&substituted) {
            continue;
        }
        env.insert(matrix_env_name(key), substituted);
    }
    env
}

fn matrix_env_name(key: &str) -> String {
    format!("MATRIX_{}", key.to_ascii_uppercase().replace('-', "_"))
}

fn expr_unresolved(text: &str) -> bool {
    text.contains("${{")
}

fn workflow_cells(matrix: &WfMatrix) -> Vec<BTreeMap<String, String>> {
    if matrix.axes.is_empty() && matrix.include.is_empty() {
        return vec![BTreeMap::new()];
    }
    expand_matrix_cells(matrix)
}

fn expand_matrix_cells(matrix: &WfMatrix) -> Vec<BTreeMap<String, String>> {
    let mut cells = cartesian_axes(&matrix.axes);
    if matrix.axes.is_empty() {
        cells = matrix.include.clone();
    } else {
        for row in &matrix.include {
            if !row.is_empty() {
                merge_include_row(&mut cells, row, &matrix.axes);
            }
        }
    }
    cells.retain(|cell| !matrix.exclude.iter().any(|row| row_matches(cell, row)));
    cells
}

fn cartesian_axes(axes: &BTreeMap<String, Vec<String>>) -> Vec<BTreeMap<String, String>> {
    let mut cells = vec![BTreeMap::new()];
    for (key, values) in axes {
        if values.is_empty() {
            continue;
        }
        let mut next = Vec::new();
        for cell in &cells {
            for value in values {
                let mut row = cell.clone();
                row.insert(key.clone(), value.clone());
                next.push(row);
            }
        }
        cells = next;
    }
    cells
}

fn merge_include_row(
    cells: &mut Vec<BTreeMap<String, String>>,
    row: &BTreeMap<String, String>,
    axes: &BTreeMap<String, Vec<String>>,
) {
    let mut matched = false;
    for cell in cells.iter_mut() {
        if include_fits(cell, row, axes) {
            for (key, value) in row {
                cell.entry(key.clone()).or_insert_with(|| value.clone());
            }
            matched = true;
        }
    }
    if !matched {
        cells.push(row.clone());
    }
}

fn include_fits(
    cell: &BTreeMap<String, String>,
    row: &BTreeMap<String, String>,
    axes: &BTreeMap<String, Vec<String>>,
) -> bool {
    let mut saw_axis = false;
    for (key, value) in row {
        if !axes.contains_key(key) {
            continue;
        }
        saw_axis = true;
        if cell.get(key) != Some(value) {
            return false;
        }
    }
    saw_axis || !row.is_empty()
}

fn row_matches(cell: &BTreeMap<String, String>, row: &BTreeMap<String, String>) -> bool {
    !row.is_empty() && row.iter().all(|(k, v)| cell.get(k) == Some(v))
}

fn matrix_cell_name(job_id: &str, cell: &BTreeMap<String, String>) -> String {
    if cell.is_empty() {
        return job_id.to_string();
    }
    let suffix = cell
        .values()
        .filter(|value| !value_mentions_secret(value))
        .cloned()
        .collect::<Vec<_>>()
        .join("-");
    if suffix.is_empty() {
        job_id.to_string()
    } else {
        format!("{job_id}-{suffix}")
    }
}

fn subst_matrix_expr(text: &str, cell: &BTreeMap<String, String>) -> String {
    subst_braced(text, |inner| eval_matrix_expr(inner, cell))
}

fn subst_env_shell(text: &str) -> String {
    subst_braced(text, |inner| {
        let name = inner.strip_prefix("env.")?.trim();
        if shell_ident(name) {
            Some(format!("${{{name}}}"))
        } else {
            None
        }
    })
}

fn subst_braced(text: &str, mut eval: impl FnMut(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("${{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 3..];
        let Some(end) = after.find("}}") else {
            out.push_str(rest);
            return out;
        };
        let full = &rest[start..start + 3 + end + 2];
        match eval(after[..end].trim()) {
            Some(value) => out.push_str(&value),
            None => out.push_str(full),
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

fn eval_matrix_expr(inner: &str, cell: &BTreeMap<String, String>) -> Option<String> {
    let parts = split_or_chain(inner);
    if parts.iter().all(|part| part.trim().is_empty()) {
        return None;
    }
    for part in parts {
        let atom = part.trim();
        if atom.is_empty() {
            return None;
        }
        match eval_matrix_atom(atom, cell) {
            Ok(Some(value)) if !value.is_empty() => return Some(value),
            Ok(_) => {}
            Err(()) => return None,
        }
    }
    None
}

fn eval_matrix_atom(atom: &str, cell: &BTreeMap<String, String>) -> Result<Option<String>, ()> {
    if let Some(lit) = quoted_atom(atom) {
        return Ok(Some(lit));
    }
    if atom.starts_with("matrix.") || atom.starts_with("matrix[") {
        let key = matrix_key(atom).ok_or(())?;
        return Ok(cell.get(&key).cloned());
    }
    Err(())
}

fn quoted_atom(atom: &str) -> Option<String> {
    let quote = atom.chars().next()?;
    if (quote != '\'' && quote != '"') || atom.len() < 2 || !atom.ends_with(quote) {
        return None;
    }
    let inner = &atom[quote.len_utf8()..atom.len() - quote.len_utf8()];
    if inner.contains(quote) {
        return None;
    }
    Some(inner.to_string())
}

fn matrix_key(atom: &str) -> Option<String> {
    let rest = atom.strip_prefix("matrix")?;
    if let Some(key) = rest.strip_prefix('.') {
        let key = key.trim();
        return is_matrix_key(key).then(|| key.to_string());
    }
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('[')?.trim_start();
    let quote = rest.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let rest = &rest[quote.len_utf8()..];
    let (key, rest) = rest.split_once(quote)?;
    let rest = rest.trim_start().strip_prefix(']')?.trim();
    if rest.is_empty() && is_matrix_key(key) {
        Some(key.to_string())
    } else {
        None
    }
}

fn is_matrix_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first == '_' || first.is_ascii_alphabetic() => {
            chars.all(|ch| ch == '_' || ch == '-' || ch.is_ascii_alphanumeric())
        }
        _ => false,
    }
}

fn split_or_chain(inner: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut quote: Option<char> = None;
    let mut chars = inner.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if let Some(open) = quote {
            if ch == open {
                quote = None;
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            continue;
        }
        if ch == '|' && chars.peek().is_some_and(|(_, next)| *next == '|') {
            parts.push(&inner[start..idx]);
            chars.next();
            start = idx + 2;
        }
    }
    parts.push(&inner[start..]);
    parts
}

fn runs_on_is_linux(spec: &str) -> bool {
    let lower = spec.to_ascii_lowercase();
    if lower.trim().is_empty() {
        return false;
    }
    let linuxish = lower.contains("ubuntu") || lower.contains("linux");
    let other = lower.contains("macos") || lower.contains("windows");
    linuxish && !other
}

fn value_mentions_secret(value: &str) -> bool {
    value.contains("secrets.") || value.contains("secrets[")
}

fn convert_workflow_steps(
    recipe: &mut Recipe,
    job_name: &str,
    wf_steps: &[WfStep],
    merged_env: &BTreeMap<String, String>,
    cell: &BTreeMap<String, String>,
) -> Vec<StepSpec> {
    let mut out = Vec::new();
    for (idx, st) in wf_steps.iter().enumerate() {
        let step_label = st
            .name
            .clone()
            .unwrap_or_else(|| format!("step-{}", idx + 1));
        let run = subst_env_shell(&subst_matrix_expr(st.run.as_deref().unwrap_or(""), cell));
        let with = subst_string_map(&st.with, cell);
        if step_needs_secret(st, &run, &with, merged_env, cell) {
            recipe.skip.push(SkipSpec {
                job: format!("{job_name}/{step_label}"),
                reason: "needs-secret".to_string(),
            });
            continue;
        }
        if let Some(uses) = &st.uses {
            handle_uses_step(recipe, job_name, &step_label, uses, &with);
            continue;
        }
        if st.run.is_some() {
            out.push(StepSpec {
                name: sanitize_slug(&step_label),
                run: run.trim().to_string(),
                network: false,
                timeout: None,
                allow_fail: false,
                env: exported_step_env(&st.env, cell),
            });
        }
    }
    out
}

fn subst_string_map(
    map: &BTreeMap<String, String>,
    cell: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    map.iter()
        .map(|(key, value)| (key.clone(), subst_matrix_expr(value, cell)))
        .collect()
}

fn exported_step_env(
    map: &BTreeMap<String, String>,
    cell: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    map.iter()
        .filter_map(|(key, value)| {
            let substituted = subst_matrix_expr(value, cell);
            if value_mentions_secret(value) || value_mentions_secret(&substituted) {
                None
            } else {
                Some((key.clone(), substituted))
            }
        })
        .collect()
}

fn step_needs_secret(
    st: &WfStep,
    run: &str,
    with: &BTreeMap<String, String>,
    merged_env: &BTreeMap<String, String>,
    cell: &BTreeMap<String, String>,
) -> bool {
    secret_in_step_fields(st, run, with)
        || reads_secret_env(st, run, with, merged_env, cell)
        || reads_secret_matrix(st, run, cell)
}

fn secret_in_step_fields(st: &WfStep, run: &str, with: &BTreeMap<String, String>) -> bool {
    value_mentions_secret(run)
        || st.run.as_deref().is_some_and(value_mentions_secret)
        || with.values().any(|value| value_mentions_secret(value))
        || st.with.values().any(|value| value_mentions_secret(value))
        || st.env.values().any(|value| value_mentions_secret(value))
}

fn reads_secret_env(
    st: &WfStep,
    run: &str,
    with: &BTreeMap<String, String>,
    merged_env: &BTreeMap<String, String>,
    cell: &BTreeMap<String, String>,
) -> bool {
    let original = st.run.as_deref().unwrap_or("");
    merged_env.iter().any(|(key, value)| {
        let substituted = subst_matrix_expr(value, cell);
        let secret = value_mentions_secret(value) || value_mentions_secret(&substituted);
        secret
            && (shell_var_used(run, key)
                || shell_var_used(original, key)
                || env_expr_used(original, key)
                || env_expr_in_fields(st, with, key)
                || st.env.contains_key(key))
    })
}

/// `${{ env.NAME }}` read by a `with:` input or a step `env:` value.
fn env_expr_in_fields(st: &WfStep, with: &BTreeMap<String, String>, key: &str) -> bool {
    st.with
        .values()
        .chain(with.values())
        .chain(st.env.values())
        .any(|value| env_expr_used(value, key))
}

fn reads_secret_matrix(st: &WfStep, run: &str, cell: &BTreeMap<String, String>) -> bool {
    let original = st.run.as_deref().unwrap_or("");
    cell.iter().any(|(key, value)| {
        if !value_mentions_secret(value) {
            return false;
        }
        let matrix_name = matrix_env_name(key);
        shell_var_used(run, &matrix_name)
            || shell_var_used(original, &matrix_name)
            || matrix_expr_used(original, key)
            || matrix_expr_used(run, key)
    })
}

fn env_expr_used(text: &str, name: &str) -> bool {
    braced_inner_matches(text, &format!("env.{name}"))
}

fn matrix_expr_used(text: &str, key: &str) -> bool {
    let dotted = format!("matrix.{key}");
    let single = format!("matrix['{key}']");
    let double = format!("matrix[\"{key}\"]");
    braced_any(text, &[dotted, single, double])
}

fn braced_inner_matches(text: &str, expect: &str) -> bool {
    braced_any(text, &[expect.to_string()])
}

fn braced_any(text: &str, needles: &[String]) -> bool {
    let mut rest = text;
    while let Some(start) = rest.find("${{") {
        let after = &rest[start + 3..];
        let Some(end) = after.find("}}") else {
            return false;
        };
        let inner = after[..end].replace(' ', "");
        if inner
            .split("||")
            .any(|part| needles.iter().any(|n| part == n))
        {
            return true;
        }
        rest = &after[end + 2..];
    }
    false
}

fn shell_var_used(text: &str, name: &str) -> bool {
    let needles = [format!("${name}"), format!("${{{name}")];
    needles.iter().any(|needle| var_needle_used(text, needle))
}

fn var_needle_used(text: &str, needle: &str) -> bool {
    let mut rest = text;
    while let Some(pos) = rest.find(needle) {
        let after = &rest[pos + needle.len()..];
        if after.chars().next().is_none_or(|ch| !is_ident_cont(ch)) {
            return true;
        }
        rest = &rest[pos + 1..];
    }
    false
}

fn is_ident_cont(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn handle_uses_step(
    recipe: &mut Recipe,
    job_name: &str,
    step_label: &str,
    uses: &str,
    with: &BTreeMap<String, String>,
) {
    let action = uses.split('@').next().unwrap_or(uses).trim();
    match action {
        "actions/checkout" | "actions/cache" | "actions/upload-artifact" => {}
        "actions/setup-python" => {
            if let Some(v) = with.get("python-version") {
                recipe
                    .tools
                    .insert("python".to_string(), ToolSpec::Version(v.clone()));
            }
        }
        "actions/setup-go" => {
            if let Some(f) = with.get("go-version-file") {
                recipe
                    .tools
                    .insert("go".to_string(), ToolSpec::FromFile { file: f.clone() });
            } else if let Some(v) = with.get("go-version") {
                recipe
                    .tools
                    .insert("go".to_string(), ToolSpec::Version(v.clone()));
            }
        }
        "actions/setup-node" => {
            if let Some(f) = with.get("node-version-file") {
                recipe
                    .tools
                    .insert("node".to_string(), ToolSpec::FromFile { file: f.clone() });
            } else if let Some(v) = with.get("node-version") {
                recipe
                    .tools
                    .insert("node".to_string(), ToolSpec::Version(v.clone()));
            }
        }
        "actions/setup-java" => {
            if let Some(v) = with.get("java-version") {
                recipe
                    .tools
                    .insert("java".to_string(), ToolSpec::Version(v.clone()));
            }
        }
        _ => {
            recipe.skip.push(SkipSpec {
                job: format!("{job_name}/{step_label}"),
                reason: format!("unsupported action: {action}"),
            });
        }
    }
}

fn yaml_key(line: &str) -> &str {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return "";
    }
    strip_yaml_comment(trimmed).trim()
}

fn parse_workflow_env(yaml: &str) -> BTreeMap<String, String> {
    let lines: Vec<&str> = yaml.lines().collect();
    let mut env = BTreeMap::new();
    let mut i = 0;
    while i < lines.len() {
        let key = yaml_key(lines[i]);
        if key.is_empty() {
            i += 1;
            continue;
        }
        if leading_spaces(lines[i]) != 0 {
            i += 1;
            continue;
        }
        if key == "env:" {
            i = parse_yaml_map(&lines, i + 1, 0, &mut env);
            continue;
        }
        if key == "jobs:" {
            i = skip_indented_block(&lines, i + 1, 0);
            continue;
        }
        i += 1;
    }
    env
}

fn skip_indented_block(lines: &[&str], mut i: usize, parent_indent: usize) -> usize {
    while i < lines.len() {
        if yaml_key(lines[i]).is_empty() {
            i += 1;
            continue;
        }
        if leading_spaces(lines[i]) <= parent_indent {
            break;
        }
        i += 1;
    }
    i
}

fn parse_workflow_jobs(yaml: &str) -> Vec<WfJob> {
    let lines: Vec<&str> = yaml.lines().collect();
    let mut i = 0;
    while i < lines.len() && yaml_key(lines[i]) != "jobs:" {
        i += 1;
    }
    if i >= lines.len() {
        return Vec::new();
    }
    let jobs_indent = leading_spaces(lines[i]);
    i += 1;
    let mut jobs = Vec::new();
    while i < lines.len() {
        let line = lines[i];
        let key = yaml_key(line);
        if key.is_empty() {
            i += 1;
            continue;
        }
        let ind = leading_spaces(line);
        if ind <= jobs_indent {
            break;
        }
        if let Some(job_id) = key.strip_suffix(':') {
            if job_id.is_empty() || job_id.contains(':') {
                i += 1;
                continue;
            }
            let job_indent = ind;
            i += 1;
            let (job, next_i) = parse_single_job(&lines, i, job_indent, job_id.trim());
            jobs.push(job);
            i = next_i;
        } else {
            i += 1;
        }
    }
    jobs
}

fn parse_single_job(lines: &[&str], mut i: usize, job_indent: usize, id: &str) -> (WfJob, usize) {
    let mut job = WfJob {
        id: id.to_string(),
        ..Default::default()
    };
    while i < lines.len() {
        let line = lines[i];
        let key = yaml_key(line);
        if key.is_empty() {
            i += 1;
            continue;
        }
        let ind = leading_spaces(line);
        if ind <= job_indent {
            break;
        }
        if let Some(val) = key.strip_prefix("runs-on:") {
            if val.trim().is_empty() {
                let (block, next) = parse_runs_on_block(lines, i + 1, ind);
                job.runs_on = block;
                i = next;
            } else {
                job.runs_on = unquote_yaml(val);
                i += 1;
            }
        } else if key == "env:" {
            i = parse_yaml_map(lines, i + 1, ind, &mut job.env);
        } else if key == "strategy:" {
            i = parse_strategy(lines, i + 1, ind, &mut job.matrix);
        } else if key == "steps:" {
            i = parse_steps(lines, i + 1, ind, &mut job.steps);
        } else {
            i += 1;
        }
    }
    (job, i)
}

fn parse_runs_on_block(lines: &[&str], mut i: usize, parent_indent: usize) -> (String, usize) {
    let mut parts = Vec::new();
    while i < lines.len() {
        let key = yaml_key(lines[i]);
        if key.is_empty() {
            i += 1;
            continue;
        }
        if leading_spaces(lines[i]) <= parent_indent {
            break;
        }
        if let Some(item) = key.strip_prefix("- ") {
            let item = unquote_yaml(item);
            if !item.is_empty() {
                parts.push(item);
            }
        } else if let Some((name, value)) = key.split_once(':') {
            parts.push(format!("{}: {}", name.trim(), unquote_yaml(value)));
        }
        i += 1;
    }
    (parts.join(","), i)
}

fn parse_yaml_map(
    lines: &[&str],
    mut i: usize,
    parent_indent: usize,
    out: &mut BTreeMap<String, String>,
) -> usize {
    while i < lines.len() {
        let line = lines[i];
        let key = yaml_key(line);
        if key.is_empty() {
            i += 1;
            continue;
        }
        if leading_spaces(line) <= parent_indent {
            break;
        }
        if let Some((k, v)) = key.split_once(':') {
            out.insert(k.trim().to_string(), unquote_yaml(v));
        }
        i += 1;
    }
    i
}

fn parse_strategy(
    lines: &[&str],
    mut i: usize,
    parent_indent: usize,
    matrix: &mut WfMatrix,
) -> usize {
    while i < lines.len() {
        let line = lines[i];
        let key = yaml_key(line);
        if key.is_empty() {
            i += 1;
            continue;
        }
        let ind = leading_spaces(line);
        if ind <= parent_indent {
            break;
        }
        if key == "matrix:" {
            i = parse_matrix(lines, i + 1, ind, matrix);
        } else {
            i += 1;
        }
    }
    i
}

fn parse_matrix(
    lines: &[&str],
    mut i: usize,
    matrix_indent: usize,
    matrix: &mut WfMatrix,
) -> usize {
    while i < lines.len() {
        let line = lines[i];
        let key_line = yaml_key(line);
        if key_line.is_empty() {
            i += 1;
            continue;
        }
        let ind = leading_spaces(line);
        if ind <= matrix_indent {
            break;
        }
        if let Some((k, v)) = key_line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key == "include" || key == "exclude" {
                let rows = if val.is_empty() {
                    let (rows, next_i) = parse_matrix_rows(lines, i + 1, ind);
                    i = next_i;
                    rows
                } else {
                    i += 1;
                    parse_inline_rows(val)
                };
                if key == "include" {
                    matrix.include = rows;
                } else {
                    matrix.exclude = rows;
                }
                continue;
            }
            if val.starts_with('[') && val.ends_with(']') {
                let items = flow_list_items(val);
                matrix.axes.insert(key.to_string(), items);
                i += 1;
            } else if val.is_empty() {
                let (items, next_i) = parse_yaml_list(lines, i + 1, ind);
                if !items.is_empty() {
                    matrix.axes.insert(key.to_string(), items);
                }
                i = next_i;
            } else {
                matrix.axes.insert(key.to_string(), vec![unquote_yaml(val)]);
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    i
}

fn flow_list_items(val: &str) -> Vec<String> {
    val[1..val.len() - 1]
        .split(',')
        .map(unquote_yaml)
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_matrix_rows(
    lines: &[&str],
    mut i: usize,
    parent_indent: usize,
) -> (Vec<BTreeMap<String, String>>, usize) {
    let mut rows = Vec::new();
    while i < lines.len() {
        let key = yaml_key(lines[i]);
        if key.is_empty() {
            i += 1;
            continue;
        }
        if leading_spaces(lines[i]) <= parent_indent {
            break;
        }
        let Some(rest) = key.strip_prefix("- ") else {
            break;
        };
        let mut row = BTreeMap::new();
        let item_indent = leading_spaces(lines[i]);
        if !rest.is_empty() {
            insert_yaml_kv(&mut row, rest);
        }
        i += 1;
        while i < lines.len() {
            let sub = yaml_key(lines[i]);
            if sub.is_empty() {
                i += 1;
                continue;
            }
            if leading_spaces(lines[i]) <= item_indent || sub.starts_with("- ") {
                break;
            }
            insert_yaml_kv(&mut row, sub);
            i += 1;
        }
        if !row.is_empty() {
            rows.push(row);
        }
    }
    (rows, i)
}

fn insert_yaml_kv(row: &mut BTreeMap<String, String>, text: &str) {
    let text = text.trim();
    if text.starts_with('{') && text.ends_with('}') && text.len() >= 2 {
        parse_flow_map(&text[1..text.len() - 1], row);
        return;
    }
    if let Some((key, value)) = text.split_once(':') {
        let key = key.trim();
        if !key.is_empty() {
            row.insert(key.to_string(), unquote_yaml(value));
        }
    }
}

fn parse_inline_rows(val: &str) -> Vec<BTreeMap<String, String>> {
    let val = val.trim();
    if let Some(inner) = val.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return parse_flow_row_list(inner);
    }
    if let Some(inner) = val.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        let mut row = BTreeMap::new();
        parse_flow_map(inner, &mut row);
        return if row.is_empty() {
            Vec::new()
        } else {
            vec![row]
        };
    }
    Vec::new()
}

fn parse_flow_row_list(inner: &str) -> Vec<BTreeMap<String, String>> {
    let mut rows = Vec::new();
    let mut depth = 0usize;
    let mut start: Option<usize> = None;
    for (idx, ch) in inner.char_indices() {
        match ch {
            '{' => {
                if depth == 0 {
                    start = Some(idx);
                }
                depth += 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    if let Some(open) = start {
                        let mut row = BTreeMap::new();
                        parse_flow_map(&inner[open + 1..idx], &mut row);
                        if !row.is_empty() {
                            rows.push(row);
                        }
                    }
                    start = None;
                }
            }
            _ => {}
        }
    }
    rows
}

fn parse_flow_map(body: &str, row: &mut BTreeMap<String, String>) {
    for part in body.split(',') {
        if let Some((key, value)) = part.split_once(':') {
            let key = key.trim();
            if !key.is_empty() {
                row.insert(key.to_string(), unquote_yaml(value));
            }
        }
    }
}

fn parse_yaml_list(lines: &[&str], mut i: usize, parent_indent: usize) -> (Vec<String>, usize) {
    let mut items = Vec::new();
    while i < lines.len() {
        let sub = yaml_key(lines[i]);
        if sub.is_empty() {
            i += 1;
            continue;
        }
        if leading_spaces(lines[i]) <= parent_indent {
            break;
        }
        if let Some(item) = sub.strip_prefix("- ") {
            items.push(unquote_yaml(item));
        }
        i += 1;
    }
    (items, i)
}

fn parse_steps(lines: &[&str], mut i: usize, steps_indent: usize, out: &mut Vec<WfStep>) -> usize {
    while i < lines.len() {
        let line = lines[i];
        let trimmed = yaml_key(line);
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        let ind = leading_spaces(line);
        if ind <= steps_indent {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("- ") {
            let (step, next_i) = parse_one_step(lines, i, ind, rest);
            out.push(step);
            i = next_i;
        } else {
            i += 1;
        }
    }
    i
}

fn parse_one_step(
    lines: &[&str],
    start: usize,
    item_indent: usize,
    first_rest: &str,
) -> (WfStep, usize) {
    let mut step = WfStep::default();
    let mut i = apply_step_kv(lines, start, item_indent, first_rest, &mut step);
    while i < lines.len() {
        let line = lines[i];
        let trimmed = yaml_key(line);
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        let ind = leading_spaces(line);
        if ind <= item_indent {
            break;
        }
        i = apply_step_kv(lines, i, ind, trimmed, &mut step);
    }
    (step, i)
}

fn apply_step_kv(
    lines: &[&str],
    idx: usize,
    kv_indent: usize,
    text: &str,
    step: &mut WfStep,
) -> usize {
    let text = yaml_key(text);
    if text.is_empty() {
        return idx + 1;
    }
    if let Some(v) = text.strip_prefix("name:") {
        step.name = Some(unquote_yaml(v));
        return idx + 1;
    }
    if let Some(v) = text.strip_prefix("uses:") {
        step.uses = Some(unquote_yaml(v));
        return idx + 1;
    }
    if let Some(v) = text.strip_prefix("run:") {
        let val = v.trim();
        if val == "|" || val == "|-" || val == ">" || val == ">-" {
            let (block, next_i) = collect_yaml_block(lines, idx + 1, kv_indent);
            step.run = Some(block);
            return next_i;
        }
        step.run = Some(unquote_yaml(val));
        return idx + 1;
    }
    if text == "with:" {
        return parse_yaml_map(lines, idx + 1, kv_indent, &mut step.with);
    }
    if text == "env:" {
        return parse_yaml_map(lines, idx + 1, kv_indent, &mut step.env);
    }
    idx + 1
}

fn collect_yaml_block(lines: &[&str], mut i: usize, key_indent: usize) -> (String, usize) {
    let mut block_lines = Vec::new();
    let mut block_indent: Option<usize> = None;
    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            block_lines.push(String::new());
            i += 1;
            continue;
        }
        let ind = leading_spaces(line);
        if ind <= key_indent {
            break;
        }
        let base = *block_indent.get_or_insert(ind);
        let strip = base.min(ind);
        block_lines.push(line.get(strip..).unwrap_or("").to_string());
        i += 1;
    }
    (block_lines.join("\n").trim_end().to_string(), i)
}

fn leading_spaces(s: &str) -> usize {
    s.bytes().take_while(|&b| b == b' ').count()
}

fn unquote_yaml(raw: &str) -> String {
    let trimmed = strip_yaml_comment(raw.trim());
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        return trimmed[1..trimmed.len() - 1].to_string();
    }
    trimmed.to_string()
}

fn strip_yaml_comment(s: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let bytes = s.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'#' if !in_single && !in_double && (idx == 0 || bytes[idx - 1] == b' ') => {
                return s[..idx].trim_end();
            }
            _ => {}
        }
    }
    s
}

// ---------------------------------------------------------------------------
// Request staging & ci-run.sh generation
// ---------------------------------------------------------------------------

struct RequestOpts {
    repo_dir: PathBuf,
    sha: String,
    out: PathBuf,
    base: Option<String>,
    branch: String,
    repo: Option<String>,
    recipe: Option<PathBuf>,
    siblings: Vec<String>,
    standards: Option<PathBuf>,
    kit: Option<PathBuf>,
    max_part_mb: u64,
    override_dir: PathBuf,
}

struct StagedSibling {
    name: String,
    sha: String,
    tree: String,
    /// The commit that the runner's clone must have.
    base: String,
    /// The commits after `base`. `None` when `base` is the commit itself.
    bundle_file: Option<String>,
}

/// The standards of a repository. A bundle that the caller names is copied and
/// has none of this.
struct StagedStandards {
    repo: String,
    sha: String,
    base: String,
    bundled: bool,
}

struct OutCleanup {
    path: PathBuf,
    armed: bool,
}

impl Drop for OutCleanup {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

struct SiblingArg {
    name: String,
    path: PathBuf,
}

fn cmd_request(opts: RequestOpts) -> Result<i32, CmdErr> {
    if opts.max_part_mb == 0 {
        return Err(CmdErr::new(EXIT_USAGE, "--max-part-mb must be > 0"));
    }
    let opts = absolutize_request(opts)?;
    let siblings = parse_sibling_args(&opts.siblings)?;
    let full_sha = resolve_sha(&opts.repo_dir, &opts.sha)?;
    let base = request_base(&opts, &full_sha)?;
    let (work_repo, target_sha, _kit_tmp) = match &opts.kit {
        Some(kit_dir) => prepare_preland_kit(&opts.repo_dir, &full_sha, kit_dir)?,
        None => (opts.repo_dir.clone(), full_sha, None),
    };
    let tree = gitutil::tree_of(&work_repo, &target_sha)
        .ok_or_else(|| CmdErr::new(EXIT_USAGE, format!("tree not found for {target_sha}")))?;
    let patch_id = compute_patch_id(&work_repo, &target_sha);
    let repo_slug = opts
        .repo
        .clone()
        .unwrap_or_else(|| derive_repo_slug(&opts.repo_dir));
    let resolved = load_request_recipe(&opts, &work_repo, &target_sha, &repo_slug)?;
    if resolved
        .recipe
        .standards
        .as_ref()
        .is_some_and(|s| s.required)
        && opts.standards.is_none()
    {
        return Err(CmdErr::new(EXIT_USAGE, "recipe requires --standards"));
    }
    let pinned = pin_and_scan_siblings(&work_repo, &target_sha, &resolved.recipe, &siblings)?;
    let tags = tags::resolve(&resolved.recipe.tag, &work_repo, &target_sha, &pinned)?;
    scan_reachable_tokens(&work_repo, &target_sha)?;
    if let Some(std_path) = &opts.standards {
        scan_standards_source(std_path)?;
    }

    let created_out = !opts.out.exists();
    fs::create_dir_all(&opts.out)
        .map_err(|e| CmdErr::new(EXIT_USAGE, format!("mkdir {}: {e}", opts.out.display())))?;
    let mut cleanup = OutCleanup {
        path: opts.out.clone(),
        armed: created_out,
    };

    tags::write_annotations(&opts.out, &tags)?;
    let bundle_path = opts.out.join("repo.bundle");
    let bundled = create_bundle(&work_repo, &target_sha, &base, &bundle_path)?;
    let split_parts = if bundled {
        split_bundle_if_needed(&bundle_path, opts.max_part_mb)?
    } else {
        0
    };

    let mut staged_siblings = Vec::new();
    for sib in &pinned {
        staged_siblings.push(stage_sibling(&sib.name, &sib.path, &sib.sha, &opts.out)?);
    }

    let standards = match &opts.standards {
        Some(std_path) => stage_standards(std_path, &opts.out)?,
        None => None,
    };

    fs::write(opts.out.join("recipe.toml"), &resolved.toml_text)
        .map_err(|e| CmdErr::new(EXIT_USAGE, format!("write recipe.toml: {e}")))?;
    let recipe_sha256 = sha256_hex(resolved.toml_text.as_bytes());

    let nonce = random_hex_16();
    let created = now_rfc3339();
    let runner_script = generate_ci_run_sh(
        &resolved.recipe,
        resolved.source,
        &recipe_sha256,
        &repo_slug,
        &opts.branch,
        &target_sha,
        &base,
        &tree,
        &patch_id,
        &nonce,
        split_parts > 0,
        &staged_siblings,
        &tags,
    );
    let runner_path = opts.out.join("ci-run.sh");
    fs::write(&runner_path, &runner_script)
        .map_err(|e| CmdErr::new(EXIT_USAGE, format!("write ci-run.sh: {e}")))?;
    set_executable(&runner_path)?;
    let runner_sha256 = sha256_hex(runner_script.as_bytes());

    let request_json = render_request_json(
        &repo_slug,
        &opts.branch,
        &target_sha,
        &base,
        &tree,
        &patch_id,
        &nonce,
        &created,
        resolved.source,
        &recipe_sha256,
        &runner_sha256,
        &resolved.recipe.timeout,
        &staged_siblings,
        &tags,
        standards.as_ref(),
    );
    fs::write(opts.out.join("request.json"), &request_json)
        .map_err(|e| CmdErr::new(EXIT_USAGE, format!("write request.json: {e}")))?;

    let request_md = render_request_md(
        &repo_slug,
        &opts.branch,
        &target_sha,
        &base,
        &tree,
        &nonce,
        &resolved.recipe.timeout,
        &staged_siblings,
        &tags,
        opts.standards.is_some().then_some(standards.as_ref()),
    );
    fs::write(opts.out.join("REQUEST.md"), &request_md)
        .map_err(|e| CmdErr::new(EXIT_USAGE, format!("write REQUEST.md: {e}")))?;

    scan_dir_secrets(&opts.out, &[])?;
    write_sha256sums(&opts.out)?;
    cleanup.armed = false;
    Ok(EXIT_PASS)
}

fn prepare_preland_kit(
    repo_dir: &Path,
    base_sha: &str,
    kit_dir: &Path,
) -> Result<(PathBuf, String, Option<tempfile::TempDir>), CmdErr> {
    let mbox = kit_dir.join("series.mbox");
    if !mbox.is_file() {
        return Err(CmdErr::new(
            EXIT_USAGE,
            format!("kit series.mbox not found in {}", kit_dir.display()),
        ));
    }
    let tmp = tempfile::tempdir().map_err(|e| CmdErr::new(EXIT_USAGE, format!("tempdir: {e}")))?;
    let clone_dir = tmp.path().join("repo");
    let src = repo_dir
        .to_str()
        .ok_or_else(|| CmdErr::new(EXIT_USAGE, "non-utf8 repo path"))?;
    let dst = clone_dir
        .to_str()
        .ok_or_else(|| CmdErr::new(EXIT_USAGE, "non-utf8 temp path"))?;
    let out = gitutil::git(tmp.path(), &["clone", "-q", src, dst]);
    if out.status != 0 {
        return Err(CmdErr::new(
            EXIT_USAGE,
            format!("git clone failed: {}", out.stderr),
        ));
    }
    let co = gitutil::git(&clone_dir, &["checkout", "-q", "--detach", base_sha]);
    if co.status != 0 {
        return Err(CmdErr::new(
            EXIT_USAGE,
            format!("git checkout failed: {}", co.stderr),
        ));
    }
    let mbox_str = utf8_path(&mbox)?;
    let author = gitutil::ok(repo_dir, &["log", "-1", "--format=%an", base_sha])
        .unwrap_or_else(|| "kitline".to_string());
    let email = gitutil::ok(repo_dir, &["log", "-1", "--format=%ae", base_sha])
        .unwrap_or_else(|| "kitline@localhost".to_string());
    let name_cfg = format!("user.name={author}");
    let email_cfg = format!("user.email={email}");
    let am = gitutil::git(
        &clone_dir,
        &[
            "-c",
            "commit.gpgsign=false",
            "-c",
            &name_cfg,
            "-c",
            &email_cfg,
            "am",
            "-3",
            "--committer-date-is-author-date",
            &mbox_str,
        ],
    );
    if am.status != 0 {
        return Err(CmdErr::new(
            EXIT_USAGE,
            format!("git am -3 failed: {}", am.stderr),
        ));
    }
    let head = resolve_sha(&clone_dir, "HEAD")?;
    Ok((clone_dir, head, Some(tmp)))
}

fn utf8_path(path: &Path) -> Result<String, CmdErr> {
    path.to_str()
        .map(ToString::to_string)
        .ok_or_else(|| CmdErr::new(EXIT_USAGE, format!("non-utf8 path {}", path.display())))
}

fn git_must(dir: &Path, args: &[&str], what: &str) -> Result<(), CmdErr> {
    let out = gitutil::git(dir, args);
    if out.status == 0 {
        return Ok(());
    }
    Err(CmdErr::new(
        EXIT_USAGE,
        format!("{what} failed: {}", out.stderr.trim()),
    ))
}

/// The commit that the runner's clone must have. It is computed in the caller's
/// repository: a kit is applied in a clone whose `origin` is that repository.
fn request_base(opts: &RequestOpts, sha: &str) -> Result<String, CmdErr> {
    if let Some(spec) = &opts.base {
        let given = resolve_sha(&opts.repo_dir, spec)?;
        return merge_base(&opts.repo_dir, &given, sha).ok_or_else(|| {
            CmdErr::new(
                EXIT_USAGE,
                format!("--base {spec} shares no history with {sha}"),
            )
        });
    }
    let (name, tip) = trunk_tip(&opts.repo_dir, &[&opts.branch]).ok_or_else(|| {
        CmdErr::new(
            EXIT_USAGE,
            format!(
                "no base for the bundle: {} has no origin/HEAD and no origin/{}. \
                 Pass --base REV with a commit that the runner's clone has",
                opts.repo_dir.display(),
                opts.branch
            ),
        )
    })?;
    merge_base(&opts.repo_dir, &tip, sha).ok_or_else(|| {
        CmdErr::new(
            EXIT_USAGE,
            format!(
                "no base for the bundle: {name} shares no history with {sha}. \
                 Pass --base REV with a commit that the runner's clone has"
            ),
        )
    })
}

/// The base of a sibling or of the standards. With no trunk it is the commit
/// itself, so the runner's clone must have that.
fn side_base(what: &str, repo: &Path, sha: &str) -> String {
    if let Some(base) =
        trunk_tip(repo, &["main", "master"]).and_then(|(_, tip)| merge_base(repo, &tip, sha))
    {
        return base;
    }
    eprintln!("note: {what} has no trunk to bundle from; the runner's clone must have {sha}");
    sha.to_string()
}

/// The default branch of `origin` as this clone last saw it, or the first of
/// `branches` that `origin` has.
/// A bare clone has the default branch as its own HEAD.
fn trunk_tip(repo: &Path, branches: &[&str]) -> Option<(String, String)> {
    let mut names = vec!["origin/HEAD".to_string()];
    names.extend(branches.iter().map(|name| format!("origin/{name}")));
    for name in names {
        if let Some(tip) = gitutil::rev(repo, &format!("refs/remotes/{name}^{{commit}}")) {
            return Some((name, tip));
        }
    }
    let bare = gitutil::ok(repo, &["rev-parse", "--is-bare-repository"])?;
    if bare != "true" {
        return None;
    }
    gitutil::rev(repo, "HEAD^{commit}").map(|tip| ("HEAD".to_string(), tip))
}

fn merge_base(repo: &Path, a: &str, b: &str) -> Option<String> {
    let out = git_as_packed(repo, &["merge-base", "--end-of-options", a, b]);
    let sha = out.stdout.trim();
    (out.status == 0 && !sha.is_empty()).then(|| sha.to_string())
}

/// Bundle the commits after `base` up to `sha`, as `HEAD`. Writes nothing and
/// returns false when `base` is `sha`.
fn create_bundle(repo_dir: &Path, sha: &str, base: &str, out_file: &Path) -> Result<bool, CmdErr> {
    if base == sha {
        return Ok(false);
    }
    let tmp = tempfile::tempdir().map_err(|e| CmdErr::new(EXIT_USAGE, format!("tempdir: {e}")))?;
    let clone_dir = tmp.path().join("src");
    let src = utf8_path(repo_dir)?;
    let dst = utf8_path(&clone_dir)?;
    git_must(
        tmp.path(),
        &["clone", "-q", "--shared", "--no-checkout", &src, &dst],
        "git clone",
    )?;
    git_must(
        &clone_dir,
        &["checkout", "-q", "--detach", sha],
        "git checkout",
    )?;
    let _ = gitutil::git(&clone_dir, &["remote", "remove", "origin"]);
    let out_str = utf8_path(out_file)?;
    git_must(
        &clone_dir,
        &["bundle", "create", &out_str, "HEAD", &format!("^{base}")],
        "git bundle create",
    )?;
    git_must(
        &clone_dir,
        &["bundle", "verify", &out_str],
        "git bundle verify",
    )?;
    reject_bundle_config(out_file)?;
    let got = bundle_head(out_file).map_err(|e| CmdErr::new(EXIT_USAGE, e))?;
    if got != sha {
        return Err(CmdErr::new(
            EXIT_USAGE,
            format!("bundle HEAD {got} != requested {sha}"),
        ));
    }
    Ok(true)
}

/// The commit that a bundle carries as `HEAD`. Works without the commits that
/// the bundle builds on.
fn bundle_head(bundle: &Path) -> Result<String, String> {
    // git runs in the directory of the bundle, where a relative path is wrong.
    let path =
        std::path::absolute(bundle).map_err(|e| format!("bundle {}: {e}", bundle.display()))?;
    let dir = path.parent().unwrap_or(Path::new("/"));
    let out = gitutil::git(
        dir,
        &["bundle", "list-heads", &path.to_string_lossy(), "HEAD"],
    );
    out.stdout
        .split_whitespace()
        .next()
        .filter(|_| out.status == 0)
        .map(str::to_string)
        .ok_or_else(|| {
            let detail = out.stderr.trim();
            format!("bundle {} has no HEAD {detail}", bundle.display())
                .trim_end()
                .to_string()
        })
}

fn reject_bundle_config(path: &Path) -> Result<(), CmdErr> {
    let data = fs::read(path).map_err(|e| CmdErr::new(EXIT_USAGE, format!("read bundle: {e}")))?;
    let end = data
        .windows(2)
        .position(|w| w == b"\n\n")
        .unwrap_or(data.len());
    let header = String::from_utf8_lossy(&data[..end.min(data.len())]);
    // A `-COMMIT SUBJECT` line names a commit that the bundle builds on.
    let header: String = header
        .split_inclusive('\n')
        .filter(|line| !line.starts_with('-'))
        .collect();
    if header.contains("[remote ") || header.contains("[core]") || header.contains("url =") {
        return Err(CmdErr::new(
            EXIT_USAGE,
            "bundle header contains git config or a remote",
        ));
    }
    Ok(())
}

fn git_object_output(dir: &Path, args: &[&str]) -> std::io::Result<kitline_core::TimedOutput> {
    let mut cmd = gitutil::git_cmd(dir);
    cmd.env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_GRAFT_FILE", "/dev/null")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    kitline_core::wait_output_with_timeout(cmd.spawn()?, None, kitline_core::git_timeout(), "git")
}

fn git_as_packed(dir: &Path, args: &[&str]) -> gitutil::GitOut {
    match git_object_output(dir, args) {
        Ok(out) => gitutil::GitOut {
            status: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        },
        Err(err) => gitutil::GitOut {
            status: 1,
            stdout: String::new(),
            stderr: err.to_string(),
        },
    }
}

fn scan_reachable_tokens(repo: &Path, sha: &str) -> Result<(), CmdErr> {
    let listing = git_as_packed(repo, &["rev-list", "--objects", "--end-of-options", sha]);
    if listing.status != 0 || listing.stdout.trim().is_empty() {
        return Err(CmdErr::new(EXIT_POLICY, "object listing failed"));
    }
    let mut oids = Vec::new();
    let mut paths: BTreeMap<String, String> = BTreeMap::new();
    for line in listing.stdout.lines() {
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(2, ' ');
        let oid = parts.next().unwrap_or("");
        if oid.len() < 4 || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(CmdErr::new(EXIT_POLICY, "object listing failed"));
        }
        if let Some(path) = parts.next() {
            if let Some(hit) = scan_for_secrets(path, &[]) {
                return Err(token_located(&hit, path));
            }
            paths.insert(oid.to_string(), path.to_string());
        }
        oids.push(oid.to_string());
    }
    for oid in &oids {
        let obj = git_as_packed(repo, &["cat-file", "-p", "--end-of-options", oid]);
        if obj.status != 0 {
            return Err(CmdErr::new(EXIT_POLICY, "object listing failed"));
        }
        if let Some(hit) = scan_for_secrets(&obj.stdout, &[]) {
            let place = paths.get(oid).map(String::as_str).unwrap_or(oid.as_str());
            return Err(token_located(&hit, place));
        }
    }
    Ok(())
}

fn token_located(hit: &str, place: &str) -> CmdErr {
    let shown = if scan_for_secrets(place, &[]).is_some() {
        "reachable object"
    } else {
        place
    };
    CmdErr::new(
        EXIT_POLICY,
        format!("token-shaped string ({hit}) in {shown}"),
    )
}

fn split_bundle_if_needed(bundle: &Path, max_part_mb: u64) -> Result<usize, CmdErr> {
    let max_bytes = max_part_mb.saturating_mul(1024 * 1024);
    let meta =
        fs::metadata(bundle).map_err(|e| CmdErr::new(EXIT_USAGE, format!("stat bundle: {e}")))?;
    if meta.len() <= max_bytes {
        return Ok(0);
    }
    let data =
        fs::read(bundle).map_err(|e| CmdErr::new(EXIT_USAGE, format!("read bundle: {e}")))?;
    let chunk = max_bytes as usize;
    let part_count = data.chunks(chunk).len();
    let mut parts = 0;
    for (idx, slice) in data.chunks(chunk).enumerate() {
        let part_path = bundle_part_name(bundle, idx, part_count);
        fs::write(&part_path, slice)
            .map_err(|e| CmdErr::new(EXIT_USAGE, format!("write part: {e}")))?;
        parts += 1;
    }
    fs::remove_file(bundle)
        .map_err(|e| CmdErr::new(EXIT_USAGE, format!("remove unsplit bundle: {e}")))?;
    Ok(parts)
}

fn stage_sibling(
    name: &str,
    path: &Path,
    sha: &str,
    out_dir: &Path,
) -> Result<StagedSibling, CmdErr> {
    let clean = sanitize_slug(name);
    let sha = sha.to_string();
    let tree = gitutil::tree_of(path, &sha)
        .ok_or_else(|| CmdErr::new(EXIT_USAGE, format!("sibling {name} tree missing")))?;
    let base = side_base(&format!("sibling {name}"), path, &sha);
    let bundle_file = format!("sibling-{clean}.bundle");
    let bundled = create_bundle(path, &sha, &base, &out_dir.join(&bundle_file))?;
    Ok(StagedSibling {
        name: clean,
        sha,
        tree,
        base,
        bundle_file: bundled.then_some(bundle_file),
    })
}

fn stage_standards(src: &Path, out_dir: &Path) -> Result<Option<StagedStandards>, CmdErr> {
    let dst = out_dir.join("standards.bundle");
    if src.is_file() {
        fs::copy(src, &dst)
            .map_err(|e| CmdErr::new(EXIT_USAGE, format!("copy standards bundle: {e}")))?;
        return Ok(None);
    }
    let sha = resolve_sha(src, "HEAD")?;
    let base = side_base("the standards repository", src, &sha);
    let bundled = create_bundle(src, &sha, &base, &dst)?;
    Ok(Some(StagedStandards {
        repo: derive_repo_slug(src),
        sha,
        base,
        bundled,
    }))
}

fn compute_patch_id(repo_dir: &Path, sha: &str) -> String {
    let diff = gitutil::git(repo_dir, &["diff-tree", "-p", "--root", sha]);
    if diff.status != 0 || diff.stdout.is_empty() {
        return String::new();
    }
    let mut cmd = kitline_core::gitenv::command();
    cmd.args(["patch-id", "--stable"])
        .current_dir(repo_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return String::new();
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(diff.stdout.as_bytes());
    }
    let Ok(out) = child.wait_with_output() else {
        return String::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string()
}

fn derive_repo_slug(repo_dir: &Path) -> String {
    if let Some(url) = gitutil::ok(repo_dir, &["remote", "get-url", "origin"]) {
        if let Some(slug) = slug_from_remote_url(url.trim()) {
            return slug;
        }
    }
    directory_slug(repo_dir)
}

fn directory_slug(repo_dir: &Path) -> String {
    let Some(name) = repo_dir.file_name().and_then(|s| s.to_str()) else {
        return "repo".to_string();
    };
    let name = name.strip_suffix(".git").unwrap_or(name);
    if slug_is_safe(name) {
        name.to_string()
    } else {
        "repo".to_string()
    }
}

fn slug_from_remote_url(url: &str) -> Option<String> {
    let path = remote_repo_path(url)?;
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() < 2 {
        return None;
    }
    let slug = format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]);
    slug_is_safe(&slug).then_some(slug)
}

fn remote_repo_path(url: &str) -> Option<String> {
    if let Some((_, rest)) = url.split_once("://") {
        let rest = match rest.rsplit_once('@') {
            Some((_, hostpath)) => hostpath,
            None => rest,
        };
        let path = rest.split_once('/')?.1;
        return Some(path.to_string());
    }
    if url.contains('@') && url.contains(':') {
        return Some(url.split_once(':')?.1.to_string());
    }
    None
}

fn slug_is_safe(slug: &str) -> bool {
    !slug.is_empty()
        && !slug.contains('@')
        && !slug.contains(':')
        && !slug.contains(' ')
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
}

fn bundle_part_name(bundle: &Path, idx: usize, parts: usize) -> PathBuf {
    let width = parts.to_string().len().max(2);
    bundle.with_extension(format!("bundle.part{idx:0width$}"))
}

fn absolutize_request(mut opts: RequestOpts) -> Result<RequestOpts, CmdErr> {
    opts.repo_dir = absolute_existing(&opts.repo_dir)?;
    opts.out = absolute_lexical(&opts.out)?;
    opts.override_dir = absolute_lexical(&opts.override_dir)?;
    if let Some(path) = opts.recipe.as_mut() {
        *path = absolute_existing(path)?;
    }
    if let Some(path) = opts.kit.as_mut() {
        *path = absolute_existing(path)?;
    }
    if let Some(path) = opts.standards.as_mut() {
        *path = absolute_existing(path)?;
    }
    Ok(opts)
}

fn absolute_existing(path: &Path) -> Result<PathBuf, CmdErr> {
    fs::canonicalize(path)
        .map_err(|e| CmdErr::new(EXIT_USAGE, format!("path {}: {e}", path.display())))
}

fn absolute_lexical(path: &Path) -> Result<PathBuf, CmdErr> {
    std::path::absolute(path)
        .map_err(|e| CmdErr::new(EXIT_USAGE, format!("path {}: {e}", path.display())))
}

fn parse_sibling_args(specs: &[String]) -> Result<Vec<SiblingArg>, CmdErr> {
    let mut out = Vec::new();
    for spec in specs {
        let Some((name, path)) = spec.split_once('=') else {
            return Err(CmdErr::new(EXIT_USAGE, "--sibling must be NAME=PATH"));
        };
        if name.is_empty() || path.is_empty() {
            return Err(CmdErr::new(EXIT_USAGE, "--sibling must be NAME=PATH"));
        }
        let path = absolute_existing(Path::new(path))
            .map_err(|_| CmdErr::new(EXIT_USAGE, "--sibling path does not exist"))?;
        out.push(SiblingArg {
            name: name.to_string(),
            path,
        });
    }
    Ok(out)
}

struct PinnedSibling {
    name: String,
    path: PathBuf,
    sha: String,
}

fn load_request_recipe(
    opts: &RequestOpts,
    work_repo: &Path,
    target_sha: &str,
    repo_slug: &str,
) -> Result<ResolvedRecipe, CmdErr> {
    if let Some(path) = &opts.recipe {
        let raw = fs::read_to_string(path)
            .map_err(|e| CmdErr::new(EXIT_USAGE, format!("read {}: {e}", path.display())))?;
        let recipe = parse_recipe_toml(&raw)?;
        return Ok(ResolvedRecipe {
            source: "override",
            recipe,
            toml_text: raw,
        });
    }
    resolve_recipe(
        work_repo,
        target_sha,
        false,
        Some(repo_slug),
        &opts.override_dir,
    )
}

fn pin_and_scan_siblings(
    repo: &Path,
    sha: &str,
    recipe: &Recipe,
    siblings: &[SiblingArg],
) -> Result<Vec<PinnedSibling>, CmdErr> {
    let mut pinned = Vec::new();
    for sib in siblings {
        let rev = resolve_sibling_rev(repo, sha, recipe, &sib.name)?;
        let resolved = resolve_sha(&sib.path, &rev)
            .map_err(|_| CmdErr::new(EXIT_USAGE, format!("sibling {} rev not found", sib.name)))?;
        scan_reachable_tokens(&sib.path, &resolved)?;
        pinned.push(PinnedSibling {
            name: sib.name.clone(),
            path: sib.path.clone(),
            sha: resolved,
        });
    }
    Ok(pinned)
}

fn resolve_sibling_rev(
    repo: &Path,
    sha: &str,
    recipe: &Recipe,
    name: &str,
) -> Result<String, CmdErr> {
    let Some(spec) = recipe.sibling.iter().find(|s| s.name == name) else {
        return Ok("HEAD".to_string());
    };
    let rev = spec.rev.trim();
    if rev.is_empty() {
        return Ok("HEAD".to_string());
    }
    if let Some(file) = rev.strip_prefix("pin:") {
        let text = git_show_file(repo, sha, file)
            .ok_or_else(|| CmdErr::new(EXIT_USAGE, format!("sibling {name} pin file missing")))?;
        return extract_pin_rev(&text, &spec.repo)
            .ok_or_else(|| CmdErr::new(EXIT_USAGE, format!("sibling {name} pin not found")));
    }
    Ok(rev.to_string())
}

fn extract_pin_rev(text: &str, repo: &str) -> Option<String> {
    let pos = find_repo_name(text, repo)?;
    let window = pin_window(text, pos, repo.len())?;
    for marker in ["rev = \"", "rev=\"", "rev = '", "rev='"] {
        if let Some(value) = quoted_after(window, marker) {
            if !value.is_empty() && !value.chars().any(char::is_whitespace) {
                return Some(value);
            }
        }
    }
    None
}

/// The text that can hold the pin for the name at `pos`: from the start of
/// that line, so a `rev` written before the name counts, to the next table
/// header or blank line, and at most 800 bytes past the name.
fn pin_window(text: &str, pos: usize, name_len: usize) -> Option<&str> {
    let start = text[..pos].rfind('\n').map_or(0, |n| n + 1);
    let after = pos.saturating_add(name_len);
    let mut end = after.saturating_add(800).min(text.len());
    while end > after && !text.is_char_boundary(end) {
        end -= 1;
    }
    let tail = text.get(after..end)?;
    let stop = ["\n[", "\n\n"]
        .iter()
        .filter_map(|marker| tail.find(marker))
        .min();
    text.get(start..stop.map_or(end, |n| after + n))
}

fn find_repo_name(text: &str, repo: &str) -> Option<usize> {
    if repo.is_empty() {
        return None;
    }
    let mut from = 0;
    while from < text.len() {
        let rel = text[from..].find(repo)?;
        let pos = from + rel;
        if repo_name_bounds(text, repo, pos) {
            return Some(pos);
        }
        from = pos + repo.len();
        if from < text.len() && !text.is_char_boundary(from) {
            from = text[pos..]
                .chars()
                .next()
                .map(|ch| pos + ch.len_utf8())
                .unwrap_or(text.len());
        }
    }
    None
}

fn repo_name_bounds(text: &str, repo: &str, pos: usize) -> bool {
    if pos > 0 {
        let Some(before) = text[..pos].chars().next_back() else {
            return false;
        };
        if is_repo_name_char(before) {
            return false;
        }
    }
    let after = &text[pos + repo.len()..];
    if let Some(rest) = after.strip_prefix(".git") {
        return rest.chars().next().is_none_or(|ch| !is_repo_name_char(ch));
    }
    after.chars().next().is_none_or(|ch| !is_repo_name_char(ch))
}

fn is_repo_name_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.'
}

fn quoted_after(text: &str, marker: &str) -> Option<String> {
    let rest = &text[text.find(marker)? + marker.len()..];
    let quote = marker.chars().next_back()?;
    let end = rest.find(quote)?;
    Some(rest[..end].to_string())
}

fn scan_standards_source(src: &Path) -> Result<(), CmdErr> {
    if src.is_file() {
        return scan_standards_bundle(src);
    }
    let sha = resolve_sha(src, "HEAD")?;
    scan_reachable_tokens(src, &sha)
}

fn scan_standards_bundle(src: &Path) -> Result<(), CmdErr> {
    let needs = gitutil::bundle_prereqs(src);
    if !needs.is_empty() {
        return Err(CmdErr::new(
            EXIT_USAGE,
            format!(
                "standards bundle {} builds on {}, which is not in it. \
                 Pass the standards repository instead",
                src.display(),
                needs.join(" ")
            ),
        ));
    }
    let tmp = tempfile::tempdir().map_err(|_| CmdErr::new(EXIT_POLICY, "object listing failed"))?;
    let dst = tmp.path().join("std");
    let src_s = utf8_path(src).map_err(|_| CmdErr::new(EXIT_POLICY, "object listing failed"))?;
    let dst_s = utf8_path(&dst).map_err(|_| CmdErr::new(EXIT_POLICY, "object listing failed"))?;
    let clone = gitutil::git(tmp.path(), &["clone", "-q", &src_s, &dst_s]);
    if clone.status != 0 {
        return Err(CmdErr::new(EXIT_POLICY, "object listing failed"));
    }
    let sha =
        resolve_sha(&dst, "HEAD").map_err(|_| CmdErr::new(EXIT_POLICY, "object listing failed"))?;
    scan_reachable_tokens(&dst, &sha)
}

fn timeout_secs(spec: &str) -> u64 {
    let spec = spec.trim();
    let (digits, mult) = if let Some(rest) = spec.strip_suffix('h') {
        (rest, 3600)
    } else if let Some(rest) = spec.strip_suffix('m') {
        (rest, 60)
    } else if let Some(rest) = spec.strip_suffix('s') {
        (rest, 1)
    } else {
        (spec, 1)
    };
    digits
        .trim()
        .parse::<u64>()
        .unwrap_or(0)
        .saturating_mul(mult)
}

fn shell_ident(raw: &str) -> bool {
    let mut chars = raw.chars();
    match chars.next() {
        Some(first) if first == '_' || first.is_ascii_alphabetic() => {
            chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
        }
        _ => false,
    }
}

fn step_shell_cmd(step: &StepSpec) -> String {
    if step.env.is_empty() {
        return step.run.clone();
    }
    let mut parts = Vec::new();
    for (key, value) in &step.env {
        parts.push(format!("{key}={}", sh_quote(value)));
    }
    parts.push(step.run.clone());
    parts.join(" ")
}

fn json_escape(text: &str) -> String {
    let mut out = String::new();
    write_json_str(text, &mut out);
    out
}

fn skipped_jobs_json(recipe: &Recipe) -> String {
    let items: Vec<JsonValue> = recipe
        .skip
        .iter()
        .map(|skip| {
            let mut obj = BTreeMap::new();
            obj.insert("name".to_string(), JsonValue::Str(skip.job.clone()));
            obj.insert("reason".to_string(), JsonValue::Str(skip.reason.clone()));
            JsonValue::Object(obj)
        })
        .collect();
    json_stringify(&JsonValue::Array(items))
}

#[allow(clippy::too_many_arguments)]
fn generate_ci_run_sh(
    recipe: &Recipe,
    recipe_source: &str,
    recipe_sha256: &str,
    repo: &str,
    branch: &str,
    sha: &str,
    base: &str,
    tree: &str,
    patch_id: &str,
    nonce: &str,
    is_split: bool,
    siblings: &[StagedSibling],
    tags: &[tags::Tag],
) -> String {
    let mut s = String::new();
    s.push_str(include_str_runner_head());
    s.push_str(&format!("REPO={}\n", sh_quote(repo)));
    s.push_str(&format!("BRANCH={}\n", sh_quote(branch)));
    s.push_str(&format!("TARGET_SHA={}\n", sh_quote(sha)));
    s.push_str(&format!("BASE_SHA={}\n", sh_quote(base)));
    s.push_str(&format!("EXPECTED_TREE={}\n", sh_quote(tree)));
    s.push_str(&format!("PATCH_ID={}\n", sh_quote(patch_id)));
    s.push_str(&format!("NONCE={}\n", sh_quote(nonce)));
    s.push_str(&format!("RECIPE_SOURCE={}\n", sh_quote(recipe_source)));
    s.push_str(&format!("RECIPE_SHA256={}\n", sh_quote(recipe_sha256)));
    s.push_str(&format!(
        "SKIPPED_JSON={}\n",
        sh_quote(&skipped_jobs_json(recipe))
    ));
    s.push_str(include_str_runner_fetch());
    if base == sha {
        s.push_str("BUNDLE=\n");
    } else if is_split {
        s.push_str("find \"$STAGE_DIR\" -name 'repo.bundle.part*' -type f");
        s.push_str(" | LC_ALL=C sort | while IFS= read -r part; do cat \"$part\"; done");
        s.push_str(" > \"$WORK_DIR/repo.bundle\"\n");
        s.push_str("BUNDLE=\"$WORK_DIR/repo.bundle\"\n");
    } else {
        s.push_str("BUNDLE=\"$STAGE_DIR/repo.bundle\"\n");
    }
    s.push_str(include_str_runner_clone());
    s.push_str(": > \"$WORK_DIR/siblings.tsv\"\n");
    for sib in siblings {
        emit_sibling_clone(&mut s, sib);
    }
    tags::emit(&mut s, tags);
    s.push_str("cd \"$WORK_DIR/repo\"\n");
    s.push_str(include_str_run_step());
    s.push_str(": > \"$WORK_DIR/steps.tsv\"\n");
    s.push_str("OVERALL=PASS\n");
    s.push_str("INFRA=false\n");
    let fallback = timeout_secs(&recipe.timeout);
    for job in &recipe.job {
        for (key, value) in &job.env {
            if shell_ident(key) {
                s.push_str(&format!("export {key}={}\n", sh_quote(value)));
            }
        }
        for step in &job.step {
            emit_step_call(&mut s, job, step, fallback);
        }
    }
    s.push_str(include_str_runner_epilogue());
    s
}

fn include_str_runner_head() -> &'static str {
    r#"#!/bin/sh
set -eu
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_CONFIG_NOSYSTEM=1
export GIT_TERMINAL_PROMPT=0
unset GIT_DIR || true
unset GIT_WORK_TREE || true
unset GIT_INDEX_FILE || true
STAGE_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
OUT_DIR=${1:-$PWD/out}
WORK_DIR=$(mktemp -d)
trap 'rm -rf "$WORK_DIR"' EXIT
"#
}

fn include_str_runner_fetch() -> &'static str {
    r#"REPO_CLONE=${2:-}
if [ -z "$REPO_CLONE" ]; then
  echo "usage: sh ci-run.sh OUT_DIR CLONE [NAME=SIBLING_CLONE]..." >&2
  echo "CLONE is a clone of $REPO that has commit $BASE_SHA" >&2
  exit 2
fi
shift 2
# fetch_commit LABEL CLONE BASE BUNDLE COMMIT DEST: check COMMIT out in DEST.
# BASE comes from CLONE, the commits after it from BUNDLE, if there is one.
fetch_commit() {
  from=$2
  if [ -d "$from" ]; then
    from=$(CDPATH= cd -- "$from" && pwd)
  fi
  git init -q "$6"
  if ! git -C "$6" fetch -q --no-tags -- "$from" "$3:refs/kitline/base"; then
    echo "$1: cannot take commit $3 from $2" >&2
    echo "$1: the clone must have commit $3. Fetch it there and run again." >&2
    exit 2
  fi
  if [ -n "$4" ]; then
    git -C "$6" fetch -q --no-tags "$4" HEAD:refs/kitline/head
  fi
  git -C "$6" checkout -q --detach "$5"
}
# sibling_clone NAME ARGS...: the clone that ARGS give for NAME.
sibling_clone() {
  want=$1
  shift
  for pair in "$@"; do
    case "$pair" in
      "$want"=*) printf '%s\n' "${pair#*=}"; return ;;
    esac
  done
}
mkdir -p "$OUT_DIR/logs"
OUT_DIR=$(CDPATH= cd -- "$OUT_DIR" && pwd)
"#
}

fn include_str_runner_clone() -> &'static str {
    r#"REQ_SHA256=$(sha256sum "$STAGE_DIR/request.json" | awk '{print $1}')
STARTED=$(date -u +%Y-%m-%dT%H:%M:%SZ)
fetch_commit "$REPO" "$REPO_CLONE" "$BASE_SHA" "$BUNDLE" "$TARGET_SHA" "$WORK_DIR/repo"
ACTUAL_TREE=$(git -C "$WORK_DIR/repo" rev-parse 'HEAD^{tree}')
if [ "$ACTUAL_TREE" != "$EXPECTED_TREE" ]; then
  echo "tree mismatch: $ACTUAL_TREE != $EXPECTED_TREE" >&2
  exit 2
fi
"#
}

fn emit_sibling_clone(out: &mut String, sib: &StagedSibling) {
    let bundle = match &sib.bundle_file {
        Some(file) => format!("$STAGE_DIR/{file}"),
        None => String::new(),
    };
    let dest = format!("$WORK_DIR/sibling-{}", sib.name);
    let (name, base, sha) = (&sib.name, &sib.base, &sib.sha);
    out.push_str(&format!("SIB_CLONE=$(sibling_clone {name} \"$@\")\n"));
    out.push_str(&format!(
        "if [ -z \"$SIB_CLONE\" ]; then\n  \
         echo \"sibling {name}: pass {name}=CLONE with a clone that has commit {base}\" >&2\n  \
         exit 2\nfi\n"
    ));
    out.push_str(&format!(
        "fetch_commit \"sibling {name}\" \"$SIB_CLONE\" {base} \"{bundle}\" {sha} \"{dest}\"\n"
    ));
    out.push_str(&format!("SIB_SHA=$(git -C \"{dest}\" rev-parse HEAD)\n"));
    out.push_str(&format!(
        "SIB_TREE=$(git -C \"{dest}\" rev-parse 'HEAD^{{tree}}')\n"
    ));
    out.push_str(&format!(
        "printf '%s\\t%s\\t%s\\n' {} \"$SIB_SHA\" \"$SIB_TREE\" >> \"$WORK_DIR/siblings.tsv\"\n",
        sh_quote(&sib.name)
    ));
}

fn emit_step_call(out: &mut String, job: &JobSpec, step: &StepSpec, fallback: u64) {
    let step_id = format!("{}/{}", job.name, step.name);
    let secs = step
        .timeout
        .as_deref()
        .map(timeout_secs)
        .filter(|n| *n > 0)
        .unwrap_or(fallback);
    let cmd = step_shell_cmd(step);
    let cmd_json = json_escape(&cmd);
    out.push_str("run_step ");
    out.push_str(&sh_quote(&step_id));
    out.push(' ');
    out.push_str(&sh_quote(&job.name));
    out.push(' ');
    out.push_str(&sh_quote(&step.name));
    out.push(' ');
    out.push_str(&sh_quote(&cmd));
    out.push(' ');
    out.push_str(if step.allow_fail { "true" } else { "false" });
    out.push(' ');
    out.push_str(&sh_quote(&cmd_json));
    out.push(' ');
    out.push_str(&secs.to_string());
    out.push('\n');
}

fn include_str_run_step() -> &'static str {
    r#"collect_tree() {
  (
    ps -eo pid=,ppid=,pgid=,sid= 2>/dev/null ||
      ps -eo pid=,ppid=,pgid= 2>/dev/null
  ) | awk -v root="$1" -v grp="$2" -v me="$$" '
    { kids[$2] = kids[$2] " " $1; pg[$1] = $3; sid[$1] = $4; ids[NR] = $1 }
    function walk(p,   a, n, i) {
      if (p in done) return
      done[p] = 1
      n = split(kids[p], a, " ")
      for (i = 1; i <= n; i++) {
        if (a[i] != "") walk(a[i])
      }
      print p
    }
    END {
      self_pg = pg[me]
      self_sid = sid[me]
      walk(root)
      if (grp != "") {
        for (j = 1; j <= NR; j++) {
          id = ids[j]
          in_pg = (pg[id] == grp && grp != self_pg)
          in_sid = (sid[id] == grp && grp != self_sid)
          if (in_pg || in_sid) walk(id)
        }
      }
    }
  '
}
live_pids() {
  ps -eo pid=,stat= 2>/dev/null | awk -v list="$1" '
    BEGIN { n = split(list, a, " "); for (i = 1; i <= n; i++) want[a[i]] = 1 }
    ($1 in want) && $2 !~ /^Z/ { print $1 }
  '
}
leaf_pids() {
  ps -eo pid=,ppid= 2>/dev/null | awk -v list="$1" '
    BEGIN { n = split(list, a, " "); for (i = 1; i <= n; i++) want[a[i]] = 1 }
    ($1 in want) { here[$1] = 1; if ($2 in want) parent[$2] = 1 }
    END { for (p in here) if (!(p in parent)) print p }
  '
}
st_own() {
  case "$1" in
    ""|0|1|$$) return 0 ;;
  esac
  return 1
}
FROZEN=" "
freeze_new() {
  st_fresh=1
  for st_p in $(collect_tree "$1" "$2"); do
    if st_own "$st_p"; then
      continue
    fi
    case "$FROZEN" in
      *" $st_p "*) ;;
      *)
        if kill -s STOP "$st_p" 2>/dev/null; then
          FROZEN="$FROZEN$st_p "
          st_fresh=0
        fi
        ;;
    esac
  done
  return "$st_fresh"
}
freeze_tree() {
  st_n=0
  while freeze_new "$1" "$2"; do
    st_n=$((st_n + 1))
    if [ "$st_n" -ge 50 ]; then
      break
    fi
  done
}
st_group_kill() {
  st_grp=$1
  if [ -z "$st_grp" ]; then
    return 0
  fi
  st_self=$(ps -o pgid= -p $$ 2>/dev/null | awk 'NR==1{print $1}')
  if [ -n "$st_self" ] && [ "$st_grp" = "$st_self" ]; then
    return 0
  fi
  kill -s KILL -- "-$st_grp" 2>/dev/null || true
}
stop_tree() {
  FROZEN=" "
  freeze_tree "$1" "$2"
  st_leaves=$(leaf_pids "$FROZEN")
  for st_p in $st_leaves; do
    if st_own "$st_p"; then
      continue
    fi
    kill -s TERM "$st_p" 2>/dev/null || true
    kill -s CONT "$st_p" 2>/dev/null || true
  done
  st_i=0
  while [ "$st_i" -lt 10 ]; do
    freeze_new "$1" "$2" || true
    if [ -z "$(live_pids "$st_leaves")" ]; then
      break
    fi
    sleep 0.1
    st_i=$((st_i + 1))
  done
  freeze_tree "$1" "$2"
  for st_p in $FROZEN; do
    if st_own "$st_p"; then
      continue
    fi
    kill -s KILL "$st_p" 2>/dev/null || true
  done
  st_group_kill "$2"
  st_i=0
  while [ "$st_i" -lt 30 ]; do
    st_left=$(live_pids "$(collect_tree "$1" "$2")")
    if [ -z "$st_left" ]; then
      break
    fi
    freeze_new "$1" "$2" || true
    for st_p in $st_left; do
      if st_own "$st_p"; then
        continue
      fi
      kill -s KILL "$st_p" 2>/dev/null || true
    done
    st_group_kill "$2"
    sleep 0.1
    st_i=$((st_i + 1))
  done
  return 0
}
run_step() {
  step_id=$1
  job=$2
  name=$3
  cmd=$4
  af=$5
  cmd_json=$6
  secs=$7
  slug=$(printf '%s' "$step_id" | tr '/ ' '--')
  log_rel="logs/${slug}.log"
  log_abs="$OUT_DIR/$log_rel"
  tmp_log="$WORK_DIR/log-${slug}.tmp"
  flag=""
  printf '=== agent-ci step=%s tree=%s sha=%s ===\n' \
    "$step_id" "$ACTUAL_TREE" "$TARGET_SHA" > "$tmp_log"
  t0=$(date +%s%3N 2>/dev/null || expr "$(date +%s)" '*' 1000)
  set +e
  if [ "$secs" -gt 0 ]; then
    flag="$WORK_DIR/to-$slug"
    rm -f "$flag"
    step_grp=""
    if command -v setsid >/dev/null 2>&1; then
      setsid sh -c "$cmd" >> "$tmp_log" 2>&1 &
      cpid=$!
      step_grp=$cpid
    elif command -v perl >/dev/null 2>&1; then
      perl -e 'use POSIX (); POSIX::setsid(); exec @ARGV or exit 127' \
        sh -c "$cmd" >> "$tmp_log" 2>&1 &
      cpid=$!
      step_grp=$cpid
    else
      sh -c "$cmd" >> "$tmp_log" 2>&1 &
      cpid=$!
    fi
    (
      exec >/dev/null 2>&1 </dev/null
      set +e
      sleep "$secs"
      status=$?
      if [ "$status" -eq 0 ]; then
        : > "$flag"
        stop_tree "$cpid" "$step_grp"
      fi
    ) &
    kpid=$!
    trap 'stop_tree "$kpid" ""; stop_tree "$cpid" "$step_grp"; exit 130' INT TERM HUP
    wait "$cpid"
    rc=$?
    trap - INT TERM HUP
    if [ -f "$flag" ]; then
      wait "$kpid" 2>/dev/null || true
      rc=124
    else
      stop_tree "$kpid" ""
      wait "$kpid" 2>/dev/null || true
    fi
  else
    sh -c "$cmd" >> "$tmp_log" 2>&1
    rc=$?
  fi
  set -e
  cp "$tmp_log" "$log_abs"
  t1=$(date +%s%3N 2>/dev/null || expr "$(date +%s)" '*' 1000)
  dur=$((t1 - t0))
  if [ "$dur" -lt 0 ]; then
    dur=0
  fi
  if [ -n "$flag" ] && [ -f "$flag" ]; then
    st=timeout
  elif [ "$rc" -eq 0 ]; then
    st=pass
  else
    st=fail
  fi
  if [ "$st" = timeout ] && [ "$af" != true ]; then
    OVERALL=ERROR
    INFRA=true
  elif [ "$st" = fail ] && [ "$af" != true ] && [ "$OVERALL" != ERROR ]; then
    OVERALL=FAIL
  fi
  lsha=$(sha256sum "$log_abs" | awk '{print $1}')
  lbytes=$(wc -c < "$log_abs" | tr -d ' ')
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
    "$step_id" "$job" "$name" "$st" "$rc" "$dur" "$log_rel" "$lsha" "$lbytes" \
    "$cmd_json" >> "$WORK_DIR/steps.tsv"
}
"#
}

fn include_str_runner_epilogue() -> &'static str {
    r#"FINISHED=$(date -u +%Y-%m-%dT%H:%M:%SZ)
OS_NAME=$(uname -s)
if [ -r /etc/os-release ]; then
  OS_NAME=$(awk -F= '/^PRETTY_NAME=/{gsub(/"/,"",$2); print $2; exit}' /etc/os-release)
fi
KERNEL=$(uname -r)
ARCH=$(uname -m)
CPUS=$(getconf _NPROCESSORS_ONLN 2>/dev/null | tr -d '[:space:]' || echo 1)
if [ -z "$CPUS" ]; then
  CPUS=1
fi
MEM_MB=0
if [ -r /proc/meminfo ]; then
  MEM_MB=$(awk '/MemTotal:/ {print int($2/1024); exit}' /proc/meminfo)
fi
AGENT_MODEL=${AGENT_MODEL:-unknown}
AGENT_RUN_ID=${AGENT_RUN_ID:-}
: > "$WORK_DIR/tools.tsv"
if command -v python3 >/dev/null 2>&1; then
  ver=$(python3 --version 2>/dev/null | awk 'NR==1{print; exit}' || true)
  if [ -n "$ver" ]; then
    printf '%s\t%s\n' python "$ver" >> "$WORK_DIR/tools.tsv"
  fi
fi
awk \
  -v started="$STARTED" -v finished="$FINISHED" -v overall="$OVERALL" -v infra="$INFRA" \
  -v repo="$REPO" -v branch="$BRANCH" -v sha="$TARGET_SHA" -v tree="$ACTUAL_TREE" \
  -v patch_id="$PATCH_ID" -v nonce="$NONCE" -v req_sha="$REQ_SHA256" \
  -v rec_src="$RECIPE_SOURCE" -v rec_sha="$RECIPE_SHA256" \
  -v os_name="$OS_NAME" -v kernel="$KERNEL" -v arch="$ARCH" -v cpus="$CPUS" \
  -v mem_mb="$MEM_MB" -v skipped="$SKIPPED_JSON" -v model="$AGENT_MODEL" \
  -v run_id="$AGENT_RUN_ID" -v out_dir="$OUT_DIR" \
  -v steps_tsv="$WORK_DIR/steps.tsv" -v sib_tsv="$WORK_DIR/siblings.tsv" \
  -v tools_tsv="$WORK_DIR/tools.tsv" \
  -f - > "$OUT_DIR/report.json" <<'KITLINE_AWK'
function jesc(s,    i, c, o, n) {
  o = ""
  n = length(s)
  for (i = 1; i <= n; i++) {
    c = substr(s, i, 1)
    if (c == "\\") o = o "\\\\"
    else if (c == "\"") o = o "\\\""
    else if (c == "\t") o = o "\\t"
    else if (c == "\r") o = o "\\r"
    else o = o c
  }
  return o
}
function tail_json(path,    line, n, i, start, out) {
  n = 0
  while ((getline line < path) > 0) {
    n++
    lines[n] = line
  }
  close(path)
  start = 1
  if (n > 40) start = n - 39
  out = "["
  for (i = start; i <= n; i++) {
    if (i > start) out = out ","
    out = out "\"" jesc(lines[i]) "\""
  }
  delete lines
  out = out "]"
  return out
}
function read_sibs(    line, p, first, out) {
  out = "["
  first = 1
  while ((getline line < sib_tsv) > 0) {
    split(line, p, "\t")
    if (first) first = 0; else out = out ","
    out = out "{\"name\":\"" jesc(p[1]) "\",\"sha\":\"" jesc(p[2]) "\",\"tree\":\"" jesc(p[3]) "\"}"
  }
  close(sib_tsv)
  return out "]"
}
function read_tools(    line, p, first, out) {
  out = "{"
  first = 1
  while ((getline line < tools_tsv) > 0) {
    split(line, p, "\t")
    if (first) first = 0; else out = out ","
    out = out "\"" jesc(p[1]) "\":\"" jesc(p[2]) "\""
  }
  close(tools_tsv)
  return out "}"
}
function read_steps(    line, p, first, out, logpath) {
  out = "["
  first = 1
  while ((getline line < steps_tsv) > 0) {
    split(line, p, "\t")
    if (first) first = 0; else out = out ","
    logpath = out_dir "/" p[7]
    out = out "{\"id\":\"" jesc(p[1]) "\",\"job\":\"" jesc(p[2]) "\",\"name\":\"" jesc(p[3]) "\""
    out = out ",\"cmd\":" p[10]
    out = out ",\"status\":\"" jesc(p[4]) "\",\"exit\":" p[5] ",\"duration_ms\":" p[6]
    out = out ",\"log\":\"" jesc(p[7]) "\",\"log_sha256\":\"" jesc(p[8]) "\""
    out = out ",\"log_bytes\":" p[9] ",\"tail\":" tail_json(logpath) ",\"skip_reason\":null}"
  }
  close(steps_tsv)
  return out "]"
}
BEGIN {
  printf "{\n"
  printf "  \"schema\": \"kitline.report/1\",\n"
  printf "  \"nonce\": \"%s\",\n", jesc(nonce)
  printf "  \"request_sha256\": \"%s\",\n", jesc(req_sha)
  printf "  \"repo\": \"%s\",\n", jesc(repo)
  printf "  \"branch\": \"%s\",\n", jesc(branch)
  printf "  \"sha\": \"%s\",\n", jesc(sha)
  printf "  \"tree\": \"%s\",\n", jesc(tree)
  printf "  \"patch_id\": \"%s\",\n", jesc(patch_id)
  printf "  \"recipe\": {\"source\": \"%s\", \"sha256\": \"%s\"},\n", jesc(rec_src), jesc(rec_sha)
  printf "  \"agent\": {\"model\": \"%s\", \"run_id\": \"%s\"},\n", jesc(model), jesc(run_id)
  printf "  \"started\": \"%s\",\n", jesc(started)
  printf "  \"finished\": \"%s\",\n", jesc(finished)
  printf "  \"env\": {\"os\": \"%s\", \"kernel\": \"%s\", ", jesc(os_name), jesc(kernel)
  printf "\"arch\": \"%s\", \"cpus\": %s, \"mem_mb\": %s, ", jesc(arch), cpus, mem_mb
  printf "\"network\": \"public-registries-only\"},\n"
  printf "  \"toolchain\": %s,\n", read_tools()
  printf "  \"siblings\": %s,\n", read_sibs()
  printf "  \"steps\": %s,\n", read_steps()
  printf "  \"skipped_jobs\": %s,\n", skipped
  printf "  \"overall\": \"%s\",\n", jesc(overall)
  printf "  \"infra_failure\": %s\n", infra
  printf "}\n"
}
KITLINE_AWK
(
  cd "$OUT_DIR"
  find . -type f ! -name SHA256SUMS -print | sed 's|^\./||' | LC_ALL=C sort > "$WORK_DIR/files.list"
  : > SHA256SUMS
  while IFS= read -r rel; do
    [ -n "$rel" ] || continue
    sha256sum "$rel"
  done < "$WORK_DIR/files.list" > SHA256SUMS
)
"#
}

#[allow(clippy::too_many_arguments)]
fn render_request_json(
    repo: &str,
    branch: &str,
    sha: &str,
    base: &str,
    tree: &str,
    patch_id: &str,
    nonce: &str,
    created: &str,
    recipe_source: &str,
    recipe_sha256: &str,
    runner_sha256: &str,
    timeout: &str,
    siblings: &[StagedSibling],
    tags: &[tags::Tag],
    standards: Option<&StagedStandards>,
) -> String {
    let mut sib_arr = Vec::new();
    for s in siblings {
        let mut obj = BTreeMap::new();
        obj.insert("name".to_string(), JsonValue::Str(s.name.clone()));
        obj.insert("sha".to_string(), JsonValue::Str(s.sha.clone()));
        obj.insert("tree".to_string(), JsonValue::Str(s.tree.clone()));
        obj.insert("base".to_string(), JsonValue::Str(s.base.clone()));
        if let Some(file) = &s.bundle_file {
            obj.insert("bundle".to_string(), JsonValue::Str(file.clone()));
        }
        sib_arr.push(JsonValue::Object(obj));
    }
    let mut root = BTreeMap::new();
    root.insert("schema".to_string(), JsonValue::Str(SCHEMA_V1.to_string()));
    root.insert("repo".to_string(), JsonValue::Str(repo.to_string()));
    root.insert("branch".to_string(), JsonValue::Str(branch.to_string()));
    root.insert("sha".to_string(), JsonValue::Str(sha.to_string()));
    root.insert("base".to_string(), JsonValue::Str(base.to_string()));
    root.insert("tree".to_string(), JsonValue::Str(tree.to_string()));
    root.insert("patch_id".to_string(), JsonValue::Str(patch_id.to_string()));
    root.insert("nonce".to_string(), JsonValue::Str(nonce.to_string()));
    root.insert("created".to_string(), JsonValue::Str(created.to_string()));
    root.insert(
        "recipe_source".to_string(),
        JsonValue::Str(recipe_source.to_string()),
    );
    root.insert(
        "recipe_sha256".to_string(),
        JsonValue::Str(recipe_sha256.to_string()),
    );
    root.insert(
        "runner_sha256".to_string(),
        JsonValue::Str(runner_sha256.to_string()),
    );
    root.insert("timeout".to_string(), JsonValue::Str(timeout.to_string()));
    root.insert("siblings".to_string(), JsonValue::Array(sib_arr));
    if !tags.is_empty() {
        root.insert(
            "tags".to_string(),
            JsonValue::Array(tags.iter().map(tags::Tag::json).collect()),
        );
    }
    if let Some(std) = standards {
        let mut obj = BTreeMap::new();
        obj.insert("repo".to_string(), JsonValue::Str(std.repo.clone()));
        obj.insert("sha".to_string(), JsonValue::Str(std.sha.clone()));
        obj.insert("base".to_string(), JsonValue::Str(std.base.clone()));
        root.insert("standards".to_string(), JsonValue::Object(obj));
    }
    format!("{}\n", json_stringify(&JsonValue::Object(root)))
}

#[allow(clippy::too_many_arguments)]
fn render_request_md(
    repo: &str,
    branch: &str,
    sha: &str,
    base: &str,
    tree: &str,
    nonce: &str,
    timeout: &str,
    siblings: &[StagedSibling],
    tags: &[tags::Tag],
    // `Some(None)` is a standards bundle that the caller gave.
    standards: Option<Option<&StagedStandards>>,
) -> String {
    let pairs: String = siblings
        .iter()
        .map(|s| format!(" {}=<clone>", s.name))
        .collect();
    let mut out = format!(
        "# Agent CI Request\n\n\
         - Repo: `{repo}`\n\
         - Branch: `{branch}`\n\
         - SHA: `{sha}`\n\
         - Base: `{base}`\n\
         - Tree: `{tree}`\n\
         - Nonce: `{nonce}`\n\
         - Timeout: `{timeout}`\n\n\
         ## Clones\n\n\
         The request does not hold whole repositories. It needs these clones:\n\n\
         - {}\n",
        clone_line(&format!("`{repo}`"), sha, base, "repo.bundle")
    );
    for s in siblings {
        let file = s.bundle_file.as_deref().unwrap_or_default();
        out.push_str(&format!(
            "- {}\n",
            clone_line(&format!("sibling `{}`", s.name), &s.sha, &s.base, file)
        ));
    }
    if !tags.is_empty() {
        out.push_str("\nThe runner restores the exact tags listed in `request.json`.\n");
    }
    if let Some(Some(std)) = standards {
        let what = format!("for the review, the standards `{}`", std.repo);
        out.push_str(&format!(
            "- {}\n",
            clone_line(&what, &std.sha, &std.base, "standards.bundle")
        ));
    }
    out.push_str(&format!(
        "\n## Rules\n\n\
         1. Verify `SHA256SUMS` before running `sh ci-run.sh <out-dir> <clone>{pairs}`.\n\
         2. Do not edit repository sources or change the recipe.\n\
         3. No credentials are provided; use public package registries only.\n\
         4. Write `REPORT.md` summarizing any failure cause; set `infra_failure: true` \
            only for infrastructure failures.\n"
    ));
    let source = match standards {
        None => return out,
        Some(None) => "`standards.bundle`".to_string(),
        Some(Some(std)) if std.bundled => format!(
            "commit `{}` of `{}` (`standards.bundle` holds the commits after `{}`)",
            std.sha, std.repo, std.base
        ),
        Some(Some(std)) => format!("commit `{}` of `{}`", std.sha, std.repo),
    };
    out.push_str(&format!(
        "5. Review the commit diff against {source} and include a Standards \
         section in `REPORT.md` and `report.json`.\n"
    ));
    out
}

fn clone_line(what: &str, sha: &str, base: &str, bundle: &str) -> String {
    if base == sha {
        format!("{what}, with commit `{base}`.")
    } else {
        format!("{what}, with commit `{base}`. `{bundle}` holds the commits after it.")
    }
}

fn write_sha256sums(dir: &Path) -> Result<(), CmdErr> {
    let mut names = Vec::new();
    collect_relative_files(dir, dir, &mut names)?;
    names.sort();
    let mut body = String::new();
    for rel in names {
        if rel == "SHA256SUMS" {
            continue;
        }
        let bytes = fs::read(dir.join(&rel))
            .map_err(|e| CmdErr::new(EXIT_USAGE, format!("read {rel}: {e}")))?;
        body.push_str(&format!("{}  {rel}\n", sha256_hex(&bytes)));
    }
    fs::write(dir.join("SHA256SUMS"), body)
        .map_err(|e| CmdErr::new(EXIT_USAGE, format!("write SHA256SUMS: {e}")))
}

fn collect_relative_files(base: &Path, cur: &Path, out: &mut Vec<String>) -> Result<(), CmdErr> {
    let entries = fs::read_dir(cur)
        .map_err(|e| CmdErr::new(EXIT_INVALID, format!("readdir {}: {e}", cur.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| CmdErr::new(EXIT_INVALID, format!("entry: {e}")))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| CmdErr::new(EXIT_INVALID, format!("stat {}: {e}", path.display())))?;
        let kind = meta.file_type();
        if kind.is_symlink() {
            return Err(CmdErr::new(
                EXIT_INVALID,
                format!("{} is a symlink", path.display()),
            ));
        }
        if kind.is_dir() {
            collect_relative_files(base, &path, out)?;
        } else if kind.is_file() {
            let rel = path
                .strip_prefix(base)
                .map_err(|e| CmdErr::new(EXIT_INVALID, format!("strip_prefix: {e}")))?;
            out.push(rel.to_string_lossy().replace('\\', "/"));
        } else {
            return Err(CmdErr::new(
                EXIT_INVALID,
                format!("{} is not a regular file", path.display()),
            ));
        }
    }
    Ok(())
}

fn read_regular_file(root: &Path, rel: &str) -> Result<Vec<u8>, CmdErr> {
    check_safe_rel_path(rel)?;
    let root = fs::canonicalize(root)
        .map_err(|e| CmdErr::new(EXIT_INVALID, format!("report dir: {e}")))?;
    let mut cur = root.clone();
    for comp in Path::new(rel).components() {
        let std::path::Component::Normal(name) = comp else {
            return Err(CmdErr::new(EXIT_INVALID, format!("unsafe path {rel}")));
        };
        cur.push(name);
        reject_symlink(&cur, rel)?;
    }
    require_regular_file(&cur, rel)?;
    let canon =
        fs::canonicalize(&cur).map_err(|e| CmdErr::new(EXIT_INVALID, format!("{rel}: {e}")))?;
    if !canon.starts_with(&root) {
        return Err(CmdErr::new(
            EXIT_INVALID,
            format!("{rel} escapes the report directory"),
        ));
    }
    fs::read(&cur).map_err(|e| CmdErr::new(EXIT_INVALID, format!("read {rel}: {e}")))
}

fn reject_symlink(path: &Path, rel: &str) -> Result<(), CmdErr> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| CmdErr::new(EXIT_INVALID, format!("SHA256SUMS file {rel}: {e}")))?;
    if meta.file_type().is_symlink() {
        return Err(CmdErr::new(
            EXIT_INVALID,
            format!("{rel} passes through a symlink"),
        ));
    }
    Ok(())
}

fn require_regular_file(path: &Path, label: &str) -> Result<(), CmdErr> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| CmdErr::new(EXIT_INVALID, format!("{label}: {e}")))?;
    let kind = meta.file_type();
    if kind.is_symlink() || !kind.is_file() {
        return Err(CmdErr::new(
            EXIT_INVALID,
            format!("{label} is not a regular file"),
        ));
    }
    Ok(())
}

fn log_lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines
}

fn check_step_status(id: &str, status: &str, exit: i64) -> Result<(), CmdErr> {
    match status {
        "pass" if exit == 0 => Ok(()),
        "fail" | "timeout" if exit != 0 => Ok(()),
        "skip" => Ok(()),
        "pass" | "fail" | "timeout" => Err(CmdErr::new(
            EXIT_INVALID,
            format!("step {id} status {status} does not match exit {exit}"),
        )),
        _ => Err(CmdErr::new(
            EXIT_INVALID,
            format!("step {id} has unknown status {status}"),
        )),
    }
}

fn sum_step_durations(steps: &[VerifiedStep]) -> Result<i64, CmdErr> {
    const MAX_STEP_MS: i64 = 7 * 24 * 60 * 60 * 1000;
    let mut total = 0i64;
    for step in steps {
        if step.duration_ms < 0 {
            return Err(CmdErr::new(
                EXIT_INVALID,
                format!("step {} duration_ms is negative", step.id),
            ));
        }
        if step.duration_ms > MAX_STEP_MS {
            return Err(CmdErr::new(
                EXIT_INVALID,
                format!("step {} duration_ms is absurd", step.id),
            ));
        }
        total = total.saturating_add(step.duration_ms);
    }
    Ok(total)
}

// ---------------------------------------------------------------------------
// Report verification
// ---------------------------------------------------------------------------

struct VerifiedReport {
    repo: String,
    branch: String,
    sha: String,
    tree: String,
    overall: String,
    infra_failure: bool,
    steps: Vec<VerifiedStep>,
    skipped_jobs: Vec<(String, String)>,
    agent_model: String,
    duration_secs: i64,
    env_summary: String,
    toolchain_summary: String,
    standards_summary: Option<String>,
    logs_repo: Option<String>,
}

struct VerifiedStep {
    id: String,
    status: String,
    cmd: String,
    exit: i64,
    duration_ms: i64,
    log: String,
    allow_fail: bool,
}

fn cmd_verify(
    out_dir: &Path,
    request_dir: Option<&Path>,
    repo_path: Option<&Path>,
    as_json: bool,
    strict: bool,
) -> Result<i32, CmdErr> {
    let verified = verify_report(out_dir, request_dir, repo_path, strict, &[])?;
    let code = overall_exit_code(&verified.overall, verified.infra_failure);
    if as_json {
        let mut obj = BTreeMap::new();
        obj.insert("valid".to_string(), JsonValue::Bool(true));
        obj.insert("repo".to_string(), JsonValue::Str(verified.repo.clone()));
        obj.insert("sha".to_string(), JsonValue::Str(verified.sha.clone()));
        obj.insert("tree".to_string(), JsonValue::Str(verified.tree.clone()));
        obj.insert(
            "overall".to_string(),
            JsonValue::Str(verified.overall.clone()),
        );
        obj.insert(
            "infra_failure".to_string(),
            JsonValue::Bool(verified.infra_failure),
        );
        obj.insert("exit_code".to_string(), JsonValue::Int(i64::from(code)));
        println!("{}", render_checked_json(&JsonValue::Object(obj), &[])?);
    } else {
        let passed = verified.steps.iter().filter(|s| s.status == "pass").count();
        println!(
            "{} {} {} ({}/{} steps)",
            verified.overall,
            short_sha(&verified.sha),
            verified.repo,
            passed,
            verified.steps.len()
        );
    }
    Ok(code)
}

fn overall_exit_code(overall: &str, infra_failure: bool) -> i32 {
    if infra_failure || overall == "ERROR" {
        EXIT_INFRA
    } else if overall == "FAIL" {
        EXIT_FAIL
    } else {
        EXIT_PASS
    }
}

fn verify_report(
    out_dir: &Path,
    request_dir: Option<&Path>,
    repo_path: Option<&Path>,
    strict: bool,
    env_secrets: &[(String, String)],
) -> Result<VerifiedReport, CmdErr> {
    if strict && request_dir.is_none() {
        return Err(CmdErr::new(
            EXIT_INVALID,
            "--strict requires --request, the source of the recipe it checks",
        ));
    }
    verify_sha256sums(out_dir)?;

    let report_text = fs::read_to_string(out_dir.join("report.json"))
        .map_err(|e| CmdErr::new(EXIT_INVALID, format!("read report.json: {e}")))?;
    let doc = parse_json(&report_text)
        .map_err(|e| CmdErr::new(EXIT_INVALID, format!("invalid report.json: {e}")))?;
    refuse_secret_fields(&doc, "report.json", env_secrets)?;
    let schema = json_req_str(&doc, "schema")?;
    if schema != SCHEMA_V1 {
        return Err(CmdErr::new(
            EXIT_INVALID,
            format!("unexpected schema {schema}, expected {SCHEMA_V1}"),
        ));
    }

    let nonce = json_req_str(&doc, "nonce")?;
    let request_sha256 = json_req_str(&doc, "request_sha256")?;
    let repo = json_req_str(&doc, "repo")?;
    let branch = json_opt_str(&doc, "branch").unwrap_or_default();
    let sha = json_req_str(&doc, "sha")?;
    let tree = json_req_str(&doc, "tree")?;
    require_object_id(&sha, "report sha")?;
    require_object_id(&tree, "report tree")?;
    let overall = json_req_str(&doc, "overall")?;
    let infra_failure = json_opt_bool(&doc, "infra_failure").unwrap_or(false);
    let started = json_req_str(&doc, "started")?;
    let finished = json_req_str(&doc, "finished")?;

    let (req_created, recipe_opt, req_doc) = match request_dir {
        Some(req_dir) => {
            let (created, recipe, req_doc) =
                verify_against_request(req_dir, &nonce, &request_sha256, &repo, &sha, env_secrets)?;
            (created, recipe, Some(req_doc))
        }
        None => (None, None, None),
    };

    if let Some(repo_dir) = repo_path {
        let expected_tree = gitutil::tree_of(repo_dir, &sha).ok_or_else(|| {
            CmdErr::new(
                EXIT_INVALID,
                format!("cannot resolve {sha}^{{tree}} in {}", repo_dir.display()),
            )
        })?;
        if tree != expected_tree {
            return Err(CmdErr::new(
                EXIT_INVALID,
                format!("tree mismatch: {tree} != {expected_tree}"),
            ));
        }
    }

    if let (Some(req_dir), Some(req_doc)) = (request_dir, req_doc.as_ref()) {
        verify_siblings(&doc, req_doc, req_dir)?;
    }

    let steps = verify_steps(out_dir, &doc, recipe_opt.as_ref(), &tree, &sha)?;
    verify_required_standards(recipe_opt.as_ref(), &doc)?;

    let standards_blocking = recipe_opt
        .as_ref()
        .and_then(|r| r.standards.as_ref())
        .is_some_and(|st| st.blocking);
    let standards_failed = json_get_path(&doc, &["standards", "result"])
        .and_then(JsonValue::as_str)
        .is_some_and(|r| r == "FAIL");
    let computed_overall = compute_overall(
        &steps,
        infra_failure,
        standards_blocking && standards_failed,
    );
    if overall != computed_overall {
        return Err(CmdErr::new(
            EXIT_INVALID,
            format!("overall mismatch: report says {overall}, recomputed {computed_overall}"),
        ));
    }

    let duration_secs = verify_time_window(&started, &finished, req_created, &steps)?;

    if strict {
        ensure_executed(&steps)?;
        let recipe = recipe_opt
            .as_ref()
            .ok_or_else(|| CmdErr::new(EXIT_INVALID, "strict: request has no recipe.toml"))?;
        verify_strict_steps(recipe, &steps)?;
    }

    Ok(VerifiedReport {
        repo,
        branch,
        sha,
        tree,
        overall,
        infra_failure,
        steps,
        skipped_jobs: extract_skipped_jobs(&doc),
        agent_model: json_get_path(&doc, &["agent", "model"])
            .and_then(JsonValue::as_str)
            .unwrap_or("agent")
            .to_string(),
        duration_secs,
        env_summary: format_env_summary(&doc),
        toolchain_summary: format_toolchain_summary(&doc),
        standards_summary: format_standards_summary(&doc),
        logs_repo: recipe_opt.and_then(|r| r.logs_repo),
    })
}

fn verify_against_request(
    req_dir: &Path,
    nonce: &str,
    request_sha256: &str,
    repo: &str,
    sha: &str,
    env_secrets: &[(String, String)],
) -> Result<(Option<i64>, Option<Recipe>, JsonValue), CmdErr> {
    let req_bytes = fs::read(req_dir.join("request.json"))
        .map_err(|e| CmdErr::new(EXIT_INVALID, format!("read request.json: {e}")))?;
    let req_text = String::from_utf8(req_bytes.clone())
        .map_err(|e| CmdErr::new(EXIT_INVALID, format!("request.json utf8: {e}")))?;
    let req_doc = parse_json(&req_text)
        .map_err(|e| CmdErr::new(EXIT_INVALID, format!("parse request.json: {e}")))?;
    refuse_secret_fields(&req_doc, "request.json", env_secrets)?;
    let expected_nonce = json_req_str(&req_doc, "nonce")?;
    if nonce != expected_nonce {
        return Err(CmdErr::new(
            EXIT_INVALID,
            "nonce mismatch (possible replay)",
        ));
    }
    let actual_req_sha = sha256_hex(&req_bytes);
    if actual_req_sha != request_sha256 {
        return Err(CmdErr::new(
            EXIT_INVALID,
            format!("request_sha256 mismatch: {request_sha256} != {actual_req_sha}"),
        ));
    }
    let expected_repo = json_req_str(&req_doc, "repo")?;
    if repo != expected_repo {
        return Err(CmdErr::new(
            EXIT_INVALID,
            format!("repo mismatch: {repo} != {expected_repo}"),
        ));
    }
    let expected_sha = json_req_str(&req_doc, "sha")?;
    if sha != expected_sha {
        return Err(CmdErr::new(
            EXIT_INVALID,
            format!("sha mismatch: {sha} != {expected_sha}"),
        ));
    }
    let req_created = match json_opt_str(&req_doc, "created") {
        Some(ts) => Some(parse_rfc3339_ms(&ts)?),
        None => None,
    };
    let recipe_file = req_dir.join("recipe.toml");
    let recipe = if recipe_file.is_file() {
        let raw = fs::read_to_string(&recipe_file)
            .map_err(|e| CmdErr::new(EXIT_INVALID, format!("read recipe.toml: {e}")))?;
        Some(parse_recipe_toml(&raw)?)
    } else {
        None
    };
    Ok((req_created, recipe, req_doc))
}

fn verify_time_window(
    started: &str,
    finished: &str,
    req_created: Option<i64>,
    steps: &[VerifiedStep],
) -> Result<i64, CmdErr> {
    let started_ms = parse_rfc3339_ms(started)?;
    let finished_ms = parse_rfc3339_ms(finished)?;
    if finished_ms < started_ms {
        return Err(CmdErr::new(
            EXIT_INVALID,
            "finished timestamp is earlier than started",
        ));
    }
    if let Some(created_ms) = req_created {
        if started_ms + TIME_SLACK_MS < created_ms {
            return Err(CmdErr::new(
                EXIT_INVALID,
                "started timestamp precedes request creation",
            ));
        }
    }
    let step_sum_ms = sum_step_durations(steps)?;
    let window = finished_ms
        .checked_sub(started_ms)
        .ok_or_else(|| CmdErr::new(EXIT_INVALID, "invalid RFC3339 timestamp"))?;
    let slack = window
        .checked_add(TIME_SLACK_MS)
        .ok_or_else(|| CmdErr::new(EXIT_INVALID, "invalid RFC3339 timestamp"))?;
    if slack < step_sum_ms {
        return Err(CmdErr::new(
            EXIT_INVALID,
            format!("wall window {window}ms is shorter than sum of step durations {step_sum_ms}ms"),
        ));
    }
    Ok(window / 1000)
}

fn verify_strict_steps(recipe: &Recipe, steps: &[VerifiedStep]) -> Result<(), CmdErr> {
    for job in &recipe.job {
        for st in &job.step {
            let id = format!("{}/{}", job.name, st.name);
            let Some(found) = steps.iter().find(|s| s.id == id) else {
                return Err(CmdErr::new(
                    EXIT_INVALID,
                    format!("strict: missing recipe step {id}"),
                ));
            };
            let expect = step_shell_cmd(st);
            if found.status == "skip" {
                return Err(CmdErr::new(
                    EXIT_INVALID,
                    format!("strict: recipe step {id} was skipped"),
                ));
            }
            if found.cmd != expect {
                return Err(CmdErr::new(
                    EXIT_INVALID,
                    format!("strict: {id} command does not match the recipe"),
                ));
            }
        }
    }
    Ok(())
}

fn ensure_executed(steps: &[VerifiedStep]) -> Result<(), CmdErr> {
    let ran = steps
        .iter()
        .any(|step| matches!(step.status.as_str(), "pass" | "fail" | "timeout"));
    if ran {
        return Ok(());
    }
    Err(CmdErr::new(EXIT_INVALID, "strict: no step was executed"))
}

fn verify_required_standards(recipe: Option<&Recipe>, doc: &JsonValue) -> Result<(), CmdErr> {
    let required = recipe
        .and_then(|r| r.standards.as_ref())
        .is_some_and(|st| st.required);
    if !required {
        return Ok(());
    }
    let present = json_get_path(doc, &["standards", "result"])
        .and_then(JsonValue::as_str)
        .is_some_and(|r| !r.is_empty());
    if present {
        return Ok(());
    }
    Err(CmdErr::new(
        EXIT_INVALID,
        "standards result required by recipe",
    ))
}

fn verify_sha256sums(dir: &Path) -> Result<(), CmdErr> {
    match fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(CmdErr::new(
                EXIT_USAGE,
                format!("report directory {} is not a directory", dir.display()),
            ));
        }
        Err(err) => {
            return Err(CmdErr::new(
                EXIT_USAGE,
                format!("report directory {}: {err}", dir.display()),
            ));
        }
    }
    let sums_path = dir.join("SHA256SUMS");
    require_regular_file(&sums_path, "SHA256SUMS")?;
    let text = fs::read_to_string(&sums_path)
        .map_err(|e| CmdErr::new(EXIT_INVALID, format!("missing SHA256SUMS: {e}")))?;
    let mut covered_report = false;
    let mut listed = std::collections::BTreeSet::new();
    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let Some((expected, rest)) = line.split_once("  ") else {
            return Err(CmdErr::new(
                EXIT_INVALID,
                format!("malformed SHA256SUMS line {}", lineno + 1),
            ));
        };
        let rel = rest.strip_prefix("./").unwrap_or(rest);
        let bytes = read_regular_file(dir, rel)?;
        let actual = sha256_hex(&bytes);
        if actual != expected {
            return Err(CmdErr::new(
                EXIT_INVALID,
                format!("SHA256SUMS mismatch for {rel}: {actual} != {expected}"),
            ));
        }
        if rel == "report.json" {
            covered_report = true;
        }
        listed.insert(rel.to_string());
    }
    if !covered_report {
        return Err(CmdErr::new(
            EXIT_INVALID,
            "SHA256SUMS does not cover report.json",
        ));
    }
    let mut present = Vec::new();
    collect_relative_files(dir, dir, &mut present)?;
    for rel in present {
        if rel == "SHA256SUMS" {
            continue;
        }
        if !listed.contains(&rel) {
            return Err(CmdErr::new(
                EXIT_INVALID,
                format!("SHA256SUMS does not list {rel}"),
            ));
        }
    }
    Ok(())
}

fn verify_siblings(report: &JsonValue, request: &JsonValue, req_dir: &Path) -> Result<(), CmdErr> {
    let Some(req_sibs) = json_get_field(request, "siblings").and_then(JsonValue::as_array) else {
        return Ok(());
    };
    if req_sibs.is_empty() {
        return Ok(());
    }
    let rep_sibs = json_get_field(report, "siblings")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| CmdErr::new(EXIT_INVALID, "report missing siblings array"))?;
    for req in req_sibs {
        let name = json_req_str(req, "name")?;
        let expected_tree = json_req_str(req, "tree")?;
        let matched = rep_sibs
            .iter()
            .find(|r| json_opt_str(r, "name").as_deref() == Some(&name));
        let Some(rep) = matched else {
            return Err(CmdErr::new(
                EXIT_INVALID,
                format!("report missing sibling {name}"),
            ));
        };
        let got_tree = json_req_str(rep, "tree")?;
        if got_tree != expected_tree {
            return Err(CmdErr::new(
                EXIT_INVALID,
                format!("sibling {name} tree mismatch: {got_tree} != {expected_tree}"),
            ));
        }
        let expected_sha = json_req_str(req, "sha")?;
        let Some(bundle_name) = json_opt_str(req, "bundle") else {
            continue;
        };
        check_safe_rel_path(&bundle_name)?;
        let bundled = bundle_head(&req_dir.join(&bundle_name))
            .map_err(|e| CmdErr::new(EXIT_INVALID, format!("sibling {name}: {e}")))?;
        if bundled != expected_sha {
            return Err(CmdErr::new(
                EXIT_INVALID,
                format!("sibling {name} bundle holds {bundled}, not {expected_sha}"),
            ));
        }
    }
    Ok(())
}

fn verify_steps(
    out_dir: &Path,
    doc: &JsonValue,
    recipe: Option<&Recipe>,
    tree: &str,
    sha: &str,
) -> Result<Vec<VerifiedStep>, CmdErr> {
    let arr = json_get_field(doc, "steps")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| CmdErr::new(EXIT_INVALID, "report missing steps array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let id = json_req_str(item, "id")?;
        let status = json_req_str(item, "status")?;
        let cmd = json_opt_str(item, "cmd").unwrap_or_default();
        let exit = json_req_int(item, "exit")?;
        let duration_ms = json_req_int(item, "duration_ms")?;
        let log = json_opt_str(item, "log").unwrap_or_default();
        let allow_fail = lookup_allow_fail(recipe, &id).unwrap_or(false);
        let tail = extract_string_array(item, "tail")?;
        check_step_status(&id, &status, exit)?;
        if exit == 0 && log.is_empty() {
            return Err(CmdErr::new(
                EXIT_INVALID,
                format!("step {id} exited 0 without a log"),
            ));
        }
        if status != "skip" || exit == 0 {
            verify_step_log(out_dir, &id, &log, item, &tail, tree, sha)?;
        }
        out.push(VerifiedStep {
            id,
            status,
            cmd,
            exit,
            duration_ms,
            log,
            allow_fail,
        });
    }
    Ok(out)
}

fn verify_step_log(
    out_dir: &Path,
    id: &str,
    log: &str,
    item: &JsonValue,
    tail: &[String],
    tree: &str,
    sha: &str,
) -> Result<(), CmdErr> {
    if log.is_empty() {
        return Err(CmdErr::new(
            EXIT_INVALID,
            format!("step {id} has no log path"),
        ));
    }
    let bytes = read_regular_file(out_dir, log)
        .map_err(|e| CmdErr::new(e.code, format!("step {id} log {log} unreadable: {}", e.msg)))?;
    let expected_bytes = json_req_int(item, "log_bytes")?;
    if bytes.len() as i64 != expected_bytes {
        return Err(CmdErr::new(
            EXIT_INVALID,
            format!(
                "step {id} log_bytes mismatch: {} != {expected_bytes}",
                bytes.len()
            ),
        ));
    }
    let expected_sha = json_req_str(item, "log_sha256")?;
    let actual_sha = sha256_hex(&bytes);
    if actual_sha != expected_sha {
        return Err(CmdErr::new(
            EXIT_INVALID,
            format!("step {id} log_sha256 mismatch: {actual_sha} != {expected_sha}"),
        ));
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines = log_lines(&text);
    let banner = format!("=== agent-ci step={id} tree={tree} sha={sha} ===");
    if !lines.iter().any(|line| *line == banner) {
        return Err(CmdErr::new(
            EXIT_INVALID,
            format!("step {id} log is missing the tree banner"),
        ));
    }
    let take = lines.len().min(40);
    let expected_tail: Vec<String> = lines[lines.len() - take..]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    if tail != expected_tail.as_slice() {
        return Err(CmdErr::new(
            EXIT_INVALID,
            format!("step {id} tail is not the last lines of {log}"),
        ));
    }
    Ok(())
}

fn lookup_allow_fail(recipe: Option<&Recipe>, step_id: &str) -> Option<bool> {
    let recipe = recipe?;
    for job in &recipe.job {
        for st in &job.step {
            if format!("{}/{}", job.name, st.name) == step_id {
                return Some(st.allow_fail);
            }
        }
    }
    None
}

fn step_counts_for_overall(step: &VerifiedStep) -> bool {
    step.status != "skip" && !step.allow_fail
}

fn compute_overall(steps: &[VerifiedStep], infra_failure: bool, standards_failed: bool) -> String {
    let timed_out = steps
        .iter()
        .any(|step| step_counts_for_overall(step) && step.status == "timeout");
    if infra_failure || timed_out {
        return "ERROR".to_string();
    }
    let failed = steps
        .iter()
        .any(|step| step_counts_for_overall(step) && step.status != "pass");
    if failed || standards_failed {
        return "FAIL".to_string();
    }
    "PASS".to_string()
}

fn extract_skipped_jobs(doc: &JsonValue) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(arr) = json_get_field(doc, "skipped_jobs").and_then(JsonValue::as_array) {
        for item in arr {
            if let (Some(n), Some(r)) = (json_opt_str(item, "name"), json_opt_str(item, "reason")) {
                out.push((n, r));
            }
        }
    }
    out
}

fn format_env_summary(doc: &JsonValue) -> String {
    let os = json_get_path(doc, &["env", "os"])
        .and_then(JsonValue::as_str)
        .unwrap_or("linux");
    let arch = json_get_path(doc, &["env", "arch"])
        .and_then(JsonValue::as_str)
        .unwrap_or("unknown");
    let cpus = json_get_path(doc, &["env", "cpus"])
        .and_then(JsonValue::as_int)
        .unwrap_or(0);
    format!("{os}, {arch}, {cpus} cpus")
}

fn format_toolchain_summary(doc: &JsonValue) -> String {
    let Some(JsonValue::Object(map)) = json_get_field(doc, "toolchain") else {
        return String::new();
    };
    map.iter()
        .filter_map(|(k, v)| v.as_str().map(|s| format!("{k} {s}")))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_standards_summary(doc: &JsonValue) -> Option<String> {
    let st = json_get_field(doc, "standards")?;
    if json_opt_bool(st, "applies") != Some(true) {
        return None;
    }
    let guides = json_opt_str(st, "guides").unwrap_or_default();
    let result = json_opt_str(st, "result").unwrap_or_default();
    Some(format!("Standards (TurtleTech {guides}): {result}"))
}

// ---------------------------------------------------------------------------
// Publish (status, comment, private logs repo, redaction, prose gate, dry-run)
// ---------------------------------------------------------------------------

struct PublishOpts {
    out_dir: Option<PathBuf>,
    repo: String,
    sha: Option<String>,
    also: Vec<String>,
    request: Option<PathBuf>,
    repo_dir: Option<PathBuf>,
    strict: bool,
    status: bool,
    comment: bool,
    logs_repo: Option<String>,
    comment_on: CommentOn,
    prose_gate: Option<String>,
    redact_env: Vec<String>,
    pending: bool,
    dry_run: bool,
    json: bool,
    gh_bin: Option<PathBuf>,
}

#[derive(Clone)]
struct PlannedRequest {
    method: String,
    endpoint: String,
    body: JsonValue,
}

fn cmd_publish(opts: PublishOpts) -> Result<i32, CmdErr> {
    let env_secrets = collect_redact_env_values(&opts.redact_env);
    publish_with(&opts, &env_secrets)
        .map_err(|err| CmdErr::new(err.code, scrub_error_msg(&err.msg, &env_secrets)))
}

fn resolve_logs_repo<'a>(
    opts: &'a PublishOpts,
    recipe_logs_repo: Option<&'a str>,
) -> Option<&'a str> {
    opts.logs_repo
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| recipe_logs_repo.filter(|s| !s.is_empty()))
}

fn publish_with(opts: &PublishOpts, env_secrets: &[(String, String)]) -> Result<i32, CmdErr> {
    let gh = resolve_gh_bin(opts.gh_bin.as_deref());
    if opts.pending {
        return publish_pending(opts, &gh, env_secrets);
    }

    let out_dir = opts
        .out_dir
        .as_deref()
        .ok_or_else(|| CmdErr::new(EXIT_USAGE, "publish requires <out-dir> (or --pending)"))?;
    let verified = verify_report(
        out_dir,
        opts.request.as_deref(),
        opts.repo_dir.as_deref(),
        opts.strict,
        env_secrets,
    )?;

    let post_status = opts.status || !opts.comment;
    let post_comment =
        opts.comment && (opts.comment_on == CommentOn::Always || verified.overall != "PASS");

    let report_md_path = out_dir.join("REPORT.md");
    let report_md = if report_md_path.is_file() {
        Some(
            fs::read_to_string(&report_md_path)
                .map_err(|e| CmdErr::new(EXIT_USAGE, format!("read REPORT.md: {e}")))?,
        )
    } else {
        None
    };

    let logs_repo = resolve_logs_repo(opts, verified.logs_repo.as_deref());

    scan_dir_secrets(out_dir, env_secrets)?;
    refuse_if_secret(&gh.display().to_string(), env_secrets)?;
    refuse_if_secret(&opts.repo, env_secrets)?;
    refuse_if_secret(&verified.sha, env_secrets)?;
    if let Some(lr) = logs_repo {
        refuse_if_secret(lr, env_secrets)?;
    }
    for extra in &opts.also {
        refuse_if_secret(extra, env_secrets)?;
    }
    require_repo_slug(&opts.repo)?;
    if let Some(lr) = logs_repo {
        require_logs_repo_slug(opts, lr)?;
    }
    for extra in &opts.also {
        require_object_id(extra, "--also")?;
    }

    let status_shas = if opts.also.is_empty() {
        vec![verified.sha.clone()]
    } else {
        collect_status_shas(&verified, &opts.also, opts.repo_dir.as_deref())?
    };

    let logs_plan = if let Some(lr) = logs_repo {
        let path = logs_repo_path(&opts.repo, &verified.sha)?;
        let md = render_logs_markdown(out_dir, &verified)?;
        if let Some(hit) = find_secret_in_loose_text(&md, env_secrets) {
            return Err(output_refused(&hit));
        }
        let message = format!(
            "agent-ci logs for {} ({})",
            short_sha(&verified.sha),
            sanitize_inline(&opts.repo)
        );
        let default_url = logs_blob_url(lr, &path);
        refuse_if_secret(&default_url, env_secrets)?;
        Some((lr.to_string(), path, md, message, default_url))
    } else {
        None
    };

    let preview_url = logs_plan.as_ref().map(|p| p.4.as_str());

    if let Some(cmd) = opts.prose_gate.as_deref() {
        if post_comment {
            if let Some(md) = report_md.as_deref() {
                run_prose_gate(cmd, md, env_secrets)?;
            }
            let body = render_comment(&verified, preview_url);
            run_prose_gate(cmd, &body, env_secrets)?;
        }
    }

    if opts.dry_run {
        let mut planned = Vec::new();
        if let Some((lr, path, md, message, _)) = &logs_plan {
            let put_preview = build_logs_put_dry_run(lr, path, md, message);
            check_outbound(&put_preview, env_secrets)?;
            planned.push(put_preview);
        }
        let follow = plan_publish_requests(
            opts,
            &verified,
            &status_shas,
            preview_url,
            post_status,
            post_comment,
            env_secrets,
        )?;
        planned.extend(follow);
        return execute_planned(&planned, &gh, true, opts.json, Vec::new(), env_secrets);
    }

    let mut prior_responses = Vec::new();
    let live_url = if let Some((lr, path, md, message, default_url)) = &logs_plan {
        let (url, put_resp) =
            commit_logs_to_repo(&gh, lr, path, md, message, default_url, env_secrets)?;
        prior_responses.push(put_resp);
        Some(url)
    } else {
        None
    };

    let follow = plan_publish_requests(
        opts,
        &verified,
        &status_shas,
        live_url.as_deref(),
        post_status,
        post_comment,
        env_secrets,
    )?;
    execute_planned(&follow, &gh, false, opts.json, prior_responses, env_secrets)
}

fn plan_publish_requests(
    opts: &PublishOpts,
    verified: &VerifiedReport,
    status_shas: &[String],
    logs_url: Option<&str>,
    post_status: bool,
    post_comment: bool,
    env_secrets: &[(String, String)],
) -> Result<Vec<PlannedRequest>, CmdErr> {
    let mut planned = Vec::new();
    let target = logs_url.unwrap_or("");
    if post_status {
        let (state, desc) = status_state_and_desc(verified);
        for sha in status_shas {
            let req = build_status_request(&opts.repo, sha, state, &desc, target);
            check_outbound(&req, env_secrets)?;
            planned.push(req);
        }
    }
    if post_comment {
        let body_text = render_comment(verified, logs_url);
        let req = build_comment_request(&opts.repo, &verified.sha, &body_text);
        check_outbound(&req, env_secrets)?;
        planned.push(req);
    }
    Ok(planned)
}

/// Validates path parts and returns `<owner>/<repo>/<sha>.md` for the private
/// logs repository: hex-only SHA and `[A-Za-z0-9._-]` owner/repo names with
/// no `..` segments.
fn logs_repo_path(repo_slug: &str, sha: &str) -> Result<String, CmdErr> {
    require_repo_slug(repo_slug)?;
    require_object_id(sha, "logs path sha")?;
    Ok(format!("{repo_slug}/{sha}.md"))
}

fn logs_blob_url(logs_repo: &str, path: &str) -> String {
    format!("https://github.com/{logs_repo}/blob/HEAD/{path}")
}

/// Step logs go through `read_regular_file` because `verify` does not check
/// the log path of a skipped step with a non-zero exit.
fn render_logs_markdown(out_dir: &Path, v: &VerifiedReport) -> Result<String, CmdErr> {
    let mut out = String::new();
    out.push_str(&format!(
        "# agent-ci logs for {} ({}@{}) {}\n\n",
        short_sha(&v.sha),
        sanitize_inline(&v.repo),
        sanitize_inline(&v.branch),
        v.overall
    ));
    out.push_str(&format!("- sha: {}\n", v.sha));
    out.push_str(&format!("- tree: {}\n", v.tree));
    let env_line = sanitize_inline(&v.env_summary);
    if v.toolchain_summary.is_empty() {
        out.push_str(&format!("- system: {env_line}\n"));
    } else {
        out.push_str(&format!(
            "- system: {env_line} | {}\n",
            sanitize_inline(&v.toolchain_summary)
        ));
    }
    for st in &v.steps {
        out.push_str(&format!(
            "\n## {} ({}, exit {})\n\n",
            sanitize_inline(&st.id),
            st.status,
            st.exit
        ));
        if st.log.is_empty() {
            continue;
        }
        let bytes = read_regular_file(out_dir, &st.log)?;
        let text = String::from_utf8_lossy(&bytes);
        let fence = fence_for(&text);
        out.push_str(&fence);
        out.push('\n');
        out.push_str(&text);
        if !text.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&fence);
        out.push('\n');
    }
    Ok(out)
}

fn build_logs_put_dry_run(logs_repo: &str, path: &str, md: &str, message: &str) -> PlannedRequest {
    let mut obj = BTreeMap::new();
    obj.insert("message".to_string(), JsonValue::Str(message.to_string()));
    obj.insert("content_bytes".to_string(), JsonValue::Int(md.len() as i64));
    obj.insert(
        "content_sha256".to_string(),
        JsonValue::Str(sha256_hex(md.as_bytes())),
    );
    PlannedRequest {
        method: "PUT".to_string(),
        endpoint: format!("/repos/{logs_repo}/contents/{path}"),
        body: JsonValue::Object(obj),
    }
}

fn build_logs_put_request(
    logs_repo: &str,
    path: &str,
    md: &str,
    message: &str,
    existing_sha: Option<&str>,
) -> PlannedRequest {
    let mut obj = BTreeMap::new();
    obj.insert("message".to_string(), JsonValue::Str(message.to_string()));
    obj.insert(
        "content".to_string(),
        JsonValue::Str(base64_encode(md.as_bytes())),
    );
    if let Some(sha) = existing_sha {
        obj.insert("sha".to_string(), JsonValue::Str(sha.to_string()));
    }
    PlannedRequest {
        method: "PUT".to_string(),
        endpoint: format!("/repos/{logs_repo}/contents/{path}"),
        body: JsonValue::Object(obj),
    }
}

fn fetch_existing_blob_sha(
    gh: &Path,
    logs_repo: &str,
    path: &str,
    env_secrets: &[(String, String)],
) -> Result<Option<String>, CmdErr> {
    let endpoint = format!("/repos/{logs_repo}/contents/{path}");
    refuse_if_secret(&endpoint, env_secrets)?;
    let out = Command::new(gh)
        .args(["api", "-X", "GET", &endpoint])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| CmdErr::new(EXIT_API, format!("spawn {}: {e}", gh.display())))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let missing = stderr.contains("404")
            || stderr.contains("Not Found")
            || stdout.contains("\"Not Found\"");
        if missing {
            return Ok(None);
        }
        let scrubbed = scrub_with_env(&stderr, env_secrets);
        return Err(CmdErr::new(
            EXIT_API,
            format!("gh api {endpoint} failed: {}", scrubbed.trim()),
        ));
    }
    let resp = String::from_utf8_lossy(&out.stdout).into_owned();
    if let Some(hit) = find_secret_in_response(&resp, env_secrets) {
        return Err(output_refused(&hit));
    }
    let Ok(doc) = parse_json(&resp) else {
        return Ok(None);
    };
    let Some(sha) = json_opt_str(&doc, "sha") else {
        return Ok(None);
    };
    if require_object_id(&sha, "existing blob sha").is_ok() {
        Ok(Some(sha))
    } else {
        Ok(None)
    }
}

fn commit_logs_to_repo(
    gh: &Path,
    logs_repo: &str,
    path: &str,
    md: &str,
    message: &str,
    default_url: &str,
    env_secrets: &[(String, String)],
) -> Result<(String, String), CmdErr> {
    let existing = fetch_existing_blob_sha(gh, logs_repo, path, env_secrets)?;
    let req = build_logs_put_request(logs_repo, path, md, message, existing.as_deref());
    check_outbound(&req, env_secrets)?;
    let resp = call_gh_api(gh, &req, env_secrets)?;
    if let Some(hit) = find_secret_in_response(&resp, env_secrets) {
        return Err(output_refused(&hit));
    }
    let url = sanitize_inline(
        &parse_json(&resp)
            .ok()
            .and_then(|doc| {
                json_get_path(&doc, &["content", "html_url"])
                    .and_then(JsonValue::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| default_url.to_string()),
    );
    refuse_if_secret(&url, env_secrets)?;
    Ok((url, resp))
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i];
        let b1 = if i + 1 < input.len() { input[i + 1] } else { 0 };
        let b2 = if i + 2 < input.len() { input[i + 2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < input.len() {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < input.len() {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

fn publish_pending(
    opts: &PublishOpts,
    gh: &Path,
    env_secrets: &[(String, String)],
) -> Result<i32, CmdErr> {
    if opts.strict {
        return Err(CmdErr::new(
            EXIT_INVALID,
            "--strict cannot be used with --pending (there is no report to check)",
        ));
    }
    let sha = opts
        .sha
        .as_deref()
        .ok_or_else(|| CmdErr::new(EXIT_USAGE, "--pending requires --sha"))?;
    let recipe_logs_repo = match opts.request.as_deref() {
        Some(req_dir) => {
            let recipe_file = req_dir.join("recipe.toml");
            if recipe_file.is_file() {
                let raw = fs::read_to_string(&recipe_file)
                    .map_err(|e| CmdErr::new(EXIT_INVALID, format!("read recipe.toml: {e}")))?;
                parse_recipe_toml(&raw)?.logs_repo
            } else {
                None
            }
        }
        None => None,
    };
    let logs_repo = resolve_logs_repo(opts, recipe_logs_repo.as_deref());
    refuse_if_secret(&gh.display().to_string(), env_secrets)?;
    refuse_if_secret(&opts.repo, env_secrets)?;
    refuse_if_secret(sha, env_secrets)?;
    if let Some(lr) = logs_repo {
        refuse_if_secret(lr, env_secrets)?;
    }
    let req = build_status_request(
        opts.repo.as_str(),
        sha,
        "pending",
        "agent-reported: running",
        "",
    );
    check_outbound(&req, env_secrets)?;
    require_repo_slug(&opts.repo)?;
    if let Some(lr) = logs_repo {
        require_logs_repo_slug(opts, lr)?;
    }
    require_object_id(sha, "--sha")?;
    execute_planned(&[req], gh, opts.dry_run, opts.json, Vec::new(), env_secrets)
}

/// The report and `--also` values are spliced into `gh api` paths, so only a
/// full hex object id may reach them.
fn require_object_id(text: &str, what: &str) -> Result<(), CmdErr> {
    let hex = (text.len() == 40 || text.len() == 64) && text.bytes().all(|b| b.is_ascii_hexdigit());
    if hex {
        return Ok(());
    }
    Err(CmdErr::new(
        EXIT_INVALID,
        format!("{what} is not a 40 or 64 digit hex object id"),
    ))
}

fn require_repo_slug(repo: &str) -> Result<(), CmdErr> {
    check_repo_slug(repo, "--repo", EXIT_USAGE)
}

/// Names the input that failed so a bad logs repository is not reported as
/// `--repo`. A flag or `KITLINE_REPORT_LOGS_REPO` is a usage error, same as
/// `--repo`. A value from `recipe.toml` is an invalid request, same as a
/// request that has no recipe under `--strict`.
fn require_logs_repo_slug(opts: &PublishOpts, logs_repo: &str) -> Result<(), CmdErr> {
    if opts.logs_repo.as_deref().is_some_and(|s| !s.is_empty()) {
        check_repo_slug(
            logs_repo,
            "--logs-repo (or KITLINE_REPORT_LOGS_REPO)",
            EXIT_USAGE,
        )
    } else {
        check_repo_slug(logs_repo, "logs_repo in recipe.toml", EXIT_INVALID)
    }
}

fn check_repo_slug(repo: &str, what: &str, code: i32) -> Result<(), CmdErr> {
    let part_ok = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if repo
        .split_once('/')
        .is_some_and(|(owner, name)| part_ok(owner) && part_ok(name))
    {
        return Ok(());
    }
    Err(CmdErr::new(code, format!("{what} must be OWNER/NAME")))
}

fn check_outbound(req: &PlannedRequest, env_secrets: &[(String, String)]) -> Result<(), CmdErr> {
    for arg in [
        "api",
        "-X",
        req.method.as_str(),
        req.endpoint.as_str(),
        "--input",
        "-",
    ] {
        refuse_if_secret(arg, env_secrets)?;
    }
    check_payload_redaction(&req.body, env_secrets)
}

fn refuse_if_secret(text: &str, env_secrets: &[(String, String)]) -> Result<(), CmdErr> {
    if let Some(hit) = scan_for_secrets(text, env_secrets) {
        return Err(CmdErr::new(
            EXIT_POLICY,
            format!("redaction refused publish: matched {hit}"),
        ));
    }
    Ok(())
}

fn refuse_secret_fields(
    doc: &JsonValue,
    what: &str,
    env_secrets: &[(String, String)],
) -> Result<(), CmdErr> {
    match find_secret_field(doc, env_secrets) {
        Some(hit) => Err(CmdErr::new(
            EXIT_POLICY,
            format!("redaction refused {what}: matched {hit}"),
        )),
        None => Ok(()),
    }
}

/// Finds a token-shaped string in a parsed report field or key. Log tails are
/// left to the directory scan, so a failing report with a leaked token in a
/// tail keeps its verify exit code.
fn find_secret_field(value: &JsonValue, env_secrets: &[(String, String)]) -> Option<String> {
    find_secret_in(value, env_secrets, true)
}

/// Walks decoded strings and keys. Output scans pass `skip_tails` as false,
/// since a tail that is printed has to be clean.
fn find_secret_in(
    value: &JsonValue,
    env_secrets: &[(String, String)],
    skip_tails: bool,
) -> Option<String> {
    match value {
        JsonValue::Str(text) => scan_for_secrets(text, env_secrets),
        JsonValue::Array(items) => items
            .iter()
            .find_map(|item| find_secret_in(item, env_secrets, skip_tails)),
        JsonValue::Object(map) => map.iter().find_map(|(key, item)| {
            if skip_tails && key == "tail" {
                return None;
            }
            scan_for_secrets(key, env_secrets)
                .or_else(|| find_secret_in(item, env_secrets, skip_tails))
        }),
        _ => None,
    }
}

fn collect_status_shas(
    verified: &VerifiedReport,
    also: &[String],
    repo_dir: Option<&Path>,
) -> Result<Vec<String>, CmdErr> {
    if !also.is_empty() && repo_dir.is_none() {
        return Err(CmdErr::new(EXIT_USAGE, "--also requires --repo-dir"));
    }
    let mut shas = vec![verified.sha.clone()];
    for extra in also {
        if let Some(dir) = repo_dir {
            let extra_tree = gitutil::tree_of(dir, extra).ok_or_else(|| {
                CmdErr::new(EXIT_INVALID, format!("--also {extra}: tree not found"))
            })?;
            if extra_tree != verified.tree {
                return Err(CmdErr::new(
                    EXIT_INVALID,
                    format!("--also {extra} tree {extra_tree} != {}", verified.tree),
                ));
            }
        }
        shas.push(extra.clone());
    }
    Ok(shas)
}

fn resolve_gh_bin(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Some(env_p) = std::env::var_os("KITLINE_GH").filter(|s| !s.is_empty()) {
        return PathBuf::from(env_p);
    }
    PathBuf::from("gh")
}

fn status_state_and_desc(v: &VerifiedReport) -> (&'static str, String) {
    let state = if v.infra_failure || v.overall == "ERROR" {
        "error"
    } else if v.overall == "FAIL" {
        "failure"
    } else {
        "success"
    };
    let passed = v.steps.iter().filter(|s| s.status == "pass").count();
    let dur = format_duration_short(v.duration_secs.max(0));
    let mut desc = format!(
        "agent-reported {} {}/{} steps, {}, {}",
        v.overall,
        passed,
        v.steps.len(),
        sanitize_inline(&v.agent_model),
        dur
    );
    truncate_on_char_boundary(&mut desc, 140);
    (state, desc)
}

fn truncate_on_char_boundary(desc: &mut String, max_bytes: usize) {
    if desc.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !desc.is_char_boundary(end) {
        end -= 1;
    }
    desc.truncate(end);
}

fn build_status_request(
    repo: &str,
    sha: &str,
    state: &str,
    description: &str,
    target_url: &str,
) -> PlannedRequest {
    let mut obj = BTreeMap::new();
    obj.insert("state".to_string(), JsonValue::Str(state.to_string()));
    obj.insert(
        "context".to_string(),
        JsonValue::Str("agent-ci".to_string()),
    );
    obj.insert(
        "description".to_string(),
        JsonValue::Str(description.to_string()),
    );
    obj.insert(
        "target_url".to_string(),
        JsonValue::Str(target_url.to_string()),
    );
    PlannedRequest {
        method: "POST".to_string(),
        endpoint: format!("/repos/{repo}/statuses/{sha}"),
        body: JsonValue::Object(obj),
    }
}

fn build_comment_request(repo: &str, sha: &str, body_text: &str) -> PlannedRequest {
    let mut obj = BTreeMap::new();
    obj.insert("body".to_string(), JsonValue::Str(body_text.to_string()));
    PlannedRequest {
        method: "POST".to_string(),
        endpoint: format!("/repos/{repo}/commits/{sha}/comments"),
        body: JsonValue::Object(obj),
    }
}

fn render_comment(v: &VerifiedReport, logs_url: Option<&str>) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "agent-ci report for {} (tree {}, {}@{})  {}\n",
        short_sha(&v.sha),
        short_sha(&v.tree),
        sanitize_inline(&v.repo),
        sanitize_inline(&v.branch),
        v.overall
    ));
    let env_line = sanitize_inline(&v.env_summary);
    if v.toolchain_summary.is_empty() {
        out.push_str(&format!("System: {env_line}\n"));
    } else {
        out.push_str(&format!(
            "System: {env_line} | {}\n",
            sanitize_inline(&v.toolchain_summary)
        ));
    }
    let passed = v.steps.iter().filter(|s| s.status == "pass").count();
    let failed = v
        .steps
        .iter()
        .filter(|s| s.status == "fail" || s.status == "timeout")
        .count();
    let skipped = v.steps.iter().filter(|s| s.status == "skip").count();
    let skip_note = if v.skipped_jobs.is_empty() {
        String::new()
    } else {
        let parts: Vec<String> = v
            .skipped_jobs
            .iter()
            .map(|(n, r)| format!("{} job not run: {}", sanitize_inline(n), sanitize_inline(r)))
            .collect();
        format!(" ({})", parts.join("; "))
    };
    out.push_str(&format!(
        "Steps: {passed} passed, {failed} failed, {skipped} skipped{skip_note}\n"
    ));
    let step_line = format_step_summary_line(&v.steps);
    if !step_line.is_empty() {
        out.push_str(&format!("  {step_line}\n"));
    }
    if let Some(st_line) = &v.standards_summary {
        out.push_str(&format!("{}\n", sanitize_inline(st_line)));
    }
    match logs_url {
        Some(url) => out.push_str(&format!(
            "Reported by an agent run, verified by kitline report verify (tree, logs). \
             Logs: {}\n",
            sanitize_inline(url)
        )),
        None => out.push_str(
            "Reported by an agent run, verified by kitline report verify (tree, logs). \
             Logs are kept locally in the report output directory.\n",
        ),
    }
    if out.chars().count() > MAX_COMMENT_CHARS {
        let truncated: String = out.chars().take(MAX_COMMENT_CHARS - 32).collect();
        out = format!("{truncated}\n...[truncated to 60000 chars]\n");
    }
    out
}

/// Keeps a single-line rendered field on one line and free of Markdown fence
/// runs (three or more backticks or tildes) so it cannot open a code block
/// ahead of a fenced log tail.
fn sanitize_inline(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\r' || ch == '\n' {
            out.push(' ');
            if ch == '\r' && chars.get(i + 1) == Some(&'\n') {
                i += 1;
            }
            i += 1;
            continue;
        }
        if ch == '`' || ch == '~' {
            let start = i;
            while i < chars.len() && chars[i] == ch {
                i += 1;
            }
            let run = i - start;
            if run >= 3 {
                out.push(' ');
            } else {
                for _ in 0..run {
                    out.push(ch);
                }
            }
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

/// A backtick fence one longer than the longest backtick run anywhere in
/// `text` (including space-padded lines, three at least), so no line of the
/// text can close it.
fn fence_for(text: &str) -> String {
    let mut longest = 0usize;
    let mut run = 0usize;
    for ch in text.chars() {
        if ch == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat((longest + 1).max(3))
}

fn format_step_summary_line(steps: &[VerifiedStep]) -> String {
    steps
        .iter()
        .map(|st| {
            let dur = format_duration_short(st.duration_ms.max(0) / 1000);
            let id = sanitize_inline(&st.id);
            if st.status == "pass" {
                format!("\u{2714} {id} {dur}")
            } else if st.status == "skip" {
                format!("- {id}")
            } else {
                format!("\u{2718} {id} exit {}", st.exit)
            }
        })
        .collect::<Vec<_>>()
        .join("   ")
}

fn execute_planned(
    reqs: &[PlannedRequest],
    gh_bin: &Path,
    dry_run: bool,
    as_json: bool,
    prior_responses: Vec<String>,
    env_secrets: &[(String, String)],
) -> Result<i32, CmdErr> {
    if dry_run {
        let arr: Vec<JsonValue> = reqs
            .iter()
            .map(|r| {
                let mut obj = BTreeMap::new();
                obj.insert("method".to_string(), JsonValue::Str(r.method.clone()));
                obj.insert("endpoint".to_string(), JsonValue::Str(r.endpoint.clone()));
                obj.insert("body".to_string(), r.body.clone());
                JsonValue::Object(obj)
            })
            .collect();
        println!(
            "{}",
            render_checked_json(&JsonValue::Array(arr), env_secrets)?
        );
        return Ok(EXIT_PASS);
    }
    let mut responses = prior_responses;
    for req in reqs {
        let resp = call_gh_api(gh_bin, req, env_secrets)?;
        responses.push(resp);
    }
    if as_json {
        let mut arr = Vec::with_capacity(responses.len());
        for resp in responses {
            if let Some(hit) = find_secret_in_response(&resp, env_secrets) {
                return Err(output_refused(&hit));
            }
            arr.push(JsonValue::Str(resp));
        }
        println!(
            "{}",
            render_checked_json(&JsonValue::Array(arr), env_secrets)?
        );
    }
    Ok(EXIT_PASS)
}

fn output_refused(hit: &str) -> CmdErr {
    CmdErr::new(
        EXIT_POLICY,
        format!("redaction refused output: matched {hit}"),
    )
}

/// Renders JSON for stdout after the scan the outbound payloads get. The
/// scan reads decoded strings and keys as well as the rendered text, so a
/// value that JSON escaping would split still matches. Nothing is returned
/// to print on a hit.
fn render_checked_json(
    value: &JsonValue,
    env_secrets: &[(String, String)],
) -> Result<String, CmdErr> {
    let rendered = json_stringify(value);
    let hit = find_secret_in(value, env_secrets, false)
        .or_else(|| scan_for_secrets(&rendered, env_secrets));
    match hit {
        Some(hit) => Err(output_refused(&hit)),
        None => Ok(rendered),
    }
}

/// Parses four ASCII hex digits at `bytes[pos..pos + 4]` into a `u16`.
fn parse_hex4(bytes: &[u8], pos: usize) -> Option<u16> {
    let slice = bytes.get(pos..pos + 4)?;
    let hex = std::str::from_utf8(slice).ok()?;
    u16::from_str_radix(hex, 16).ok()
}

/// Decodes a `\uXXXX` escape (and an immediately following UTF-16 low
/// surrogate when the first unit is a high surrogate) starting right after
/// `\u`. Lone surrogates decode to `'\u{FFFD}'`.
fn decode_u_escape_at(bytes: &[u8], pos: usize) -> Option<(char, usize)> {
    let first = parse_hex4(bytes, pos)?;
    let mut next = pos + 4;
    if (0xD800..=0xDBFF).contains(&first) {
        if bytes.get(next..next + 2) == Some(b"\\u") {
            if let Some(second) = parse_hex4(bytes, next + 2) {
                if (0xDC00..=0xDFFF).contains(&second) {
                    next += 6;
                    let code = 0x10000
                        + ((u32::from(first) - 0xD800) << 10)
                        + (u32::from(second) - 0xDC00);
                    let ch = char::from_u32(code).unwrap_or('\u{FFFD}');
                    return Some((ch, next));
                }
            }
        }
        return Some(('\u{FFFD}', next));
    }
    if (0xDC00..=0xDFFF).contains(&first) {
        return Some(('\u{FFFD}', next));
    }
    Some((char::from_u32(u32::from(first)).unwrap_or('\u{FFFD}'), next))
}

/// Replaces every valid `\uXXXX` escape (including UTF-16 surrogate pairs)
/// anywhere in `text` with its decoded Unicode scalar.
fn decode_u_escapes(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'u') {
            if let Some((ch, next)) = decode_u_escape_at(bytes, i + 2) {
                out.push(ch);
                i = next;
                continue;
            }
        }
        let start = i;
        i += 1;
        while i < bytes.len() && bytes[i] != b'\\' {
            i += 1;
        }
        out.push_str(&text[start..i]);
    }
    out
}

/// Scans every double-quoted string literal in `text` after decoding JSON
/// escapes (including UTF-16 surrogate pairs) without building a parse tree.
/// Duplicate keys, deep nesting, and trailing bytes are all covered. When
/// `strict` is set, an unterminated string or malformed `\u` escape is
/// `Err` so callers fail closed. Otherwise those bytes are decoded as far
/// as they can be and scanning continues, which is what a build log needs.
fn scan_json_string_literals(
    text: &str,
    env_secrets: &[(String, String)],
    strict: bool,
) -> Result<Option<String>, &'static str> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        i += 1;
        let mut decoded = String::new();
        let mut closed = false;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'"' {
                i += 1;
                closed = true;
                break;
            }
            if b == b'\\' {
                let Some(esc) = bytes.get(i + 1).copied() else {
                    if strict {
                        return Err("unscannable-json");
                    }
                    decoded.push('\\');
                    i += 1;
                    continue;
                };
                match esc {
                    b'"' => {
                        decoded.push('"');
                        i += 2;
                    }
                    b'\\' => {
                        decoded.push('\\');
                        i += 2;
                    }
                    b'/' => {
                        decoded.push('/');
                        i += 2;
                    }
                    b'b' => {
                        decoded.push('\u{0008}');
                        i += 2;
                    }
                    b'f' => {
                        decoded.push('\u{000c}');
                        i += 2;
                    }
                    b'n' => {
                        decoded.push('\n');
                        i += 2;
                    }
                    b'r' => {
                        decoded.push('\r');
                        i += 2;
                    }
                    b't' => {
                        decoded.push('\t');
                        i += 2;
                    }
                    b'u' => match decode_u_escape_at(bytes, i + 2) {
                        Some((ch, next)) => {
                            decoded.push(ch);
                            i = next;
                        }
                        None if strict => return Err("unscannable-json"),
                        None => {
                            decoded.push('\\');
                            i += 1;
                        }
                    },
                    _ => {
                        decoded.push('\\');
                        i += 1;
                    }
                }
            } else {
                let start = i;
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' && bytes[i] != b'\\' {
                    i += 1;
                }
                decoded.push_str(&text[start..i]);
            }
        }
        if !closed {
            if strict {
                return Err("unscannable-json");
            }
            if let Some(hit) = scan_for_secrets(&decoded, env_secrets) {
                return Ok(Some(hit));
            }
            break;
        }
        if let Some(hit) = scan_for_secrets(&decoded, env_secrets) {
            return Ok(Some(hit));
        }
    }
    Ok(None)
}

/// A `gh api` response is raw text. It is scanned raw, after `\u` decoding,
/// and across every decoded string literal (duplicate keys, surrogate pairs,
/// and deep nesting included) without a full parse. An unscannable string
/// literal or `\u` escape fails closed.
fn find_secret_in_response(resp: &str, env_secrets: &[(String, String)]) -> Option<String> {
    if let Some(hit) = scan_for_secrets(resp, env_secrets) {
        return Some(hit);
    }
    let decoded_u = decode_u_escapes(resp);
    if let Some(hit) = scan_for_secrets(&decoded_u, env_secrets) {
        return Some(hit);
    }
    match scan_json_string_literals(resp, env_secrets, true) {
        Ok(hit) => hit,
        Err(reason) => Some(reason.to_string()),
    }
}

/// Same three views as `find_secret_in_response` (raw, `\u`-decoded, and
/// decoded string literals) for text that is not a JSON document. A build
/// log often contains a stray quote; that is not a reason to refuse the
/// publish, but a secret hidden by a `\u` escape or by `\"` inside a quoted
/// string still matches.
fn find_secret_in_loose_text(text: &str, env_secrets: &[(String, String)]) -> Option<String> {
    if let Some(hit) = scan_for_secrets(text, env_secrets) {
        return Some(hit);
    }
    let decoded_u = decode_u_escapes(text);
    if decoded_u != text {
        if let Some(hit) = scan_for_secrets(&decoded_u, env_secrets) {
            return Some(hit);
        }
    }
    match scan_json_string_literals(text, env_secrets, false) {
        Ok(hit) => hit,
        Err(reason) => Some(reason.to_string()),
    }
}

fn call_gh_api(
    gh_bin: &Path,
    req: &PlannedRequest,
    env_secrets: &[(String, String)],
) -> Result<String, CmdErr> {
    let payload = json_stringify(&req.body);
    let mut child = Command::new(gh_bin)
        .args(["api", "-X", &req.method, &req.endpoint, "--input", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CmdErr::new(EXIT_API, format!("spawn {}: {e}", gh_bin.display())))?;
    let stdin = child.stdin.take();
    let writer = std::thread::spawn(move || write_gh_stdin(stdin, &payload));
    let out = child
        .wait_with_output()
        .map_err(|e| CmdErr::new(EXIT_API, format!("wait gh api: {e}")))?;
    let write_err = match writer.join() {
        Ok(Ok(())) => None,
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::BrokenPipe => None,
        Ok(Err(err)) => Some(err),
        Err(_) => Some(std::io::Error::other("write gh stdin failed")),
    };
    if !out.status.success() {
        let err_msg = scrub_with_env(&String::from_utf8_lossy(&out.stderr), env_secrets);
        let endpoint = scrub_with_env(&req.endpoint, env_secrets);
        return Err(CmdErr::new(
            EXIT_API,
            format!("gh api {endpoint} failed: {}", err_msg.trim()),
        ));
    }
    if let Some(err) = write_err {
        return Err(CmdErr::new(EXIT_API, format!("write gh stdin: {err}")));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn write_gh_stdin(stdin: Option<std::process::ChildStdin>, payload: &str) -> std::io::Result<()> {
    let Some(mut pipe) = stdin else {
        return Ok(());
    };
    pipe.write_all(payload.as_bytes())
}

fn run_prose_gate(
    cmd_str: &str,
    text: &str,
    env_secrets: &[(String, String)],
) -> Result<(), CmdErr> {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", cmd_str])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_ENTERPRISE_TOKEN")
        .env_remove("GITHUB_ENTERPRISE_TOKEN");
    for (name, _) in env_secrets {
        cmd.env_remove(name);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| CmdErr::new(EXIT_POLICY, format!("spawn prose gate: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| CmdErr::new(EXIT_POLICY, format!("wait prose gate: {e}")))?;
    if !out.status.success() {
        let msg = scrub_with_env(&String::from_utf8_lossy(&out.stderr), env_secrets);
        return Err(CmdErr::new(
            EXIT_POLICY,
            format!("prose gate refused text: {}", msg.trim()),
        ));
    }
    Ok(())
}

fn collect_redact_env_values(names: &[String]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for name in names {
        if let Ok(val) = std::env::var(name) {
            if !val.is_empty() {
                out.push((name.clone(), val));
            }
        }
    }
    out
}

fn check_payload_redaction(
    value: &JsonValue,
    env_secrets: &[(String, String)],
) -> Result<(), CmdErr> {
    let rendered = json_stringify(value);
    if let Some(hit) = find_secret_in_response(&rendered, env_secrets) {
        return Err(CmdErr::new(
            EXIT_POLICY,
            format!("redaction refused publish: matched {hit}"),
        ));
    }
    Ok(())
}

fn text_for_secret_scan(rel: &str, bytes: &[u8]) -> String {
    let packed = rel.ends_with(".bundle") || rel.contains(".bundle.part");
    if !packed {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let end = bytes
        .windows(4)
        .position(|w| w == b"PACK")
        .unwrap_or(bytes.len().min(4096));
    String::from_utf8_lossy(&bytes[..end.min(bytes.len())]).into_owned()
}

fn scan_dir_secrets(dir: &Path, env_secrets: &[(String, String)]) -> Result<(), CmdErr> {
    let mut names = Vec::new();
    collect_relative_files(dir, dir, &mut names)?;
    for rel in names {
        let bytes = fs::read(dir.join(&rel))
            .map_err(|e| CmdErr::new(EXIT_USAGE, format!("read {rel}: {e}")))?;
        let text = text_for_secret_scan(&rel, &bytes);
        if let Some(hit) = scan_for_secrets(&text, env_secrets) {
            return Err(CmdErr::new(
                EXIT_POLICY,
                format!("token-shaped string ({hit}) in {rel}"),
            ));
        }
    }
    Ok(())
}

fn scrub_secret_text(text: &str) -> String {
    let mut out = text.to_string();
    for prefix in TOKEN_PREFIXES {
        loop {
            let Some(pos) = out.find(prefix) else {
                break;
            };
            let after = pos + prefix.len();
            let extra: usize = out[after..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .map(char::len_utf8)
                .sum();
            out.replace_range(pos..after + extra, "[redacted]");
        }
    }
    out
}

fn scrub_literal_with_env(text: &str, env_secrets: &[(String, String)]) -> String {
    let mut out = text.to_string();
    for (_, value) in env_secrets {
        if !value.is_empty() {
            out = out.replace(value, "[redacted]");
        }
    }
    scrub_secret_text(&out)
}

fn scrub_with_env(text: &str, env_secrets: &[(String, String)]) -> String {
    let out = scrub_literal_with_env(text, env_secrets);
    let decoded = decode_u_escapes(&out);
    let scrubbed = if decoded == out {
        out
    } else {
        scrub_literal_with_env(&decoded, env_secrets)
    };
    let loose = scan_json_string_literals(&scrubbed, env_secrets, false);
    if matches!(loose, Ok(Some(_)) | Err(_)) {
        "[redacted]".to_string()
    } else {
        scrubbed
    }
}

const TOKEN_PREFIXES: &[&str] = &[
    "ghp_",
    "github_pat_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "hf_",
    "sk-",
    "-----BEGIN PRIVATE KEY-----",
    "-----BEGIN RSA PRIVATE KEY-----",
    "-----BEGIN OPENSSH PRIVATE KEY-----",
];

pub fn scan_for_secrets(text: &str, env_secrets: &[(String, String)]) -> Option<String> {
    for (name, val) in env_secrets {
        if !val.is_empty() && text.contains(val.as_str()) {
            return Some(format!("env:{name}"));
        }
    }
    for prefix in TOKEN_PREFIXES {
        if has_token_after_prefix(text, prefix) {
            return Some((*prefix).to_string());
        }
    }
    None
}

fn has_token_after_prefix(text: &str, prefix: &str) -> bool {
    let mut rest = text;
    while let Some(pos) = rest.find(prefix) {
        if prefix.starts_with("-----BEGIN") {
            return true;
        }
        let abs = text.len() - rest.len() + pos;
        if prefix_at_boundary(text, abs) {
            let after = &rest[pos + prefix.len()..];
            let token_len = after
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            if token_len >= 8 {
                return true;
            }
        }
        rest = &rest[pos + prefix.len()..];
    }
    false
}

fn prefix_at_boundary(text: &str, pos: usize) -> bool {
    if pos == 0 {
        return true;
    }
    match text[..pos].chars().next_back() {
        Some(ch) => !(ch.is_ascii_alphanumeric() || ch == '_'),
        None => true,
    }
}

// ---------------------------------------------------------------------------
// Minimal RFC 8259 JSON parser & serializer (zero extra dependencies)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    fn as_str(&self) -> Option<&str> {
        match self {
            JsonValue::Str(s) => Some(s),
            _ => None,
        }
    }

    fn as_int(&self) -> Option<i64> {
        match self {
            JsonValue::Int(n) => Some(*n),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            JsonValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            JsonValue::Array(a) => Some(a),
            _ => None,
        }
    }
}

fn json_get_field<'a>(v: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    match v {
        JsonValue::Object(map) => map.get(key),
        _ => None,
    }
}

fn json_get_path<'a>(mut v: &'a JsonValue, keys: &[&str]) -> Option<&'a JsonValue> {
    for k in keys {
        v = json_get_field(v, k)?;
    }
    Some(v)
}

fn json_req_str(v: &JsonValue, key: &str) -> Result<String, CmdErr> {
    json_get_field(v, key)
        .and_then(JsonValue::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| CmdErr::new(EXIT_INVALID, format!("missing string field {key}")))
}

fn json_opt_str(v: &JsonValue, key: &str) -> Option<String> {
    json_get_field(v, key)
        .and_then(JsonValue::as_str)
        .map(ToString::to_string)
}

fn json_req_int(v: &JsonValue, key: &str) -> Result<i64, CmdErr> {
    json_get_field(v, key)
        .and_then(JsonValue::as_int)
        .ok_or_else(|| CmdErr::new(EXIT_INVALID, format!("missing integer field {key}")))
}

fn json_opt_bool(v: &JsonValue, key: &str) -> Option<bool> {
    json_get_field(v, key).and_then(JsonValue::as_bool)
}

fn extract_string_array(v: &JsonValue, key: &str) -> Result<Vec<String>, CmdErr> {
    let arr = json_get_field(v, key)
        .and_then(JsonValue::as_array)
        .ok_or_else(|| CmdErr::new(EXIT_INVALID, format!("missing array field {key}")))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| CmdErr::new(EXIT_INVALID, format!("{key} element is not a string")))?;
        out.push(s.to_string());
    }
    Ok(out)
}

fn parse_json(input: &str) -> Result<JsonValue, String> {
    let mut p = JsonParser {
        bytes: input.as_bytes(),
        pos: 0,
        depth: 0,
    };
    let val = p.parse_value()?;
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err(format!("trailing bytes at offset {}", p.pos));
    }
    Ok(val)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\n' | b'\r')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<JsonValue, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'n') => self.parse_lit(b"null", JsonValue::Null),
            Some(b't') => self.parse_lit(b"true", JsonValue::Bool(true)),
            Some(b'f') => self.parse_lit(b"false", JsonValue::Bool(false)),
            Some(b'"') => self.parse_string().map(JsonValue::Str),
            Some(b'[') => self.nested(Self::parse_array),
            Some(b'{') => self.nested(Self::parse_object),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            other => Err(format!("unexpected byte {other:?} at {}", self.pos)),
        }
    }

    /// The report is untrusted, so nesting is capped before recursion can
    /// exhaust the stack.
    fn nested(
        &mut self,
        parse: fn(&mut Self) -> Result<JsonValue, String>,
    ) -> Result<JsonValue, String> {
        if self.depth >= MAX_JSON_DEPTH {
            return Err(format!(
                "nesting deeper than {MAX_JSON_DEPTH} at {}",
                self.pos
            ));
        }
        self.depth += 1;
        let val = parse(self);
        self.depth -= 1;
        val
    }

    fn parse_lit(&mut self, lit: &[u8], val: JsonValue) -> Result<JsonValue, String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("invalid literal at {}", self.pos))
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if b == b'"' {
                return Ok(out);
            }
            if b == b'\\' {
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| "unterminated escape".to_string())?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => out.push(self.parse_u16_escape()?),
                    _ => return Err(format!("invalid escape \\{}", esc as char)),
                }
            } else {
                let start = self.pos - 1;
                while self.pos < self.bytes.len()
                    && self.bytes[self.pos] != b'"'
                    && self.bytes[self.pos] != b'\\'
                {
                    self.pos += 1;
                }
                let s = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|e| format!("invalid utf8 in json string: {e}"))?;
                out.push_str(s);
            }
        }
        Err("unterminated string".to_string())
    }

    fn parse_u16_escape(&mut self) -> Result<char, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("short \\u escape".to_string());
        }
        let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| "bad \\u hex".to_string())?;
        self.pos += 4;
        let code = u32::from_str_radix(hex, 16).map_err(|_| "invalid \\u hex".to_string())?;
        char::from_u32(code).ok_or_else(|| "invalid unicode scalar".to_string())
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        let slice = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid number".to_string())?;
        if is_float {
            slice
                .parse::<f64>()
                .map(JsonValue::Float)
                .map_err(|e| format!("float: {e}"))
        } else {
            slice
                .parse::<i64>()
                .map(JsonValue::Int)
                .map_err(|e| format!("int: {e}"))
        }
    }

    fn parse_array(&mut self) -> Result<JsonValue, String> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(format!("expected , or ] at {}", self.pos)),
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, String> {
        self.pos += 1;
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(format!("expected object key at {}", self.pos));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("expected : at {}", self.pos));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => return Err(format!("expected , or }} at {}", self.pos)),
            }
        }
    }
}

fn json_stringify(v: &JsonValue) -> String {
    let mut out = String::new();
    write_json(v, &mut out);
    out
}

fn write_json(v: &JsonValue, out: &mut String) {
    match v {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonValue::Int(n) => out.push_str(&n.to_string()),
        JsonValue::Float(f) => out.push_str(&f.to_string()),
        JsonValue::Str(s) => write_json_str(s, out),
        JsonValue::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        JsonValue::Object(map) => {
            out.push('{');
            for (idx, (k, val)) in map.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_json_str(k, out);
                out.push(':');
                write_json(val, out);
            }
            out.push('}');
        }
    }
}

fn write_json_str(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

// ---------------------------------------------------------------------------
// Small utilities: sha256, paths, timestamps, nonce, shell quoting
// ---------------------------------------------------------------------------

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

fn check_safe_rel_path(rel: &str) -> Result<(), CmdErr> {
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(CmdErr::new(
            EXIT_INVALID,
            format!("absolute path rejected: {rel}"),
        ));
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir | Component::RootDir) {
            return Err(CmdErr::new(
                EXIT_INVALID,
                format!("unsafe relative path rejected: {rel}"),
            ));
        }
    }
    Ok(())
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

fn sh_quote(s: &str) -> String {
    let escaped = s.replace('\'', "'\\''");
    format!("'{escaped}'")
}

fn short_sha(sha: &str) -> &str {
    match sha.char_indices().nth(12) {
        Some((end, _)) => &sha[..end],
        None => sha,
    }
}

fn format_duration_short(secs: i64) -> String {
    if secs < 60 {
        return format!("{secs}s");
    }
    let mins = secs / 60;
    let rem = secs % 60;
    if rem == 0 {
        format!("{mins}m")
    } else {
        format!("{mins}m{rem}s")
    }
}

fn random_hex_16() -> String {
    let mut buf = [0u8; 16];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut buf).is_ok() {
            return buf.iter().map(|b| format!("{b:02x}")).collect();
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seed = format!("{nanos}-{}", std::process::id());
    sha256_hex(seed.as_bytes())[..32].to_string()
}

fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, m, d, hh, mm, ss) = epoch_to_utc(secs);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

fn epoch_to_utc(secs: i64) -> (i64, i64, i64, i64, i64, i64) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d, hh, mm, ss)
}

fn parse_rfc3339_ms(s: &str) -> Result<i64, CmdErr> {
    let bad = || CmdErr::new(EXIT_INVALID, format!("invalid RFC3339 timestamp: {s}"));
    let (date, rest) = s.split_once('T').ok_or_else(bad)?;
    let (y, m, d) = parse_ymd(date).ok_or_else(bad)?;
    let dim = days_in_month(y, m).ok_or_else(bad)?;
    if d < 1 || d > dim {
        return Err(bad());
    }
    let (time, zone) = split_zone(rest).ok_or_else(bad)?;
    let (hms, frac_ms) = split_fraction(time).ok_or_else(bad)?;
    let (hh, mm, ss) = parse_hms(hms).ok_or_else(bad)?;
    let offset = parse_zone_offset(zone).ok_or_else(bad)?;
    let days = days_from_civil(y, m, d).ok_or_else(bad)?;
    let local = days
        .checked_mul(86_400)
        .and_then(|secs| secs.checked_add(hh.checked_mul(3600)?))
        .and_then(|secs| secs.checked_add(mm.checked_mul(60)?))
        .and_then(|secs| secs.checked_add(ss))
        .ok_or_else(bad)?;
    let utc = local.checked_sub(offset).ok_or_else(bad)?;
    utc.checked_mul(1000)
        .and_then(|ms| ms.checked_add(frac_ms))
        .ok_or_else(bad)
}

fn parse_ymd(date: &str) -> Option<(i64, i64, i64)> {
    let mut parts = date.split('-');
    let ys = parts.next()?;
    let ms = parts.next()?;
    let ds = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if ys.len() != 4 || ms.len() != 2 || ds.len() != 2 {
        return None;
    }
    if !ys.bytes().all(|b| b.is_ascii_digit())
        || !ms.bytes().all(|b| b.is_ascii_digit())
        || !ds.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((ys.parse().ok()?, ms.parse().ok()?, ds.parse().ok()?))
}

fn parse_hms(hms: &str) -> Option<(i64, i64, i64)> {
    let mut parts = hms.split(':');
    let hh: i64 = parts.next()?.parse().ok()?;
    let mm: i64 = parts.next()?.parse().ok()?;
    let ss: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(0..=23).contains(&hh) || !(0..=59).contains(&mm) || ss > 60 {
        return None;
    }
    Some((hh, mm, ss))
}

fn days_in_month(year: i64, month: i64) -> Option<i64> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 if is_leap_year(year) => Some(29),
        2 => Some(28),
        _ => None,
    }
}

fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn split_zone(time: &str) -> Option<(&str, &str)> {
    if time.ends_with('Z') || time.ends_with('z') {
        return Some((&time[..time.len() - 1], "Z"));
    }
    let bytes = time.as_bytes();
    let mut i = bytes.len();
    while i > 0 {
        let b = bytes[i - 1];
        if b == b'+' || b == b'-' {
            return Some((&time[..i - 1], &time[i - 1..]));
        }
        if !(b.is_ascii_digit() || b == b':') {
            return None;
        }
        i -= 1;
    }
    None
}

fn split_fraction(time: &str) -> Option<(&str, i64)> {
    let Some((hms, frac)) = time.split_once('.') else {
        return Some((time, 0));
    };
    if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits = if frac.len() >= 3 { &frac[..3] } else { frac };
    let mut padded = digits.to_string();
    while padded.len() < 3 {
        padded.push('0');
    }
    Some((hms, padded.parse().ok()?))
}

fn parse_zone_offset(zone: &str) -> Option<i64> {
    if zone == "Z" || zone == "z" {
        return Some(0);
    }
    let (sign, rest) = if let Some(rest) = zone.strip_prefix('+') {
        (1i64, rest)
    } else if let Some(rest) = zone.strip_prefix('-') {
        (-1, rest)
    } else {
        return None;
    };
    let (hh, mm) = if let Some((h, m)) = rest.split_once(':') {
        (h, m)
    } else if rest.len() == 4 {
        (&rest[..2], &rest[2..])
    } else {
        return None;
    };
    if hh.len() != 2 || mm.len() != 2 {
        return None;
    }
    let hh: i64 = hh.parse().ok()?;
    let mm: i64 = mm.parse().ok()?;
    if hh > 23 || mm > 59 {
        return None;
    }
    Some(sign * (hh * 3600 + mm * 60))
}

fn days_from_civil(y: i64, m: i64, d: i64) -> Option<i64> {
    let y = if m <= 2 { y.checked_sub(1)? } else { y };
    let era = y.div_euclid(400);
    let yoe = y.checked_sub(era.checked_mul(400)?)?;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe
        .checked_mul(365)?
        .checked_add(yoe / 4)?
        .checked_sub(yoe / 100)?
        .checked_add(doy)?;
    era.checked_mul(146_097)?
        .checked_add(doe)?
        .checked_sub(719_468)
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<(), CmdErr> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)
        .map_err(|e| CmdErr::new(EXIT_USAGE, format!("stat {}: {e}", path.display())))?
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms)
        .map_err(|e| CmdErr::new(EXIT_USAGE, format!("chmod {}: {e}", path.display())))
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<(), CmdErr> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        key: String,
        prev: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &str, val: &str) -> Self {
            let prev = std::env::var(key).ok();
            std::env::set_var(key, val);
            Self {
                key: key.to_string(),
                prev,
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(&self.key, v),
                None => std::env::remove_var(&self.key),
            }
        }
    }

    #[test]
    fn parse_recipe_with_tools_siblings_and_standards() {
        let _lock = ENV_LOCK.lock().unwrap();
        let raw = r#"
version = 1
timeout = "45m"
max_jobs = 4

[tools]
python = "3.12"
go = { file = ".go-version" }

[[sibling]]
name = "rgpot"
repo = "OmniPotentRPC/rgpot"
rev = "pin:Cargo.toml"

[[job]]
name = "test"
os = "linux"
[[job.step]]
name = "install"
run = "python -m pip install -e '.[dev]'"
network = true
[[job.step]]
name = "unit"
run = "pytest -q"
timeout = "20m"

[[skip]]
job = "macos"
reason = "no macOS runner"

[standards]
required = true
blocking = false
"#;
        let recipe = parse_recipe_toml(raw).unwrap();
        assert_eq!(recipe.version, 1);
        assert_eq!(recipe.tools.len(), 2);
        assert_eq!(recipe.sibling.len(), 1);
        assert_eq!(recipe.job.len(), 1);
        assert_eq!(recipe.job[0].step.len(), 2);
        assert_eq!(recipe.skip.len(), 1);
        assert!(recipe.standards.unwrap().required);
    }

    #[test]
    fn workflow_derivation_handles_ubuntu_macos_and_secrets() {
        let _lock = ENV_LOCK.lock().unwrap();
        let yaml = r#"
name: CI
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-go@v5
        with:
          go-version-file: .go-version
      - name: unit
        run: go test ./...
      - name: publish
        run: echo "$TOKEN"
        env:
          TOKEN: ${{ secrets.API_KEY }}
  mac:
    runs-on: macos-14
    steps:
      - run: echo hi
"#;
        let mut recipe = Recipe {
            version: 1,
            timeout: default_timeout(),
            max_jobs: default_max_jobs(),
            tools: BTreeMap::new(),
            sibling: Vec::new(),
            job: Vec::new(),
            skip: Vec::new(),
            standards: None,
            logs_repo: None,
            tag: Vec::new(),
        };
        apply_workflow_jobs(
            &mut recipe,
            &parse_workflow_env(yaml),
            parse_workflow_jobs(yaml),
        );
        assert_eq!(recipe.job.len(), 1);
        assert_eq!(recipe.job[0].step.len(), 1);
        assert_eq!(recipe.job[0].step[0].run, "go test ./...");
        assert_eq!(
            recipe.tools.get("go"),
            Some(&ToolSpec::FromFile {
                file: ".go-version".to_string()
            })
        );
        assert!(recipe.skip.iter().any(|s| s.reason == "needs-secret"));
        assert!(recipe
            .skip
            .iter()
            .any(|s| s.job == "mac" && s.reason == "skipped: os"));
    }

    #[test]
    fn workflow_matrix_stops_at_max_jobs() {
        let _lock = ENV_LOCK.lock().unwrap();
        let yaml = r#"
jobs:
  test:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        py: ["3.11", "3.12", "3.13", "3.14", "3.15"]
    steps:
      - name: unit
        run: pytest -q
"#;
        let mut recipe = Recipe {
            version: 1,
            timeout: default_timeout(),
            max_jobs: 4,
            tools: BTreeMap::new(),
            sibling: Vec::new(),
            job: Vec::new(),
            skip: Vec::new(),
            standards: None,
            logs_repo: None,
            tag: Vec::new(),
        };
        apply_workflow_jobs(
            &mut recipe,
            &parse_workflow_env(yaml),
            parse_workflow_jobs(yaml),
        );
        assert_eq!(recipe.job.len(), 4);
        assert_eq!(recipe.skip.len(), 1);
        assert!(recipe.skip[0].reason.contains("max_jobs"));
    }

    #[test]
    fn split_bundle_writes_parts_over_the_limit() {
        let _lock = ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("repo.bundle");
        fs::write(&bundle, vec![7u8; 3 * 1024 * 1024]).unwrap();
        let parts = split_bundle_if_needed(&bundle, 1).unwrap();
        assert_eq!(parts, 3);
        assert!(!bundle.exists());
        assert!(dir.path().join("repo.bundle.part00").is_file());
        assert!(dir.path().join("repo.bundle.part02").is_file());
    }

    #[test]
    fn bundle_part_names_sort_in_numeric_order() {
        let bundle = PathBuf::from("repo.bundle");
        let labels: Vec<String> = (0..101)
            .map(|idx| {
                bundle_part_name(&bundle, idx, 101)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        let mut sorted = labels.clone();
        sorted.sort();
        assert_eq!(labels, sorted);
        assert!(labels[99] < labels[100]);
    }

    #[test]
    fn redaction_detects_env_and_token_patterns() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set("KITLINE_TEST_SECRET_X", "my-secret-value-12345");
        let env_vals = collect_redact_env_values(&["KITLINE_TEST_SECRET_X".to_string()]);
        assert!(scan_for_secrets("leak my-secret-value-12345 here", &env_vals).is_some());
        assert!(scan_for_secrets("token ghp_1234567890abcdef", &[]).is_some());
        assert!(scan_for_secrets("clean log output", &env_vals).is_none());
        assert!(scan_for_secrets("task-management", &[]).is_none());
        assert!(scan_for_secrets("token sk-abcdefghij", &[]).is_some());
    }

    #[test]
    fn overall_exit_code_mapping() {
        let _lock = ENV_LOCK.lock().unwrap();
        assert_eq!(overall_exit_code("PASS", false), EXIT_PASS);
        assert_eq!(overall_exit_code("FAIL", false), EXIT_FAIL);
        assert_eq!(overall_exit_code("ERROR", false), EXIT_INFRA);
        assert_eq!(overall_exit_code("PASS", true), EXIT_INFRA);
    }

    #[test]
    fn rfc3339_roundtrip_and_comparison() {
        let _lock = ENV_LOCK.lock().unwrap();
        let t0 = parse_rfc3339_ms("2026-12-20T16:40:03Z").unwrap();
        let t1 = parse_rfc3339_ms("2026-12-20T16:52:41Z").unwrap();
        assert_eq!(t1 - t0, 758_000);
    }

    fn recipe_from_workflow(yaml: &str) -> Recipe {
        let mut recipe = Recipe {
            version: 1,
            timeout: default_timeout(),
            max_jobs: 4,
            tools: BTreeMap::new(),
            sibling: Vec::new(),
            job: Vec::new(),
            skip: Vec::new(),
            standards: None,
            logs_repo: None,
            tag: Vec::new(),
        };
        apply_workflow_jobs(
            &mut recipe,
            &parse_workflow_env(yaml),
            parse_workflow_jobs(yaml),
        );
        recipe
    }

    #[test]
    fn matrix_expands_before_runs_on_classification() {
        let yaml = r#"
jobs:
  test:
    runs-on: ${{ matrix.os }}
    strategy:
      matrix:
        os: [ubuntu-latest, macos-latest]
    steps:
      - name: unit
        run: pytest -q
"#;
        let recipe = recipe_from_workflow(yaml);
        assert!(
            recipe
                .job
                .iter()
                .any(|job| job.step.iter().any(|s| s.run == "pytest -q")),
            "ubuntu cell should run: {recipe:?}"
        );
        assert!(recipe
            .skip
            .iter()
            .any(|s| { s.reason == "skipped: os" && s.job.contains("macos") }));
        assert!(!recipe.job.iter().any(|job| job.name.contains("macos")));
    }

    #[test]
    fn include_only_matrix_and_exclude_are_applied() {
        let yaml = r#"
jobs:
  eessi:
    runs-on: ${{ matrix.os }}
    strategy:
      matrix:
        include:
          - os: ubuntu-24.04
          - os: ubuntu-24.04-arm
    steps:
      - run: echo build
"#;
        let recipe = recipe_from_workflow(yaml);
        assert_eq!(recipe.job.len(), 2, "{recipe:?}");
        assert!(recipe
            .job
            .iter()
            .all(|job| job.step.iter().any(|s| s.run == "echo build")));

        let excluded = r#"
jobs:
  test:
    runs-on: ${{ matrix.os }}
    strategy:
      matrix:
        os: [ubuntu-latest, macos-latest]
        exclude:
          - os: macos-latest
    steps:
      - run: pytest -q
"#;
        let recipe = recipe_from_workflow(excluded);
        assert_eq!(recipe.job.len(), 1, "{recipe:?}");
        assert!(recipe
            .skip
            .iter()
            .all(|s| s.reason != "skipped: os" || !s.job.contains("macos")));
        assert!(recipe.job[0].step.iter().any(|s| s.run == "pytest -q"));
    }

    #[test]
    fn block_list_and_missing_runs_on_are_not_linux() {
        let yaml = r#"
jobs:
  win:
    runs-on:
      - windows-latest
    steps:
      - run: echo windows-only
  bare:
    steps:
      - run: echo missing
  grouped:
    runs-on:
      group: windows-pool
    steps:
      - run: echo grouped
"#;
        let recipe = recipe_from_workflow(yaml);
        assert!(recipe.job.is_empty(), "{recipe:?}");
        assert!(recipe
            .skip
            .iter()
            .any(|s| s.job == "win" && s.reason == "skipped: os"));
        assert!(recipe
            .skip
            .iter()
            .any(|s| s.job == "bare" && s.reason == "skipped: os"));
        assert!(recipe
            .skip
            .iter()
            .any(|s| s.job == "grouped" && s.reason == "skipped: os"));
    }

    #[test]
    fn structural_keys_ignore_trailing_comments() {
        let yaml = r#"
jobs: # ci
  test: # unit
    runs-on: ubuntu-latest
    steps: # list
      - run: echo from-workflow
"#;
        let recipe = recipe_from_workflow(yaml);
        assert!(
            recipe
                .job
                .iter()
                .any(|job| job.step.iter().any(|s| s.run == "echo from-workflow")),
            "{recipe:?}"
        );
    }

    #[test]
    fn job_env_secret_skips_the_step_and_is_not_copied() {
        let yaml = r#"
jobs:
  test:
    runs-on: ubuntu-latest
    env:
      TOKEN: ${{ secrets.API_KEY }}
      OTHER: ${{ secrets['API_KEY'] }}
    steps:
      - name: unit
        run: echo "$TOKEN"
      - name: other
        run: echo "$OTHER"
      - name: plain
        run: echo hello
"#;
        let recipe = recipe_from_workflow(yaml);
        assert!(
            recipe.skip.iter().any(|s| s.reason == "needs-secret"),
            "{recipe:?}"
        );
        assert!(recipe.job.iter().all(|job| {
            job.env
                .values()
                .all(|v| !v.contains("secrets.") && !v.contains("secrets["))
        }));
        let runs: Vec<&str> = recipe
            .job
            .iter()
            .flat_map(|job| job.step.iter().map(|s| s.run.as_str()))
            .collect();
        assert!(runs.contains(&"echo hello"), "{runs:?}");
        assert!(!runs
            .iter()
            .any(|run| run.contains("TOKEN") || run.contains("OTHER")));
    }

    #[test]
    fn download_artifact_is_listed_as_skipped() {
        let yaml = r#"
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v4
      - name: unit
        run: pytest -q
"#;
        let recipe = recipe_from_workflow(yaml);
        assert!(
            recipe.skip.iter().any(|s| {
                s.reason
                    .contains("unsupported action: actions/download-artifact")
            }),
            "{recipe:?}"
        );
        assert!(recipe
            .job
            .iter()
            .any(|job| job.step.iter().any(|s| s.run == "pytest -q")));
    }

    #[test]
    fn rfc3339_applies_offsets_and_rejects_impossible_days() {
        let z = parse_rfc3339_ms("2026-12-20T18:00:00Z").unwrap();
        let plus = parse_rfc3339_ms("2026-12-20T23:00:00+05:00").unwrap();
        assert_eq!(plus, z);
        let minus = parse_rfc3339_ms("2026-12-20T16:00:00-02:00").unwrap();
        assert_eq!(minus, z);
        let frac = parse_rfc3339_ms("2026-12-20T18:00:00.5Z").unwrap();
        assert_eq!(frac - z, 500);
        assert!(parse_rfc3339_ms("2026-12-20T18:00:00").is_err());
        assert!(parse_rfc3339_ms("2026-02-31T00:00:00Z").is_err());
        assert!(parse_rfc3339_ms("2026-02-29T00:00:00Z").is_err());
        assert!(parse_rfc3339_ms("2024-02-29T00:00:00Z").is_ok());
        assert!(parse_rfc3339_ms("2026-04-31T00:00:00Z").is_err());
    }

    #[test]
    fn slug_comes_from_origin_then_directory() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("slugrepo");
        fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?} {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-q"]);
        assert_eq!(derive_repo_slug(&repo), "slugrepo");
        run(&[
            "remote",
            "add",
            "origin",
            "https://github.com/octo/demo.git",
        ]);
        assert_eq!(derive_repo_slug(&repo), "octo/demo");
        run(&[
            "remote",
            "set-url",
            "origin",
            "git@github.com:octo/widget.git",
        ]);
        assert_eq!(derive_repo_slug(&repo), "octo/widget");
        run(&[
            "remote",
            "set-url",
            "origin",
            "ssh://git@github.com/octo/ssh.git",
        ]);
        assert_eq!(derive_repo_slug(&repo), "octo/ssh");
        run(&[
            "remote",
            "set-url",
            "origin",
            "https://user:ghp_1234567890abcdef@github.com/octo/safe.git",
        ]);
        let slug = derive_repo_slug(&repo);
        assert_eq!(slug, "octo/safe");
        assert!(!slug.contains('@'));
        assert!(!slug.contains("ghp_"));
    }

    #[test]
    fn matrix_values_reach_env_run_and_runs_on() {
        let yaml = r#"
jobs:
  build:
    runs-on: ${{ matrix.os || 'ubuntu-latest' }}
    strategy:
      matrix:
        os: [ubuntu-latest, macos-latest]
        target: [x86_64-unknown-linux-musl]
    env:
      TARGET: ${{ matrix.target }}
    steps:
      - run: echo target=${{ matrix.target }}
"#;
        let recipe = recipe_from_workflow(yaml);
        let linux: Vec<_> = recipe.job.iter().filter(|job| job.os == "linux").collect();
        assert_eq!(linux.len(), 1, "{recipe:?}");
        assert_eq!(
            linux[0].env.get("TARGET").map(String::as_str),
            Some("x86_64-unknown-linux-musl")
        );
        assert_eq!(
            linux[0].step[0].run,
            "echo target=x86_64-unknown-linux-musl"
        );
        assert!(recipe
            .skip
            .iter()
            .any(|skip| skip.reason == "skipped: os" && skip.job.contains("macos")));
        assert!(!recipe.job.iter().any(|job| job.name.contains("macos")));

        let bracket = r#"
jobs:
  test:
    runs-on: ${{ matrix['os'] }}
    strategy:
      matrix:
        os: [ubuntu-latest, macos-latest]
    steps:
      - run: echo hi
"#;
        let recipe = recipe_from_workflow(bracket);
        assert_eq!(recipe.job.len(), 1, "{recipe:?}");
        assert!(recipe.job[0].step.iter().any(|step| step.run == "echo hi"));
        assert!(recipe
            .skip
            .iter()
            .any(|skip| skip.reason == "skipped: os" && skip.job.contains("macos")));

        let quoted = r#"
jobs:
  test:
    runs-on: ${{ matrix["os"] }}
    strategy:
      matrix:
        include: [{os: ubuntu-latest}, {os: macos-latest}]
    steps:
      - run: echo inline
"#;
        let recipe = recipe_from_workflow(quoted);
        assert_eq!(recipe.job.len(), 1, "{recipe:?}");
        assert_eq!(recipe.job[0].step[0].run, "echo inline");
        assert!(recipe
            .skip
            .iter()
            .any(|skip| skip.reason == "skipped: os" && skip.job.contains("macos")));

        let unresolved = r#"
jobs:
  test:
    runs-on: ${{ format('ubuntu-latest') }}
    steps:
      - run: echo hi
"#;
        let recipe = recipe_from_workflow(unresolved);
        assert!(recipe.job.is_empty(), "{recipe:?}");
        assert!(recipe
            .skip
            .iter()
            .any(|skip| { skip.reason == "skipped: unsupported runs-on expression" }));
    }

    #[test]
    fn workflow_and_matrix_secrets_are_not_exported() {
        let yaml = r#"
env:
  TOKEN: ${{ secrets.API_KEY }}
jobs:
  read:
    runs-on: ubuntu-latest
    steps:
      - run: echo "$TOKEN"
      - run: echo "${{ env.TOKEN }}"
      - run: echo plain
  override:
    runs-on: ubuntu-latest
    env:
      TOKEN: plain-value
    steps:
      - run: echo "$TOKEN"
  matrix:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        include:
          - token: ${{ secrets.API_KEY }}
    steps:
      - name: leak
        run: echo "$MATRIX_TOKEN"
      - name: direct
        run: echo "${{ matrix.token }}"
      - name: plain
        run: echo hello
"#;
        let recipe = recipe_from_workflow(yaml);
        let read = recipe.job.iter().find(|job| job.name == "read").unwrap();
        assert!(read.step.iter().any(|step| step.run == "echo plain"));
        assert!(!read.step.iter().any(|step| step.run.contains("TOKEN")));
        assert!(!read.env.contains_key("TOKEN"));
        assert!(recipe
            .skip
            .iter()
            .any(|skip| { skip.job.starts_with("read/") && skip.reason == "needs-secret" }));
        let over = recipe
            .job
            .iter()
            .find(|job| job.name == "override")
            .unwrap();
        assert_eq!(
            over.env.get("TOKEN").map(String::as_str),
            Some("plain-value")
        );
        assert!(over.step.iter().any(|step| step.run == "echo \"$TOKEN\""));
        let matrix = recipe.job.iter().find(|job| job.name == "matrix").unwrap();
        assert!(matrix.step.iter().any(|step| step.run == "echo hello"));
        assert!(!matrix.step.iter().any(|step| step.run.contains("TOKEN")));
        assert!(!matrix.env.keys().any(|key| key.contains("TOKEN")));
        assert!(!matrix.name.contains("secrets"));
        assert!(recipe
            .skip
            .iter()
            .any(|skip| { skip.reason == "needs-secret" && skip.job == "matrix/leak" }));
        assert!(recipe
            .skip
            .iter()
            .any(|skip| { skip.reason == "needs-secret" && skip.job == "matrix/direct" }));
        assert!(recipe.job.iter().all(|job| !job.name.contains("secrets")));
    }

    #[test]
    fn pin_requires_the_exact_repository_name() {
        let tools_rev = "5be4e09cf48f090f914b06fa6855995f9a7ff663";
        let dep_rev = "2c9b7a24471542367616f90e314dfdd8136eb717";
        let text = format!(
            "tools = {{ git = \"https://github.com/owner/dep-tools\", rev = \"{tools_rev}\" }}\n\
             dep = {{ git = \"https://github.com/owner/dep.git\", rev = \"{dep_rev}\" }}\n"
        );
        assert_eq!(
            extract_pin_rev(&text, "owner/dep").as_deref(),
            Some("2c9b7a24471542367616f90e314dfdd8136eb717")
        );
        assert!(extract_pin_rev(&text, "owner/missing").is_none());
        assert!(extract_pin_rev(&text, "owner/dep-tools").is_some());

        let mut body = String::from("https://github.com/owner/sib\nrev = \"abc123def\"\n");
        let pos = body.find("owner/sib").unwrap();
        let cut = pos + "owner/sib".len() + 800;
        while body.len() + 1 < cut {
            body.push('a');
        }
        body.push('é');
        assert_eq!(
            extract_pin_rev(&body, "owner/sib").as_deref(),
            Some("abc123def")
        );
    }

    #[test]
    fn multiline_run_block_keeps_a_short_multibyte_line() {
        let yaml = "\
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - run: |
          echo hello
         é
";
        let recipe = recipe_from_workflow(yaml);
        assert_eq!(recipe.job.len(), 1, "{recipe:?}");
        assert!(recipe.job[0].step[0].run.contains('é'), "{recipe:?}");
    }

    #[test]
    fn rfc3339_rejects_years_that_are_not_four_digits() {
        assert!(parse_rfc3339_ms("300000000000-01-01T00:00:00Z").is_err());
        assert!(parse_rfc3339_ms("999999999999999999-01-01T00:00:00Z").is_err());
        assert!(parse_rfc3339_ms("2026-1-01T00:00:00Z").is_err());
        assert!(parse_rfc3339_ms("2026-01-1T00:00:00Z").is_err());
        assert!(parse_rfc3339_ms("9999-12-31T23:59:59Z").is_ok());
    }

    #[test]
    fn gh_early_exit_with_a_large_body_keeps_redacted_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("gh");
        fs::write(
            &stub,
            "#!/bin/sh\nprintf '%s\\n' 'super-secret-value-xyz' >&2\nexit 1\n",
        )
        .unwrap();
        set_executable(&stub).unwrap();
        let req = PlannedRequest {
            method: "POST".to_string(),
            endpoint: "/repos/octo/demo/statuses/abc123".to_string(),
            body: JsonValue::Str("x".repeat(1 << 20)),
        };
        let err = call_gh_api(
            &stub,
            &req,
            &[("RED".to_string(), "super-secret-value-xyz".to_string())],
        )
        .unwrap_err();
        assert_eq!(err.code, EXIT_API);
        assert!(!err.msg.contains("write gh stdin"), "{}", err.msg);
        assert!(!err.msg.contains("Broken pipe"), "{}", err.msg);
        assert!(!err.msg.contains("super-secret-value-xyz"), "secret leaked");
        assert!(err.msg.contains("[redacted]"), "{}", err.msg);
    }

    #[test]
    fn json_nesting_is_capped() {
        let ok = format!(
            "{}{}",
            "[".repeat(MAX_JSON_DEPTH),
            "]".repeat(MAX_JSON_DEPTH)
        );
        assert!(parse_json(&ok).is_ok());
        let deep = format!("{}{}", "[".repeat(200_000), "]".repeat(200_000));
        let err = parse_json(&deep).unwrap_err();
        assert!(err.contains("nesting deeper than"), "{err}");
        let objects = format!("{}1{}", "{\"a\":".repeat(200_000), "}".repeat(200_000));
        assert!(parse_json(&objects).is_err());
    }

    #[test]
    fn short_sha_cuts_on_a_char_boundary() {
        assert_eq!(short_sha(""), "");
        assert_eq!(short_sha("abc"), "abc");
        assert_eq!(short_sha("0123456789abcdef"), "0123456789ab");
        assert_eq!(short_sha("aaaaaaaaaaaé0123"), "aaaaaaaaaaaé");
        assert_eq!(short_sha("ééééé€extra"), "ééééé€extra");
        let long = "é".repeat(14);
        let want = "é".repeat(12);
        assert_eq!(short_sha(&long), want.as_str());
    }

    #[test]
    fn pin_reads_a_rev_written_before_the_name_on_the_same_line() {
        let dep_rev = "39d560f9072fe04c31108c64e26bbbed2f4295cd";
        let other_rev = "352a82d7e321bc9b1037f9dc962cd70653450a6a";
        let inline = format!(
            "dep = {{ rev = \"{dep_rev}\", git = \"https://github.com/owner/dep\" }}\n\
             other = {{ rev = \"{other_rev}\", git = \"https://github.com/owner/other\" }}\n"
        );
        assert_eq!(
            extract_pin_rev(&inline, "owner/dep").as_deref(),
            Some(dep_rev)
        );
        assert_eq!(
            extract_pin_rev(&inline, "owner/other").as_deref(),
            Some(other_rev)
        );

        let table = format!(
            "[dependencies.dep]\ngit = \"https://github.com/owner/dep\"\nrev = \"{dep_rev}\"\n\n\
             [dependencies.other]\nrev = \"{other_rev}\"\n"
        );
        assert_eq!(
            extract_pin_rev(&table, "owner/dep").as_deref(),
            Some(dep_rev)
        );

        let bare = format!(
            "[dependencies.dep]\ngit = \"https://github.com/owner/dep\"\n\n\
             [dependencies.other]\nrev = \"{other_rev}\"\n"
        );
        assert!(extract_pin_rev(&bare, "owner/dep").is_none());
    }

    #[test]
    fn secret_fields_are_found_after_json_decoding() {
        let parse = |text: &str| match parse_json(text) {
            Ok(doc) => doc,
            Err(_) => panic!("fixture is valid JSON"),
        };
        let escaped = parse("{\"sha\": \"\\u0067hp_1234567890abcdef1234\"}");
        assert_eq!(find_secret_field(&escaped, &[]).as_deref(), Some("ghp_"));
        let nested = parse("{\"steps\": [{\"id\": \"x ghp_1234567890abcdef1234\"}]}");
        assert_eq!(find_secret_field(&nested, &[]).as_deref(), Some("ghp_"));
        let keyed = parse("{\"ghp_1234567890abcdef1234\": 1}");
        assert_eq!(find_secret_field(&keyed, &[]).as_deref(), Some("ghp_"));
        let tail = parse("{\"steps\": [{\"tail\": [\"ghp_1234567890abcdef1234\"]}]}");
        assert!(find_secret_field(&tail, &[]).is_none());
        let clean = parse("{\"sha\": \"0123456789ab\", \"n\": 3}");
        assert!(find_secret_field(&clean, &[]).is_none());
        let env = vec![("RED".to_string(), "plain-secret-value-xyz".to_string())];
        let by_env = parse("{\"sha\": \"\\u0070lain-secret-value-xyz\"}");
        assert_eq!(find_secret_field(&by_env, &env).as_deref(), Some("env:RED"));
        let refused = refuse_secret_fields(&by_env, "report.json", &env).unwrap_err();
        assert_eq!(refused.code, EXIT_POLICY);
        assert!(
            !refused.msg.contains("plain-secret-value-xyz"),
            "{}",
            refused.msg
        );
    }

    #[test]
    fn fence_outgrows_every_backtick_run() {
        assert_eq!(fence_for(""), "```");
        assert_eq!(fence_for("one `tick` and ``two"), "```");
        assert_eq!(fence_for("a\n```\nb"), "````");
        assert_eq!(fence_for("   ```   \n"), "````");
        assert_eq!(fence_for("\r\n ```` \r\n"), "`````");
        assert_eq!(fence_for("`````"), "``````");
        assert_eq!(fence_for("```\n````\n`"), "`````");
    }

    #[test]
    fn sanitize_inline_blocks_newlines_and_fence_runs() {
        assert_eq!(sanitize_inline("develop"), "develop");
        assert_eq!(sanitize_inline("run `make`"), "run `make`");
        let branch = sanitize_inline("dev\n```\nextra");
        assert!(!branch.contains('\n'), "{branch}");
        assert!(!branch.contains('`'), "{branch}");
        let os = sanitize_inline("linux\r\n~~~\r\n   ````   ");
        assert!(!os.contains('\r') && !os.contains('\n'), "{os}");
        assert!(!os.contains("~~~") && !os.contains("```"), "{os}");
    }

    #[test]
    fn step_input_that_reads_a_secret_env_is_needs_secret() {
        let yaml = r#"
env:
  TOKEN: ${{ secrets.API_KEY }}
jobs:
  test:
    runs-on: ubuntu-latest
    env:
      JOB_TOKEN: ${{ secrets['JOB_KEY'] }}
    steps:
      - name: deploy
        uses: owner/deploy@v1
        with:
          token: ${{ env.TOKEN }}
      - name: via-job
        uses: owner/other@v1
        with:
          token: ${{ env.JOB_TOKEN || 'none' }}
      - name: via-step-env
        run: echo hi
        env:
          COPY: ${{ env.TOKEN }}
      - name: plain
        run: echo hello
"#;
        let recipe = recipe_from_workflow(yaml);
        let skipped: Vec<&str> = recipe
            .skip
            .iter()
            .filter(|s| s.reason == "needs-secret")
            .map(|s| s.job.as_str())
            .collect();
        assert_eq!(
            skipped,
            ["test/deploy", "test/via-job", "test/via-step-env"],
            "{recipe:?}"
        );
        let runs: Vec<&str> = recipe
            .job
            .iter()
            .flat_map(|job| job.step.iter().map(|s| s.run.as_str()))
            .collect();
        assert_eq!(runs, ["echo hello"], "{recipe:?}");
    }

    #[test]
    fn checked_json_reads_decoded_strings_and_tails() {
        let env = vec![("RED".to_string(), "a\"b-secret".to_string())];
        let quoted = JsonValue::Str("x a\"b-secret y".to_string());
        assert!(!json_stringify(&quoted).contains("a\"b-secret"));
        let err = render_checked_json(&quoted, &env).unwrap_err();
        assert_eq!(err.code, EXIT_POLICY);
        assert!(!err.msg.contains("b-secret"), "{}", err.msg);

        let parse = |text: &str| match parse_json(text) {
            Ok(doc) => doc,
            Err(_) => panic!("fixture is valid JSON"),
        };
        let tail = parse("{\"tail\": [\"ghp_1234567890abcdef1234\"]}");
        assert!(find_secret_field(&tail, &[]).is_none());
        let err = render_checked_json(&tail, &[]).unwrap_err();
        assert_eq!(err.code, EXIT_POLICY);
        assert!(!err.msg.contains("1234567890"), "{}", err.msg);

        let clean = parse("{\"n\": 3, \"ok\": \"fine\"}");
        let shown = render_checked_json(&clean, &[]).unwrap();
        assert_eq!(shown, "{\"n\":3,\"ok\":\"fine\"}");
    }

    #[test]
    fn response_scan_decodes_json_escapes() {
        let esc = "{\"id\":\"\\u0067hp_1234567890abcdef1234\"}";
        assert_eq!(find_secret_in_response(esc, &[]).as_deref(), Some("ghp_"));
        let raw = "{\"id\":\"ghp_1234567890abcdef1234\"}";
        assert_eq!(find_secret_in_response(raw, &[]).as_deref(), Some("ghp_"));
        let dup = "{\"id\":\"\\u0067hp_1234567890abcdef1234\",\"id\":\"ok\"}";
        assert_eq!(find_secret_in_response(dup, &[]).as_deref(), Some("ghp_"));
        let surr = "{\"note\":\"\\uD83D\\uDE00\",\"id\":\"\\u0067hp_1234567890abcdef1234\"}";
        assert_eq!(find_secret_in_response(surr, &[]).as_deref(), Some("ghp_"));
        let lone = "{\"note\":\"\\ud800\",\"id\":\"\\u0067hp_1234567890abcdef1234\"}";
        assert_eq!(find_secret_in_response(lone, &[]).as_deref(), Some("ghp_"));
        let deep = format!(
            "{}{{\"id\":\"\\u0067hp_1234567890abcdef1234\"}}{}",
            "[".repeat(200),
            "]".repeat(200)
        );
        assert_eq!(find_secret_in_response(&deep, &[]).as_deref(), Some("ghp_"));
        let trailing = "{\"id\":\"\\u0067hp_1234567890abcdef1234\"} junk";
        assert_eq!(
            find_secret_in_response(trailing, &[]).as_deref(),
            Some("ghp_")
        );
        assert_eq!(
            find_secret_in_response("{\"id\":\"unterminated", &[]).as_deref(),
            Some("unscannable-json")
        );
        assert_eq!(
            find_secret_in_response("{\"id\":\"\\u006\"}", &[]).as_deref(),
            Some("unscannable-json")
        );
        let env = vec![("RED".to_string(), "plain-secret-value-xyz".to_string())];
        let by_env = "{\"note\":\"\\uD83D\\uDE00\",\"id\":\"\\u0070lain-secret-value-xyz\"}";
        assert_eq!(
            find_secret_in_response(by_env, &env).as_deref(),
            Some("env:RED")
        );
        let scrubbed = scrub_with_env(esc, &[]);
        assert!(!scrubbed.contains("1234567890abcdef1234"), "{scrubbed}");
        assert!(scrubbed.contains("[redacted]"), "{scrubbed}");
        let scrubbed_env = scrub_with_env(by_env, &env);
        assert!(
            !scrubbed_env.contains("plain-secret-value-xyz"),
            "{scrubbed_env}"
        );
        assert!(scrubbed_env.contains("[redacted]"), "{scrubbed_env}");
        assert!(find_secret_in_response("{\"id\":7}", &[]).is_none());
        assert!(find_secret_in_response("not json", &[]).is_none());
    }

    #[test]
    fn base64_encode_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn logs_repo_path_rejects_traversal_and_non_hex_sha() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            logs_repo_path("HaoZeke/demo", sha).unwrap(),
            format!("HaoZeke/demo/{sha}.md")
        );
        assert!(logs_repo_path("../demo", sha).is_err());
        assert!(logs_repo_path("owner/..", sha).is_err());
        assert!(logs_repo_path("owner/a/b", sha).is_err());
        assert!(logs_repo_path("owner/demo", "not-a-hex-sha").is_err());
    }

    #[test]
    fn loose_log_scan_keeps_plain_quotes_and_reads_escapes() {
        let quoted = "echo \"hello\nbuild failed\n";
        assert!(find_secret_in_loose_text(quoted, &[]).is_none(), "{quoted}");
        assert_eq!(
            find_secret_in_response(quoted, &[]).as_deref(),
            Some("unscannable-json")
        );
        let hidden = "note \"open\n{\"id\":\"\\u0067hp_1234567890abcdef1234\"}";
        assert_eq!(
            find_secret_in_loose_text(hidden, &[]).as_deref(),
            Some("ghp_")
        );
        let env = vec![("RED".to_string(), "a\"b-secret-value-xyz".to_string())];
        let escaped = "log \"a\\\"b-secret-value-xyz";
        assert_eq!(
            find_secret_in_loose_text(escaped, &env).as_deref(),
            Some("env:RED")
        );
    }

    #[test]
    fn repo_slug_errors_name_their_source() {
        let flag = check_repo_slug("../bad", "--logs-repo", EXIT_USAGE);
        let err = flag.unwrap_err();
        assert_eq!(err.code, EXIT_USAGE);
        assert_eq!(err.msg, "--logs-repo must be OWNER/NAME");
        let recipe = check_repo_slug("a/b/c", "logs_repo in recipe.toml", EXIT_INVALID);
        let err = recipe.unwrap_err();
        assert_eq!(err.code, EXIT_INVALID);
        assert_eq!(err.msg, "logs_repo in recipe.toml must be OWNER/NAME");
        assert!(check_repo_slug("HaoZeke/agent-ci-logs", "--logs-repo", EXIT_USAGE).is_ok());
        let repo = require_repo_slug("nope").unwrap_err();
        assert_eq!(repo.msg, "--repo must be OWNER/NAME");
        assert_eq!(repo.code, EXIT_USAGE);
    }
}
