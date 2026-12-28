use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

static N: AtomicU64 = AtomicU64::new(0);
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvVar {
    key: String,
    prev: Option<std::ffi::OsString>,
}

impl EnvVar {
    fn set(key: &str, val: &str) -> Self {
        let prev = std::env::var_os(key);
        std::env::set_var(key, val);
        Self {
            key: key.to_string(),
            prev,
        }
    }
}

impl Drop for EnvVar {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var(&self.key, v),
            None => std::env::remove_var(&self.key),
        }
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("kitline-report-cli-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_DATE", "2026-12-20T12:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-12-20T12:00:00Z")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn kitline(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kitline"))
        .env_remove("KITLINE_REPORT_LOGS_REPO")
        .args(args)
        .output()
        .unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "develop"]);
    git(dir, &["config", "user.name", "Test User"]);
    git(dir, &["config", "user.email", "test@example.invalid"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
    // Git reads the user's XDG ignore file even with an empty global config.
    // Keep recipe inputs independent of patterns on the host.
    git(dir, &["config", "core.excludesFile", ".git/info/exclude"]);
    // The commit that a runner's clone already has.
    git(dir, &["commit", "-q", "--allow-empty", "-m", "chore: base"]);
}

/// The commit that `init_repo` made.
fn base_of(repo: &Path, sha: &str) -> String {
    git(repo, &["rev-list", "--max-parents=0", sha])
}

fn commit_file(dir: &Path, name: &str, body: &str, message: &str) -> (String, String) {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
    git(dir, &["add", name]);
    git(dir, &["commit", "-q", "-m", message]);
    let sha = git(dir, &["rev-parse", "HEAD"]);
    let tree = git(dir, &["rev-parse", "HEAD^{tree}"]);
    (sha, tree)
}

fn echo_recipe() -> String {
    [
        "version = 1",
        "timeout = \"20s\"",
        "max_jobs = 2",
        "",
        "[[job]]",
        "name = \"test\"",
        "os = \"linux\"",
        "[[job.step]]",
        "name = \"unit\"",
        "run = \"echo ok\"",
        "",
    ]
    .join("\n")
}

fn init_repo_with_recipe(dir: &Path) -> (String, String) {
    init_repo(dir);
    commit_file(dir, ".agent-ci.toml", &echo_recipe(), "chore: add recipe")
}

fn write_sums(dir: &Path) {
    let mut names = Vec::new();
    fn walk(base: &Path, cur: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(cur).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel != "SHA256SUMS" {
                    out.push(rel);
                }
            }
        }
    }
    walk(dir, dir, &mut names);
    names.sort();
    let mut body = String::new();
    for rel in names {
        let bytes = fs::read(dir.join(&rel)).unwrap();
        body.push_str(&format!("{}  {rel}\n", sha256_hex(&bytes)));
    }
    fs::write(dir.join("SHA256SUMS"), body).unwrap();
}

struct ReportSpec<'a> {
    out: &'a Path,
    req: &'a Path,
    repo: &'a str,
    sha: &'a str,
    tree: &'a str,
    nonce: &'a str,
    overall: &'a str,
    infra: bool,
    log_body: &'a str,
    tamper_log_sha: bool,
    tail_lines: Option<usize>,
}

fn write_report(spec: &ReportSpec<'_>) {
    let logs = spec.out.join("logs");
    fs::create_dir_all(&logs).unwrap();
    let log_file = logs.join("test-unit.log");
    fs::write(&log_file, spec.log_body).unwrap();
    let req_bytes = fs::read(spec.req.join("request.json")).unwrap();
    let req_sha = sha256_hex(&req_bytes);
    let log_sha = if spec.tamper_log_sha {
        "0".repeat(64)
    } else {
        sha256_hex(spec.log_body.as_bytes())
    };
    let step_status = if spec.overall == "PASS" {
        "pass"
    } else {
        "fail"
    };
    let step_exit = if spec.overall == "PASS" { 0 } else { 1 };
    let mut lines: Vec<&str> = spec.log_body.lines().collect();
    if let Some(limit) = spec.tail_lines {
        let start = lines.len().saturating_sub(limit);
        lines = lines[start..].to_vec();
    } else if lines.len() > 40 {
        lines = lines[lines.len() - 40..].to_vec();
    }
    let tail_json: Vec<String> = lines
        .iter()
        .map(|line| format!("\"{}\"", line.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    let report = format!(
        "{{\n\
  \"schema\": \"kitline.report/1\",\n\
  \"nonce\": \"{nonce}\",\n\
  \"request_sha256\": \"{req_sha}\",\n\
  \"repo\": \"{repo}\",\n\
  \"branch\": \"develop\",\n\
  \"sha\": \"{sha}\",\n\
  \"tree\": \"{tree}\",\n\
  \"patch_id\": \"\",\n\
  \"recipe\": {{\"source\": \".agent-ci.toml\", \"sha256\": \"\"}},\n\
  \"agent\": {{\"model\": \"grok-4.7-xhigh-fast\", \"run_id\": \"run-1\"}},\n\
  \"started\": \"2099-01-01T00:00:00Z\",\n\
  \"finished\": \"2099-01-01T00:01:00Z\",\n\
  \"env\": {{\"os\": \"Ubuntu 24.04\", \"arch\": \"x86_64\", \"cpus\": 4}},\n\
  \"toolchain\": {{\"python\": \"3.12.8\"}},\n\
  \"siblings\": [],\n\
  \"steps\": [{{\n\
    \"id\": \"test/unit\",\n\
    \"job\": \"test\",\n\
    \"name\": \"unit\",\n\
    \"cmd\": \"echo ok\",\n\
    \"status\": \"{step_status}\",\n\
    \"exit\": {step_exit},\n\
    \"duration_ms\": 1200,\n\
    \"log\": \"logs/test-unit.log\",\n\
    \"log_sha256\": \"{log_sha}\",\n\
    \"log_bytes\": {log_bytes},\n\
    \"tail\": [{tail}],\n\
    \"skip_reason\": null\n\
  }}],\n\
  \"skipped_jobs\": [],\n\
  \"overall\": \"{overall}\",\n\
  \"infra_failure\": {infra}\n\
}}\n",
        nonce = spec.nonce,
        req_sha = req_sha,
        repo = spec.repo,
        sha = spec.sha,
        tree = spec.tree,
        step_status = step_status,
        step_exit = step_exit,
        log_sha = log_sha,
        log_bytes = spec.log_body.len(),
        tail = tail_json.join(", "),
        overall = spec.overall,
        infra = spec.infra,
    );
    fs::write(spec.out.join("report.json"), &report).unwrap();
    write_sums(spec.out);
}

fn banner(tree: &str, sha: &str) -> String {
    format!("=== agent-ci step=test/unit tree={tree} sha={sha} ===\n")
}

fn nonce_of(req_dir: &Path) -> String {
    let text = fs::read_to_string(req_dir.join("request.json")).unwrap();
    let key = "\"nonce\":\"";
    let start = text.find(key).unwrap() + key.len();
    let end = text[start..].find('"').unwrap() + start;
    text[start..end].to_string()
}

fn stage_request(repo: &Path, sha: &str, out: &Path) -> Output {
    kitline(&[
        "report",
        "request",
        repo.to_str().unwrap(),
        "--sha",
        sha,
        "--out",
        out.to_str().unwrap(),
        "--base",
        &base_of(repo, sha),
        "--repo",
        "HaoZeke/demo",
    ])
}

fn run_request(shell: &str, req: &Path, out: &Path, repo: &Path) -> Output {
    Command::new(shell)
        .arg(req.join("ci-run.sh"))
        .arg(out)
        .arg(repo)
        .output()
        .unwrap()
}

fn assert_code(out: &Output, code: i32, what: &str) {
    assert_eq!(
        out.status.code(),
        Some(code),
        "{what}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn report_verify_good_wrong_tree_log_mismatch_replay_and_infra() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    let (sha, tree) = init_repo_with_recipe(&repo);
    let req_dir = scratch.path().join("req");
    assert_code(&stage_request(&repo, &sha, &req_dir), 0, "request");
    let nonce = nonce_of(&req_dir);
    let log_ok = format!("{}ok\n", banner(&tree, &sha));

    let good = scratch.path().join("out-good");
    write_report(&ReportSpec {
        out: &good,
        req: &req_dir,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: &nonce,
        overall: "PASS",
        infra: false,
        log_body: &log_ok,
        tamper_log_sha: false,
        tail_lines: None,
    });
    let verified = kitline(&[
        "report",
        "verify",
        good.to_str().unwrap(),
        "--request",
        req_dir.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--strict",
    ]);
    assert_code(&verified, 0, "good report");

    let bad_tree = scratch.path().join("out-tree");
    let fake_tree = "a".repeat(40);
    write_report(&ReportSpec {
        out: &bad_tree,
        req: &req_dir,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &fake_tree,
        nonce: &nonce,
        overall: "PASS",
        infra: false,
        log_body: &log_ok,
        tamper_log_sha: false,
        tail_lines: None,
    });
    let tree_out = kitline(&[
        "report",
        "verify",
        bad_tree.to_str().unwrap(),
        "--request",
        req_dir.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
    ]);
    assert_code(&tree_out, 2, "wrong tree");

    let bad_log = scratch.path().join("out-log");
    write_report(&ReportSpec {
        out: &bad_log,
        req: &req_dir,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: &nonce,
        overall: "PASS",
        infra: false,
        log_body: &log_ok,
        tamper_log_sha: true,
        tail_lines: None,
    });
    let log_out = kitline(&[
        "report",
        "verify",
        bad_log.to_str().unwrap(),
        "--request",
        req_dir.to_str().unwrap(),
    ]);
    assert_code(&log_out, 2, "log hash");

    let replay = scratch.path().join("out-replay");
    write_report(&ReportSpec {
        out: &replay,
        req: &req_dir,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: "deadbeef",
        overall: "PASS",
        infra: false,
        log_body: &log_ok,
        tamper_log_sha: false,
        tail_lines: None,
    });
    let replay_out = kitline(&[
        "report",
        "verify",
        replay.to_str().unwrap(),
        "--request",
        req_dir.to_str().unwrap(),
    ]);
    assert_code(&replay_out, 2, "replayed nonce");

    let infra = scratch.path().join("out-infra");
    write_report(&ReportSpec {
        out: &infra,
        req: &req_dir,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: &nonce,
        overall: "ERROR",
        infra: true,
        log_body: &log_ok,
        tamper_log_sha: false,
        tail_lines: None,
    });
    let infra_out = kitline(&[
        "report",
        "verify",
        infra.to_str().unwrap(),
        "--request",
        req_dir.to_str().unwrap(),
    ]);
    assert_code(&infra_out, 4, "infra");

    let short_tail = scratch.path().join("out-tail");
    write_report(&ReportSpec {
        out: &short_tail,
        req: &req_dir,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: &nonce,
        overall: "PASS",
        infra: false,
        log_body: &log_ok,
        tamper_log_sha: false,
        tail_lines: Some(1),
    });
    let tail_out = kitline(&[
        "report",
        "verify",
        short_tail.to_str().unwrap(),
        "--request",
        req_dir.to_str().unwrap(),
    ]);
    assert_code(&tail_out, 2, "short tail");
}

#[test]
fn report_publish_dry_run_golden_prose_token_and_stub_gh() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    let (sha, tree) = init_repo_with_recipe(&repo);
    let req_dir = scratch.path().join("req");
    assert_code(&stage_request(&repo, &sha, &req_dir), 0, "request");
    let nonce = nonce_of(&req_dir);
    let log_fail = format!("{}step failed with assertion error\n", banner(&tree, &sha));
    let out_fail = scratch.path().join("out-fail");
    write_report(&ReportSpec {
        out: &out_fail,
        req: &req_dir,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: &nonce,
        overall: "FAIL",
        infra: false,
        log_body: &log_fail,
        tamper_log_sha: false,
        tail_lines: None,
    });
    fs::write(out_fail.join("REPORT.md"), "Unit test failed on line 12.\n").unwrap();
    write_sums(&out_fail);

    let failed = kitline(&[
        "report",
        "verify",
        out_fail.to_str().unwrap(),
        "--request",
        req_dir.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
    ]);
    assert_code(&failed, 3, "valid fail");

    let dry = kitline(&[
        "report",
        "publish",
        out_fail.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req_dir.to_str().unwrap(),
        "--repo-dir",
        repo.to_str().unwrap(),
        "--status",
        "--comment",
        "--dry-run",
    ]);
    assert_code(&dry, 0, "dry-run");
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    let normalized = dry_out
        .replace(&tree, "TREE")
        .replace(&tree[..12], "TREE12")
        .replace(&sha, "SHA")
        .replace(&sha[..12], "SHA12")
        .replace(out_fail.to_str().unwrap(), "OUT");
    let golden = include_str!("fixtures/report/dry-run.golden.json");
    assert_eq!(
        normalized.trim(),
        golden.trim(),
        "normalized dry-run:\n{normalized}"
    );

    let prose = kitline(&[
        "report",
        "publish",
        out_fail.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req_dir.to_str().unwrap(),
        "--comment",
        "--prose-gate",
        "exit 1",
        "--dry-run",
    ]);
    assert_code(&prose, 6, "prose gate");

    let out_tok = scratch.path().join("out-tok");
    let log_tok = format!("{}leaked ghp_1234567890abcdef1234\n", banner(&tree, &sha));
    write_report(&ReportSpec {
        out: &out_tok,
        req: &req_dir,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: &nonce,
        overall: "FAIL",
        infra: false,
        log_body: &log_tok,
        tamper_log_sha: false,
        tail_lines: None,
    });
    let red = kitline(&[
        "report",
        "publish",
        out_tok.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req_dir.to_str().unwrap(),
        "--comment",
        "--dry-run",
    ]);
    assert_code(&red, 6, "token in log");

    let stub = scratch.path().join("gh-stub.sh");
    let capture = scratch.path().join("gh-captured.txt");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\ncat >> {}\necho '{{}}'\n",
        capture.display(),
        capture.display()
    );
    fs::write(&stub, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&stub, perms).unwrap();
    }
    let live = kitline(&[
        "report",
        "publish",
        out_fail.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req_dir.to_str().unwrap(),
        "--status",
        "--gh-bin",
        stub.to_str().unwrap(),
    ]);
    assert_code(&live, 0, "stub gh");
    let captured = fs::read_to_string(&capture).unwrap();
    assert!(
        captured.contains("api -X POST /repos/HaoZeke/demo/statuses/"),
        "{captured}"
    );
}

#[test]
fn publish_redact_env_refuses() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _guard = EnvVar::set("KITLINE_REPORT_REDACT_TEST", "super-secret-value-xyz");
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    let (sha, tree) = init_repo_with_recipe(&repo);
    let req_dir = scratch.path().join("req");
    assert_code(&stage_request(&repo, &sha, &req_dir), 0, "request");
    let nonce = nonce_of(&req_dir);
    let log_body = format!("{}saw super-secret-value-xyz\n", banner(&tree, &sha));
    let out = scratch.path().join("out");
    write_report(&ReportSpec {
        out: &out,
        req: &req_dir,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: &nonce,
        overall: "FAIL",
        infra: false,
        log_body: &log_body,
        tamper_log_sha: false,
        tail_lines: None,
    });
    let red = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req_dir.to_str().unwrap(),
        "--comment",
        "--redact-env",
        "KITLINE_REPORT_REDACT_TEST",
        "--dry-run",
    ]);
    assert_code(&red, 6, "redact-env");
    let stdout = String::from_utf8_lossy(&red.stdout);
    let stderr = String::from_utf8_lossy(&red.stderr);
    assert!(!stdout.contains("super-secret-value-xyz"));
    assert!(!stderr.contains("super-secret-value-xyz"));
}

#[test]
fn recipe_resolution_file_override_workflow_autodetect_and_none() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    init_repo(&repo);
    let (sha, _) = commit_file(&repo, "README", "hello\n", "chore: readme");
    let none = kitline(&[
        "report",
        "recipe",
        repo.to_str().unwrap(),
        "--sha",
        &sha,
        "--override-dir",
        scratch.path().join("empty-overrides").to_str().unwrap(),
    ]);
    assert_code(&none, 4, "no recipe");

    let (sha, _) = commit_file(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        "chore: cargo",
    );
    let auto = kitline(&[
        "report",
        "recipe",
        repo.to_str().unwrap(),
        "--sha",
        &sha,
        "--override-dir",
        scratch.path().join("empty-overrides").to_str().unwrap(),
    ]);
    assert_code(&auto, 0, "autodetect");
    let auto_out = String::from_utf8_lossy(&auto.stdout);
    assert!(auto_out.contains("cargo test --workspace"), "{auto_out}");

    let overrides = scratch.path().join("overrides");
    fs::create_dir_all(&overrides).unwrap();
    let override_body = [
        "version = 1",
        "",
        "[[job]]",
        "name = \"box\"",
        "[[job.step]]",
        "name = \"run\"",
        "run = \"echo override\"",
        "",
    ]
    .join("\n");
    fs::write(overrides.join("owner-demo.toml"), override_body).unwrap();
    let over = kitline(&[
        "report",
        "recipe",
        repo.to_str().unwrap(),
        "--sha",
        &sha,
        "--repo",
        "owner/demo",
        "--override-dir",
        overrides.to_str().unwrap(),
    ]);
    assert_code(&over, 0, "override");
    assert!(
        String::from_utf8_lossy(&over.stdout).contains("echo override"),
        "{}",
        String::from_utf8_lossy(&over.stdout)
    );

    let workflow = [
        "name: CI",
        "on: push",
        "jobs:",
        "  test:",
        "    runs-on: ubuntu-latest",
        "    steps:",
        "      - uses: actions/checkout@v4",
        "      - uses: actions/setup-python@v5",
        "        with:",
        "          python-version: \"3.12\"",
        "      - name: unit",
        "        run: pytest -q",
        "      - name: publish",
        "        env:",
        "          TOKEN: ${{ secrets.API_KEY }}",
        "        run: echo \"$TOKEN\"",
        "  mac:",
        "    runs-on: macos-14",
        "    steps:",
        "      - run: echo hi",
        "",
    ]
    .join("\n");
    let (sha, _) = commit_file(
        &repo,
        ".github/workflows/ci.yml",
        &workflow,
        "chore: workflow",
    );
    let derived = kitline(&[
        "report",
        "recipe",
        repo.to_str().unwrap(),
        "--sha",
        &sha,
        "--workflows-only",
        "--override-dir",
        scratch.path().join("empty-overrides").to_str().unwrap(),
    ]);
    assert_code(&derived, 0, "workflows");
    let derived_out = String::from_utf8_lossy(&derived.stdout);
    assert!(derived_out.contains("pytest -q"), "{derived_out}");
    assert!(derived_out.contains("needs-secret"), "{derived_out}");
    assert!(derived_out.contains("skipped: os"), "{derived_out}");
    assert!(derived_out.contains("3.12"), "{derived_out}");

    let (sha, _) = commit_file(
        &repo,
        ".agent-ci.toml",
        &echo_recipe(),
        "chore: recipe file",
    );
    let file = kitline(&[
        "report",
        "recipe",
        repo.to_str().unwrap(),
        "--sha",
        &sha,
        "--repo",
        "owner/demo",
        "--override-dir",
        overrides.to_str().unwrap(),
    ]);
    assert_code(&file, 0, "agent-ci file");
    let file_out = String::from_utf8_lossy(&file.stdout);
    assert!(file_out.contains("echo ok"), "{file_out}");
    assert!(!file_out.contains("pytest -q"), "{file_out}");
}

#[test]
fn request_runner_then_verify_round_trip() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    let (sha, _) = init_repo_with_recipe(&repo);
    let req_dir = scratch.path().join("req");
    assert_code(&stage_request(&repo, &sha, &req_dir), 0, "request");
    let script = fs::read_to_string(req_dir.join("ci-run.sh")).unwrap();
    assert!(script.contains("=== agent-ci step="), "{script}");
    assert!(!script.contains("import json"), "{script}");
    let refs = git(&repo, &["show-ref"]);
    assert!(!refs.contains("kitline-report"), "{refs}");
    let out = scratch.path().join("out");
    let ran = run_request("sh", &req_dir, &out, &repo);
    assert!(
        ran.status.success(),
        "runner\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
    let verified = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req_dir.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--strict",
    ]);
    assert_code(&verified, 0, "e2e verify");
}

/// A repository with a remote-tracking trunk at its first commit and one
/// commit after it, and two clones: one from before that trunk moved there.
struct Tracked {
    scratch: Scratch,
    repo: PathBuf,
    base: String,
    sha: String,
    clone: PathBuf,
    stale: PathBuf,
}

fn tracked() -> Tracked {
    let scratch = Scratch::new();
    let origin = scratch.path().join("origin");
    init_repo(&origin);
    commit_file(&origin, "old.txt", "old\n", "chore: old");
    let clone_to = |name: &str| {
        let dir = scratch.path().join(name);
        git(
            scratch.path(),
            &["clone", "-q", "origin", dir.to_str().unwrap()],
        );
        dir
    };
    let stale = clone_to("stale");
    // The header of a bundle repeats this subject, which is no git config.
    let (base, _) = commit_file(&origin, "trunk.txt", "trunk\n", "[core] url = trunk");
    let clone = clone_to("clone");
    let repo = clone_to("repo");
    git(&repo, &["config", "user.name", "Test User"]);
    git(&repo, &["config", "user.email", "test@example.invalid"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    let (sha, _) = commit_file(&repo, ".agent-ci.toml", &echo_recipe(), "chore: recipe");
    Tracked {
        scratch,
        repo,
        base,
        sha,
        clone,
        stale,
    }
}

fn request_from(repo: &Path, sha: &str, out: &Path, extra: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kitline"));
    cmd.args(["report", "request"])
        .arg(repo)
        .args(["--sha", sha, "--repo", "owner/demo", "--out"])
        .arg(out)
        .args(extra);
    cmd
}

/// Refuses a bundle that has no base, as a shared git guard does.
fn whole_bundle_guard(scratch: &Scratch) -> PathBuf {
    let path = scratch.path().join("git-guard");
    write_exec(
        &path,
        "#!/bin/sh\n\
         case \" $* \" in\n\
         *' bundle create '*' ^'*) ;;\n\
         *' bundle create '*) echo 'guard: whole bundle refused' >&2; exit 1 ;;\n\
         esac\n\
         exec git \"$@\"\n",
    );
    path
}

fn bundle_needs(bundle: &Path) -> Vec<String> {
    let bytes = fs::read(bundle).unwrap();
    String::from_utf8_lossy(&bytes)
        .lines()
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.strip_prefix('-'))
        .map(|line| line.split_whitespace().next().unwrap().to_string())
        .collect()
}

#[test]
fn request_bundles_only_the_commits_after_the_trunk() {
    let t = tracked();
    let req = t.scratch.path().join("req");
    let staged = request_from(&t.repo, &t.sha, &req, &[])
        .env("KITLINE_GIT", whole_bundle_guard(&t.scratch))
        .output()
        .unwrap();
    assert_code(&staged, 0, "request behind a guard");
    assert_eq!(bundle_needs(&req.join("repo.bundle")), [t.base.as_str()]);
    let body = fs::read_to_string(req.join("request.json")).unwrap();
    assert!(body.contains(&format!("\"base\":\"{}\"", t.base)), "{body}");
    let text = fs::read_to_string(req.join("REQUEST.md")).unwrap();
    assert!(text.contains(&format!("- Base: `{}`", t.base)), "{text}");

    let out = t.scratch.path().join("out");
    assert_code(&run_request("sh", &req, &out, &t.clone), 0, "runner");
    let verified = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
        "--strict",
    ]);
    assert_code(&verified, 0, "verify");

    let stale_out = t.scratch.path().join("stale-out");
    let stale = run_request("sh", &req, &stale_out, &t.stale);
    assert_code(&stale, 2, "a clone without the base");
    let err = combined(&stale);
    let want = format!("the clone must have commit {}", t.base);
    assert!(err.contains(&want), "{err}");
    assert!(!stale_out.join("report.json").exists());

    let bare_out = t.scratch.path().join("bare-out");
    let bare = Command::new("sh")
        .arg(req.join("ci-run.sh"))
        .arg(&bare_out)
        .output()
        .unwrap();
    assert_code(&bare, 2, "no clone");
    let err = combined(&bare);
    assert!(err.contains("usage: sh ci-run.sh"), "{err}");
    assert!(err.contains(&t.base), "{err}");
    assert!(!bare_out.exists());
}

#[test]
fn request_for_a_published_commit_has_no_bundle() {
    let t = tracked();
    git(&t.repo, &["push", "-q", "origin", "HEAD:refs/heads/next"]);
    git(&t.clone, &["fetch", "-q", "origin"]);
    let req = t.scratch.path().join("req");
    let staged = request_from(&t.repo, &t.sha, &req, &["--base", &t.sha])
        .output()
        .unwrap();
    assert_code(&staged, 0, "request");
    assert!(!req.join("repo.bundle").exists());
    let text = fs::read_to_string(req.join("REQUEST.md")).unwrap();
    assert!(!text.contains("repo.bundle"), "{text}");
    let out = t.scratch.path().join("out");
    assert_code(&run_request("sh", &req, &out, &t.clone), 0, "runner");
}

fn tag_recipe(dir: &Path, pins: &str, check: &str) -> PathBuf {
    let path = dir.join("selected.toml");
    fs::write(
        &path,
        format!(
            "version = 1\n{pins}\n[[job]]\nname = 'release'\n\
             [[job.step]]\nname = 'inspect'\nrun = '''\nset -eu\n{check}\n'''\n"
        ),
    )
    .unwrap();
    path
}

#[test]
fn report_restores_only_pinned_tags_in_their_own_checkouts() {
    let t = tracked();
    let lib = tracked();
    let (lib_sha, _) = commit_file(&lib.repo, "lib", "lib\n", "feat: add library");
    git(
        &t.repo,
        &["tag", "-a", "v1.0", "-m", "first release", &t.base],
    );
    git(&t.repo, &["tag", "tip", &t.sha]);
    git(&t.repo, &["tag", "local-only", &t.sha]);
    git(&lib.repo, &["tag", "v1.0", &lib_sha]);
    let object = git(&t.repo, &["rev-parse", "refs/tags/v1.0"]);
    let pins = "[[tag]]\nname = 'v1.0'\n[[tag]]\nname = 'tip'\n\
                [[tag]]\nname = 'v1.0'\nsibling = 'lib'";
    let checks = format!(
        r#"test "$(git rev-parse refs/tags/v1.0)" = "{object}"
test "$(git cat-file -t v1.0)" = tag
test "$(git describe --abbrev=0)" = v1.0
test "$(git rev-parse refs/tags/tip)" = "{}"
test "$(git tag --list | wc -l)" -eq 2
test "$(git -C ../sibling-lib rev-parse refs/tags/v1.0)" = "{lib_sha}"
test "$(git -C ../sibling-lib tag --list)" = v1.0"#,
        t.sha
    );
    let recipe = tag_recipe(t.scratch.path(), pins, &checks);
    let req = t.scratch.path().join("req");
    let pair = format!("lib={}", lib.repo.display());
    let staged = request_from(
        &t.repo,
        &t.sha,
        &req,
        &["--recipe", recipe.to_str().unwrap(), "--sibling", &pair],
    )
    .output()
    .unwrap();
    assert_code(&staged, 0, "tag request");
    git(&t.repo, &["tag", "after-request", &t.sha]);
    let file = format!("tag-{object}.txt");
    let json = fs::read_to_string(req.join("request.json")).unwrap();
    for value in [&object, &t.base, &lib_sha, &file] {
        assert!(json.contains(value));
    }
    assert!(!json.contains("local-only"));
    assert!(fs::read_to_string(req.join("SHA256SUMS"))
        .unwrap()
        .contains(&file));
    let run = |out: &str| {
        Command::new("sh")
            .arg(req.join("ci-run.sh"))
            .arg(t.scratch.path().join(out))
            .arg(&t.clone)
            .arg(format!("lib={}", lib.clone.display()))
            .output()
            .unwrap()
    };
    assert_code(&run("out"), 0, "checkout tags");
    let out = t.scratch.path().join("out");
    let verified = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
        "--strict",
    ]);
    assert_code(&verified, 0, "verify with selected tags");
    for repo in [&t.clone, &lib.clone] {
        assert!(git(repo, &["tag", "--list"]).is_empty());
    }

    let path = req.join(file);
    let edited = fs::read_to_string(&path)
        .unwrap()
        .replace("first release", "other release");
    fs::write(path, edited).unwrap();
    assert_code(&run("tampered"), 2, "changed annotation");
}

#[test]
fn tags_on_the_base_need_no_bundle_or_tags_in_the_receiving_clone() {
    let t = tracked();
    git(&t.repo, &["tag", "release/one", &t.base]);
    let recipe = tag_recipe(
        t.scratch.path(),
        "[[tag]]\nname = 'release/one'",
        "test \"$(git tag --list)\" = release/one",
    );
    let req = t.scratch.path().join("req");
    let staged = request_from(
        &t.repo,
        &t.base,
        &req,
        &["--base", &t.base, "--recipe", recipe.to_str().unwrap()],
    )
    .output()
    .unwrap();
    assert_code(&staged, 0, "tag on base");
    assert!(!req.join("repo.bundle").exists());
    let out = t.scratch.path().join("out");
    assert_code(
        &run_request("sh", &req, &out, &t.clone),
        0,
        "tag without bundle",
    );
    assert!(git(&t.clone, &["tag", "--list"]).is_empty());
}

#[test]
fn report_rejects_tags_outside_the_selected_history_or_scope() {
    let t = tracked();
    git(&t.repo, &["tag", "later", &t.sha]);
    git(&t.repo, &["tag", "base", &t.base]);
    git(&t.repo, &["tag", "-a", "direct", "-m", "release", &t.base]);
    git(&t.repo, &["tag", "-a", "nested", "-m", "alias", "direct"]);
    let sample = ["gh", "p_", "1234567890abcdef1234"].concat();
    git(&t.repo, &["tag", "-a", "private", "-m", &sample, &t.base]);
    for (pins, code) in [
        ("name = 'later'", 1),
        ("name = 'missing'", 1),
        ("name = 'nested'", 1),
        ("name = 'refs/tags/base'", 1),
        ("name = '../base'", 1),
        ("name = 'base'\nsibling = 'absent'", 1),
        ("name = 'base'\n[[tag]]\nname = 'base'", 1),
        ("name = 'private'", 6),
    ] {
        let recipe = tag_recipe(t.scratch.path(), &format!("[[tag]]\n{pins}"), "true");
        let req = t.scratch.path().join("refused");
        let staged = request_from(
            &t.repo,
            &t.base,
            &req,
            &["--base", &t.base, "--recipe", recipe.to_str().unwrap()],
        )
        .output()
        .unwrap();
        assert_code(&staged, code, pins);
        assert!(!combined(&staged).contains(&sample));
        assert!(!req.exists());
    }
}

#[test]
fn request_names_the_flag_when_it_finds_no_base() {
    let t = tracked();
    git(&t.repo, &["remote", "set-head", "origin", "--delete"]);
    let by_branch = t.scratch.path().join("by-branch");
    assert_code(
        &request_from(&t.repo, &t.sha, &by_branch, &[])
            .output()
            .unwrap(),
        0,
        "origin/develop",
    );
    assert_eq!(
        bundle_needs(&by_branch.join("repo.bundle")),
        [t.base.as_str()]
    );

    let none = t.scratch.path().join("none");
    let refused = request_from(&t.repo, &t.sha, &none, &["--branch", "gone"])
        .output()
        .unwrap();
    assert_code(&refused, 1, "no trunk");
    let err = combined(&refused);
    assert!(err.contains("origin/gone"), "{err}");
    assert!(err.contains("Pass --base REV"), "{err}");
    assert!(!none.exists());

    git(&t.repo, &["checkout", "-q", "--orphan", "island"]);
    git(&t.repo, &["commit", "-q", "-m", "chore: island"]);
    let island = git(&t.repo, &["rev-parse", "HEAD"]);
    let refused = request_from(&t.repo, &island, &none, &["--base", &t.base])
        .output()
        .unwrap();
    assert_code(&refused, 1, "unrelated base");
    let err = combined(&refused);
    assert!(err.contains("shares no history"), "{err}");
}

#[test]
fn request_with_a_kit_bundles_the_series_alone() {
    let t = tracked();
    let kit = t.scratch.path().join("kit");
    fs::create_dir_all(&kit).unwrap();
    let mbox = git(&t.repo, &["format-patch", "--stdout", "HEAD~1"]);
    fs::write(kit.join("series.mbox"), format!("{mbox}\n")).unwrap();
    let req = t.scratch.path().join("req");
    let staged = request_from(&t.repo, &t.base, &req, &["--kit", kit.to_str().unwrap()])
        .output()
        .unwrap();
    assert_code(&staged, 0, "kit request");
    assert_eq!(bundle_needs(&req.join("repo.bundle")), [t.base.as_str()]);
    let out = t.scratch.path().join("out");
    assert_code(&run_request("sh", &req, &out, &t.clone), 0, "kit runner");
}

#[test]
fn runner_takes_a_clone_for_each_sibling() {
    let t = tracked();
    let main = t.scratch.path().join("main");
    let (main_sha, _) = init_repo_with_recipe(&main);
    let req = t.scratch.path().join("req");
    let pair = format!("lib={}", t.repo.display());
    let staged = request_from(
        &main,
        &main_sha,
        &req,
        &["--base", "HEAD~1", "--sibling", &pair],
    )
    .output()
    .unwrap();
    assert_code(&staged, 0, "sibling request");
    let bundle = req.join("sibling-lib.bundle");
    assert_eq!(bundle_needs(&bundle), [t.base.as_str()]);

    let run = |out: &str, clone: Option<&Path>| {
        let mut cmd = Command::new("sh");
        cmd.arg(req.join("ci-run.sh"))
            .arg(t.scratch.path().join(out))
            .arg(&main);
        if let Some(clone) = clone {
            cmd.arg(format!("lib={}", clone.display()));
        }
        cmd.output().unwrap()
    };
    let missing = run("out-missing", None);
    assert_code(&missing, 2, "no sibling clone");
    let err = combined(&missing);
    assert!(err.contains("pass lib=CLONE"), "{err}");
    assert!(err.contains(&t.base), "{err}");
    let stale = run("out-stale", Some(&t.stale));
    assert_code(&stale, 2, "stale sibling clone");
    let err = combined(&stale);
    assert!(
        err.contains(&format!("must have commit {}", t.base)),
        "{err}"
    );
    assert_code(&run("out", Some(&t.clone)), 0, "sibling runner");

    let out = t.scratch.path().join("out");
    let verify = || {
        kitline(&[
            "report",
            "verify",
            out.to_str().unwrap(),
            "--request",
            req.to_str().unwrap(),
        ])
    };
    assert_code(&verify(), 0, "sibling verify");
    for (dir, request) in [(t.scratch.path(), "req"), (req.as_path(), ".")] {
        let relative = Command::new(env!("CARGO_BIN_EXE_kitline"))
            .current_dir(dir)
            .args(["report", "verify", out.to_str().unwrap()])
            .args(["--request", request])
            .output()
            .unwrap();
        assert_code(&relative, 0, &format!("verify --request {request}"));
    }
    let (_, _) = commit_file(&t.repo, "more.txt", "more\n", "chore: more");
    git(
        &t.repo,
        &[
            "bundle",
            "create",
            "-q",
            bundle.to_str().unwrap(),
            "HEAD",
            "^HEAD~1",
        ],
    );
    let swapped = verify();
    assert_code(&swapped, 2, "another sibling bundle");
    let err = combined(&swapped);
    assert!(err.contains("sibling lib bundle holds"), "{err}");
}

#[test]
fn standards_are_named_by_commit() {
    let t = tracked();
    let main = t.scratch.path().join("main");
    let (main_sha, _) = init_repo_with_recipe(&main);
    let stage = |name: &str, standards: &Path| {
        let out = t.scratch.path().join(name);
        let args = [
            "--base",
            "HEAD~1",
            "--standards",
            standards.to_str().unwrap(),
        ];
        let staged = request_from(&main, &main_sha, &out, &args)
            .output()
            .unwrap();
        (out, staged)
    };
    let (ahead, staged) = stage("ahead", &t.repo);
    assert_code(&staged, 0, "standards ahead of their trunk");
    let bundle = ahead.join("standards.bundle");
    assert_eq!(bundle_needs(&bundle), [t.base.as_str()]);
    let text = fs::read_to_string(ahead.join("REQUEST.md")).unwrap();
    assert!(
        text.contains(&format!("against commit `{}`", t.sha)),
        "{text}"
    );

    assert!(
        text.contains(&format!(
            "with commit `{}`. `standards.bundle` holds",
            t.base
        )),
        "{text}"
    );

    git(&t.repo, &["remote", "set-head", "origin", "--delete"]);
    let main_ref = "refs/remotes/origin/main";
    git(&t.repo, &["update-ref", main_ref, &t.base]);
    let (no_head, staged) = stage("no-head", &t.repo);
    assert_code(&staged, 0, "standards without origin/HEAD");
    let bundle = no_head.join("standards.bundle");
    assert_eq!(bundle_needs(&bundle), [t.base.as_str()]);

    let (same, staged) = stage("same", &t.clone);
    assert_code(&staged, 0, "standards on their trunk");
    assert!(!same.join("standards.bundle").exists());
    let text = fs::read_to_string(same.join("REQUEST.md")).unwrap();
    assert!(
        text.contains(&format!("against commit `{}`", t.base)),
        "{text}"
    );

    let (thin, staged) = stage("thin", &bundle);
    assert_code(&staged, 1, "a standards file that needs another commit");
    let err = combined(&staged);
    assert!(err.contains(&t.base), "{err}");
    assert!(!thin.exists());
}

#[test]
fn request_refuses_token_in_tree() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    init_repo(&repo);
    commit_file(&repo, ".agent-ci.toml", &echo_recipe(), "chore: recipe");
    let (sha, _) = commit_file(
        &repo,
        "notes.txt",
        "token ghp_1234567890abcdef1234\n",
        "chore: leak",
    );
    let out = scratch.path().join("out");
    let req = stage_request(&repo, &sha, &out);
    assert_code(&req, 6, "token in tree");
    assert!(!out.exists(), "staged directory should not remain");
}

#[test]
fn verify_checks_sums_before_schema() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    let (sha, tree) = init_repo_with_recipe(&repo);
    let req_dir = scratch.path().join("req");
    assert_code(&stage_request(&repo, &sha, &req_dir), 0, "request");
    let nonce = nonce_of(&req_dir);
    let log_ok = format!("{}ok\n", banner(&tree, &sha));
    let out = scratch.path().join("out");
    write_report(&ReportSpec {
        out: &out,
        req: &req_dir,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: &nonce,
        overall: "PASS",
        infra: false,
        log_body: &log_ok,
        tamper_log_sha: false,
        tail_lines: None,
    });
    fs::write(out.join("SHA256SUMS"), "0000  report.json\n").unwrap();
    let bad_sums = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req_dir.to_str().unwrap(),
    ]);
    assert_code(&bad_sums, 2, "bad sums");
    let sums_err = String::from_utf8_lossy(&bad_sums.stderr);
    assert!(sums_err.contains("SHA256SUMS"), "{sums_err}");

    fs::write(out.join("report.json"), "{\"schema\":\"nope\"}\n").unwrap();
    write_sums(&out);
    let bad_schema = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req_dir.to_str().unwrap(),
    ]);
    assert_code(&bad_schema, 2, "bad schema");
    let schema_err = String::from_utf8_lossy(&bad_schema.stderr);
    assert!(schema_err.contains("schema"), "{schema_err}");
    assert!(!schema_err.contains("SHA256SUMS mismatch"), "{schema_err}");
}

#[test]
fn publish_also_requires_the_same_tree() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    let (sha, tree) = init_repo_with_recipe(&repo);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "empty"]);
    let same = git(&repo, &["rev-parse", "HEAD"]);
    assert_eq!(git(&repo, &["rev-parse", "HEAD^{tree}"]), tree);
    let req_dir = scratch.path().join("req");
    assert_code(&stage_request(&repo, &sha, &req_dir), 0, "request");
    let nonce = nonce_of(&req_dir);
    let log_ok = format!("{}ok\n", banner(&tree, &sha));
    let out = scratch.path().join("out");
    write_report(&ReportSpec {
        out: &out,
        req: &req_dir,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: &nonce,
        overall: "PASS",
        infra: false,
        log_body: &log_ok,
        tamper_log_sha: false,
        tail_lines: None,
    });
    let dry = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req_dir.to_str().unwrap(),
        "--repo-dir",
        repo.to_str().unwrap(),
        "--also",
        &same,
        "--status",
        "--dry-run",
    ]);
    assert_code(&dry, 0, "also same tree");
    let text = String::from_utf8_lossy(&dry.stdout);
    assert!(text.contains(&format!("/statuses/{sha}")), "{text}");
    assert!(text.contains(&format!("/statuses/{same}")), "{text}");

    commit_file(&repo, "other.txt", "x\n", "chore: other");
    let other = git(&repo, &["rev-parse", "HEAD"]);
    let mismatch = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req_dir.to_str().unwrap(),
        "--repo-dir",
        repo.to_str().unwrap(),
        "--also",
        &other,
        "--status",
        "--dry-run",
    ]);
    assert_code(&mismatch, 2, "also other tree");
}

fn kitline_in(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

fn chmod_exec(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

fn write_exec(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    chmod_exec(path);
}

fn patch_report(out: &Path, edit: impl FnOnce(&str) -> String) {
    let path = out.join("report.json");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, edit(&text)).unwrap();
    write_sums(out);
}

fn good_report(scratch: &Path, name: &str) -> (PathBuf, PathBuf, PathBuf, String, String) {
    let base = scratch.join(name);
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    let repo = base.join("repo");
    let (sha, tree) = init_repo_with_recipe(&repo);
    let req = base.join("req");
    assert_code(&stage_request(&repo, &sha, &req), 0, "stage");
    let nonce = nonce_of(&req);
    let out = base.join("out");
    let log_ok = format!("{}ok\n", banner(&tree, &sha));
    write_report(&ReportSpec {
        out: &out,
        req: &req,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: &nonce,
        overall: "PASS",
        infra: false,
        log_body: &log_ok,
        tamper_log_sha: false,
        tail_lines: None,
    });
    (repo, req, out, sha, tree)
}

#[test]
fn request_allows_ordinary_word_and_refuses_history_tokens() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    init_repo(&repo);
    commit_file(
        &repo,
        ".agent-ci.toml",
        &echo_recipe(),
        "chore: task-management notes",
    );
    commit_file(&repo, "notes.txt", "task-management\n", "chore: notes");
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let ordinary = scratch.path().join("ordinary");
    assert_code(&stage_request(&repo, &sha, &ordinary), 0, "ordinary word");
    let _ = sha;

    commit_file(
        &repo,
        "secret.txt",
        "token ghp_1234567890abcdef1234\n",
        "chore: add secret",
    );
    git(&repo, &["rm", "secret.txt"]);
    git(&repo, &["commit", "-q", "-m", "chore: delete secret"]);
    let deleted = git(&repo, &["rev-parse", "HEAD"]);
    let out_deleted = scratch.path().join("deleted");
    assert_code(
        &stage_request(&repo, &deleted, &out_deleted),
        6,
        "deleted blob",
    );
    assert!(!out_deleted.exists(), "deleted-blob output remained");

    let msg_repo = scratch.path().join("msg");
    init_repo(&msg_repo);
    commit_file(
        &msg_repo,
        ".agent-ci.toml",
        &echo_recipe(),
        "token ghp_1234567890abcdef1234",
    );
    let msg_sha = git(&msg_repo, &["rev-parse", "HEAD"]);
    let out_msg = scratch.path().join("msg-out");
    assert_code(
        &stage_request(&msg_repo, &msg_sha, &out_msg),
        6,
        "commit message",
    );
    assert!(!out_msg.exists(), "commit-message output remained");

    let name_repo = scratch.path().join("name");
    init_repo(&name_repo);
    commit_file(
        &name_repo,
        ".agent-ci.toml",
        &echo_recipe(),
        "chore: recipe",
    );
    commit_file(&name_repo, "ghp_1234567890abcdef", "plain\n", "chore: name");
    let name_sha = git(&name_repo, &["rev-parse", "HEAD"]);
    let out_name = scratch.path().join("name-out");
    assert_code(
        &stage_request(&name_repo, &name_sha, &out_name),
        6,
        "file name",
    );
    assert!(!out_name.exists(), "file-name output remained");

    let sib = scratch.path().join("sib");
    init_repo(&sib);
    commit_file(
        &sib,
        "secret.txt",
        "ghp_1234567890abcdef1234\n",
        "chore: sib secret",
    );
    git(&sib, &["rm", "secret.txt"]);
    git(&sib, &["commit", "-q", "-m", "chore: drop sib secret"]);
    let main = scratch.path().join("main-sib");
    init_repo(&main);
    let (main_sha, _) = commit_file(&main, ".agent-ci.toml", &echo_recipe(), "chore: recipe");
    let out_sib = scratch.path().join("sib-out");
    let sib_arg = format!("sib={}", sib.display());
    let sib_req = kitline(&[
        "report",
        "request",
        main.to_str().unwrap(),
        "--sha",
        &main_sha,
        "--base",
        "HEAD~1",
        "--out",
        out_sib.to_str().unwrap(),
        "--repo",
        "owner/demo",
        "--sibling",
        &sib_arg,
    ]);
    assert_code(&sib_req, 6, "sibling history");
    assert!(!out_sib.exists(), "sibling output remained");
}

#[test]
fn request_relative_paths_dot_and_bad_siblings_leave_no_dir() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    let (sha, _) = init_repo_with_recipe(&repo);
    let abs_out = scratch.path().join("abs-out");
    let dot = kitline_in(
        &repo,
        &[
            "report",
            "request",
            ".",
            "--sha",
            &sha,
            "--base",
            "HEAD~1",
            "--out",
            abs_out.to_str().unwrap(),
            "--repo",
            "owner/demo",
        ],
    );
    assert_code(&dot, 0, "request .");
    assert!(abs_out.join("request.json").is_file());
    assert!(abs_out.join("repo.bundle").is_file());

    let rel = kitline_in(
        scratch.path(),
        &[
            "report",
            "request",
            "repo",
            "--sha",
            &sha,
            "--base",
            "HEAD~1",
            "--out",
            "rel-out",
            "--repo",
            "owner/demo",
        ],
    );
    assert_code(&rel, 0, "relative out");
    assert!(scratch.path().join("rel-out").join("ci-run.sh").is_file());

    let bad_out = scratch.path().join("bad-sib");
    let bad = kitline(&[
        "report",
        "request",
        repo.to_str().unwrap(),
        "--sha",
        &sha,
        "--base",
        "HEAD~1",
        "--out",
        bad_out.to_str().unwrap(),
        "--repo",
        "owner/demo",
        "--sibling",
        "notapair",
    ]);
    assert_code(&bad, 1, "bad sibling");
    assert!(!bad_out.exists(), "bad sibling left an output directory");

    let miss_out = scratch.path().join("miss-sib");
    let missing = kitline(&[
        "report",
        "request",
        repo.to_str().unwrap(),
        "--sha",
        &sha,
        "--base",
        "HEAD~1",
        "--out",
        miss_out.to_str().unwrap(),
        "--repo",
        "owner/demo",
        "--sibling",
        "sib=/tmp/kitline-report-sibling-missing",
    ]);
    assert_code(&missing, 1, "missing sibling");
    assert!(
        !miss_out.exists(),
        "missing sibling left an output directory"
    );
}

#[test]
fn slug_is_origin_then_directory_in_request_json() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("slugrepo");
    let (sha, _) = init_repo_with_recipe(&repo);
    let out1 = scratch.path().join("out1");
    assert_code(
        &kitline(&[
            "report",
            "request",
            repo.to_str().unwrap(),
            "--sha",
            &sha,
            "--base",
            "HEAD~1",
            "--out",
            out1.to_str().unwrap(),
        ]),
        0,
        "directory slug",
    );
    let body = fs::read_to_string(out1.join("request.json")).unwrap();
    assert!(body.contains("\"repo\":\"slugrepo\""), "{body}");

    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/octo/demo.git",
        ],
    );
    let out2 = scratch.path().join("out2");
    assert_code(
        &kitline(&[
            "report",
            "request",
            repo.to_str().unwrap(),
            "--sha",
            &sha,
            "--base",
            "HEAD~1",
            "--out",
            out2.to_str().unwrap(),
        ]),
        0,
        "https slug",
    );
    let body = fs::read_to_string(out2.join("request.json")).unwrap();
    assert!(body.contains("\"repo\":\"octo/demo\""), "{body}");

    git(
        &repo,
        &[
            "remote",
            "set-url",
            "origin",
            "git@github.com:octo/widget.git",
        ],
    );
    let out3 = scratch.path().join("out3");
    assert_code(
        &kitline(&[
            "report",
            "request",
            repo.to_str().unwrap(),
            "--sha",
            &sha,
            "--base",
            "HEAD~1",
            "--out",
            out3.to_str().unwrap(),
        ]),
        0,
        "ssh slug",
    );
    let body = fs::read_to_string(out3.join("request.json")).unwrap();
    assert!(body.contains("\"repo\":\"octo/widget\""), "{body}");
    assert!(!body.contains("git@"));
}

#[test]
fn job_env_secret_is_not_exported() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    init_repo(&repo);
    let workflow = [
        "jobs:",
        "  test:",
        "    runs-on: ubuntu-latest",
        "    env:",
        "      TOKEN: ${{ secrets.API_KEY }}",
        "    steps:",
        "      - name: unit",
        "        run: echo \"$TOKEN\"",
        "      - name: plain",
        "        run: echo hello",
        "",
    ]
    .join("\n");
    let (sha, _) = commit_file(&repo, ".github/workflows/ci.yml", &workflow, "chore: wf");
    let out = scratch.path().join("out");
    assert_code(&stage_request(&repo, &sha, &out), 0, "request");
    let recipe = fs::read_to_string(out.join("recipe.toml")).unwrap();
    let script = fs::read_to_string(out.join("ci-run.sh")).unwrap();
    assert!(recipe.contains("needs-secret"), "{recipe}");
    assert!(!script.contains("secrets."), "{script}");
    assert!(!script.contains("export TOKEN"), "{script}");
    assert!(script.contains("echo hello"), "{script}");
}

#[test]
fn matrix_ubuntu_runs_and_strict_rejects_zero_steps() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    init_repo(&repo);
    let workflow = [
        "jobs: # ci",
        "  test: # unit",
        "    runs-on: ${{ matrix.os }}",
        "    strategy:",
        "      matrix:",
        "        os: [ubuntu-latest, macos-latest]",
        "    steps: # list",
        "      - name: unit",
        "        run: echo from-matrix",
        "",
    ]
    .join("\n");
    let (sha, _) = commit_file(
        &repo,
        ".github/workflows/ci.yml",
        &workflow,
        "chore: matrix",
    );
    let req = scratch.path().join("req");
    assert_code(&stage_request(&repo, &sha, &req), 0, "matrix request");
    let script = fs::read_to_string(req.join("ci-run.sh")).unwrap();
    assert!(script.contains("echo from-matrix"), "{script}");
    let out = scratch.path().join("out");
    let ran = run_request("sh", &req, &out, &repo);
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let verified = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--strict",
    ]);
    assert_code(&verified, 0, "matrix strict");

    let win = scratch.path().join("win");
    init_repo(&win);
    let only_win = [
        "jobs:",
        "  win:",
        "    runs-on:",
        "      - windows-latest",
        "    steps:",
        "      - run: echo windows-only",
        "",
    ]
    .join("\n");
    let (win_sha, _) = commit_file(&win, ".github/workflows/ci.yml", &only_win, "chore: win");
    let win_req = scratch.path().join("win-req");
    assert_code(
        &stage_request(&win, &win_sha, &win_req),
        0,
        "windows request",
    );
    let win_out = scratch.path().join("win-out");
    let ran = run_request("sh", &win_req, &win_out, &win);
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let strict = kitline(&[
        "report",
        "verify",
        win_out.to_str().unwrap(),
        "--request",
        win_req.to_str().unwrap(),
        "--repo",
        win.to_str().unwrap(),
        "--strict",
    ]);
    assert_code(&strict, 2, "strict with no executed step");
}

#[test]
fn publish_does_not_call_gh_when_also_tree_differs() {
    let scratch = Scratch::new();
    let (repo, req, out, sha, _tree) = good_report(scratch.path(), "out");
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "empty"]);
    commit_file(&repo, "other.txt", "x\n", "chore: other");
    let other = git(&repo, &["rev-parse", "HEAD"]);
    let stub = scratch.path().join("gh");
    let capture = scratch.path().join("gh.txt");
    write_exec(
        &stub,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 0\n",
            capture.display()
        ),
    );
    let published = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req.to_str().unwrap(),
        "--repo-dir",
        repo.to_str().unwrap(),
        "--comment",
        "--comment-on",
        "always",
        "--status",
        "--also",
        &other,
        "--gh-bin",
        stub.to_str().unwrap(),
    ]);
    assert_code(&published, 2, "also mismatch");
    assert!(!capture.exists(), "gh was invoked for a mismatched --also");
    let _ = sha;
}

#[test]
fn multibyte_status_description_does_not_panic() {
    let scratch = Scratch::new();
    let (_repo, req, out, _sha, _tree) = good_report(scratch.path(), "out");
    let model = "é".repeat(80);
    patch_report(&out, |text| text.replace("grok-4.7-xhigh-fast", &model));
    let dry = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req.to_str().unwrap(),
        "--status",
        "--dry-run",
    ]);
    let stderr = String::from_utf8_lossy(&dry.stderr);
    assert_ne!(dry.status.code(), Some(101), "panicked: {stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert_code(&dry, 0, "multibyte description");
}

#[test]
fn verify_rejects_offset_before_request_and_impossible_days() {
    let scratch = Scratch::new();
    let (_repo, req, out, _sha, _tree) = good_report(scratch.path(), "out");
    let req_body = fs::read_to_string(req.join("request.json")).unwrap();
    let key = "\"created\":\"";
    let start = req_body.find(key).unwrap() + key.len();
    let end = req_body[start..].find('"').unwrap() + start;
    let created = req_body[start..end].trim_end_matches('Z').to_string();
    let shifted = format!("{created}+05:00");
    patch_report(&out, |text| text.replace("2099-01-01T00:00:00Z", &shifted));
    let early = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
    ]);
    assert_code(&early, 2, "offset starts before the request");

    let (_repo, req, out, _sha, _tree) = good_report(scratch.path(), "feb");
    patch_report(&out, |text| {
        text.replace("2099-01-01T00:00:00Z", "2099-02-31T00:00:00Z")
    });
    let feb = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
    ]);
    assert_code(&feb, 2, "February 31");

    let (_repo, req, out, _sha, _tree) = good_report(scratch.path(), "common");
    patch_report(&out, |text| {
        text.replace("2099-01-01T00:00:00Z", "2026-02-29T12:00:00Z")
            .replace("2099-01-01T00:01:00Z", "2026-02-29T12:01:00Z")
    });
    let leap = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
    ]);
    assert_code(&leap, 2, "29 February in a common year");
}

#[test]
fn verify_rejects_symlink_fifo_bad_exit_skip_duration_and_crlf() {
    let scratch = Scratch::new();
    let (repo, req, out, sha, tree) = good_report(scratch.path(), "link");
    let outside = scratch.path().join("outside.log");
    fs::copy(out.join("logs/test-unit.log"), &outside).unwrap();
    fs::remove_file(out.join("logs/test-unit.log")).unwrap();
    std::os::unix::fs::symlink(&outside, out.join("logs/test-unit.log")).unwrap();
    write_sums(&out);
    let linked = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--strict",
    ]);
    assert_code(&linked, 2, "symlink log");

    let (repo, req, out, _sha, _tree) = good_report(scratch.path(), "fifo");
    let fifo = out.join("listed.fifo");
    assert!(Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    let mut sums = fs::read_to_string(out.join("SHA256SUMS")).unwrap();
    sums.push_str(&format!("{}  listed.fifo\n", "ab".repeat(32)));
    fs::write(out.join("SHA256SUMS"), sums).unwrap();
    let fifo_out = Command::new("timeout")
        .args([
            "--signal=KILL",
            "3",
            env!("CARGO_BIN_EXE_kitline"),
            "report",
            "verify",
            out.to_str().unwrap(),
            "--request",
            req.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_code(&fifo_out, 2, "fifo in SHA256SUMS");

    let (_repo, req, out, _sha, _tree) = good_report(scratch.path(), "exit");
    patch_report(&out, |text| text.replace("\"exit\": 0", "\"exit\": 1"));
    let bad_exit = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
        "--strict",
    ]);
    assert_code(&bad_exit, 2, "pass with non-zero exit");

    let (_repo, req, out, _sha, _tree) = good_report(scratch.path(), "skip");
    patch_report(&out, |text| {
        text.replace("\"status\": \"pass\"", "\"status\": \"skip\"")
            .replace("\"exit\": 0", "\"exit\": 1")
    });
    let skipped = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
        "--strict",
    ]);
    assert_code(&skipped, 2, "skipped recipe step");

    let (_repo, req, out, _sha, _tree) = good_report(scratch.path(), "dur");
    let extra = ",{\"id\":\"extra\",\"job\":\"x\",\"name\":\"x\",\"cmd\":\"true\",\
\"status\":\"skip\",\"exit\":1,\"duration_ms\":9223372036854775807,\"log\":\"\",\
\"log_sha256\":\"\",\"log_bytes\":0,\"tail\":[],\"skip_reason\":null}";
    patch_report(&out, |text| {
        text.replacen(
            "],\n\"skipped_jobs\"",
            &format!("{extra}],\n\"skipped_jobs\""),
            1,
        )
    });
    let report_body = fs::read_to_string(out.join("report.json")).unwrap();
    assert!(
        report_body.contains("9223372036854775807"),
        "duration was not inserted"
    );
    let huge = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
    ]);
    assert_ne!(huge.status.code(), Some(101), "duration sum panicked");
    assert_code(&huge, 2, "absurd duration");

    let (_repo, req, out, _sha, _tree) = good_report(scratch.path(), "neg");
    patch_report(&out, |text| {
        text.replace("\"duration_ms\": 1200", "\"duration_ms\": -5")
    });
    let neg = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
    ]);
    assert_code(&neg, 2, "negative duration");

    let crlf_repo = scratch.path().join("crlf");
    let recipe = echo_recipe().replace("echo ok", "printf 'ok\\r\\n'");
    let (crlf_sha, _) = {
        init_repo(&crlf_repo);
        commit_file(&crlf_repo, ".agent-ci.toml", &recipe, "chore: crlf")
    };
    let crlf_req = scratch.path().join("crlf-req");
    assert_code(
        &stage_request(&crlf_repo, &crlf_sha, &crlf_req),
        0,
        "crlf request",
    );
    let crlf_out = scratch.path().join("crlf-out");
    let ran = run_request("sh", &crlf_req, &crlf_out, &crlf_repo);
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let crlf = kitline(&[
        "report",
        "verify",
        crlf_out.to_str().unwrap(),
        "--request",
        crlf_req.to_str().unwrap(),
        "--repo",
        crlf_repo.to_str().unwrap(),
        "--strict",
    ]);
    assert_code(&crlf, 0, "CRLF log verifies");
    let _ = (sha, tree);
}

#[test]
fn prose_gate_drops_tokens_and_checks_text_after_marker() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _gh = EnvVar::set("GH_TOKEN", "ghp_PROSETOKEN12345678");
    let _hub = EnvVar::set("GITHUB_TOKEN", "ghp_GITHUBTOKEN12345678");
    let _red = EnvVar::set("KITLINE_REPORT_REDACT_TEST", "super-secret-value-xyz");
    let scratch = Scratch::new();
    let (repo, req, out, sha, tree) = good_report(scratch.path(), "out");
    fs::write(out.join("REPORT.md"), "Unit test failed on line 12.\n").unwrap();
    write_sums(&out);
    let capture = scratch.path().join("gate-env.txt");
    let gate = scratch.path().join("gate.sh");
    write_exec(
        &gate,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"GH=${{GH_TOKEN-unset}}\" \"HUB=${{GITHUB_TOKEN-unset}}\" \
\"RED=${{KITLINE_REPORT_REDACT_TEST-unset}}\" > {}\nprintf '%s\\n' \
\"GH=${{GH_TOKEN-unset}} RED=${{KITLINE_REPORT_REDACT_TEST-unset}}\" >&2\nexit 1\n",
            capture.display()
        ),
    );
    let refused = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req.to_str().unwrap(),
        "--comment",
        "--comment-on",
        "always",
        "--prose-gate",
        gate.to_str().unwrap(),
        "--redact-env",
        "KITLINE_REPORT_REDACT_TEST",
        "--dry-run",
    ]);
    assert_code(&refused, 6, "prose gate");
    let seen = fs::read_to_string(&capture).unwrap();
    assert!(seen.contains("GH=unset"), "{seen}");
    assert!(seen.contains("HUB=unset"), "{seen}");
    assert!(seen.contains("RED=unset"), "{seen}");
    assert!(!seen.contains("ghp_PROSETOKEN12345678"), "{seen}");
    assert!(!seen.contains("super-secret-value-xyz"), "{seen}");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!stderr.contains("ghp_PROSETOKEN12345678"), "{stderr}");
    assert!(!stderr.contains("super-secret-value-xyz"), "{stderr}");

    let marker_out = scratch.path().join("marker");
    let log_ok = format!("{}ok\n", banner(&tree, &sha));
    let nonce = nonce_of(&req);
    write_report(&ReportSpec {
        out: &marker_out,
        req: &req,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: &nonce,
        overall: "FAIL",
        infra: false,
        log_body: &log_ok,
        tamper_log_sha: false,
        tail_lines: None,
    });
    fs::write(
        marker_out.join("REPORT.md"),
        "\n<!-- kitline-machine -->\nEVIL_PROSE should not pass\n",
    )
    .unwrap();
    write_sums(&marker_out);
    let marked = kitline(&[
        "report",
        "publish",
        marker_out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req.to_str().unwrap(),
        "--comment",
        "--prose-gate",
        "grep -q EVIL_PROSE && exit 1 || exit 0",
        "--dry-run",
    ]);
    assert_code(&marked, 6, "text after the machine marker");
    let _ = repo;
}

#[test]
fn gh_failure_hides_redact_env_value() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let _guard = EnvVar::set("KITLINE_REPORT_REDACT_TEST", "super-secret-value-xyz");
    let scratch = Scratch::new();
    let (_repo, req, out, _sha, _tree) = good_report(scratch.path(), "out");
    let stub = scratch.path().join("gh");
    write_exec(
        &stub,
        "#!/bin/sh\nhead -c 1048576 /dev/zero | tr '\\0' 'y' >&2\n\
printf '%s\\n' \"super-secret-value-xyz leaked\" >&2\nexit 1\n",
    );
    let failed = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req.to_str().unwrap(),
        "--status",
        "--redact-env",
        "KITLINE_REPORT_REDACT_TEST",
        "--gh-bin",
        stub.to_str().unwrap(),
    ]);
    assert_code(&failed, 5, "gh failure");
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(!stderr.contains("super-secret-value-xyz"), "secret leaked");
    assert!(stderr.contains("[redacted]"), "redaction marker missing");
    assert!(
        !stderr.contains("write gh stdin"),
        "stdin error replaced the api failure"
    );
    assert!(!stderr.contains("Broken pipe"), "broken pipe surfaced");
}

#[test]
fn sibling_pin_and_standards_required_are_enforced() {
    let scratch = Scratch::new();
    let sib = scratch.path().join("sib");
    init_repo(&sib);
    let (parent, _) = commit_file(&sib, "lib.txt", "v1\n", "chore: parent");
    commit_file(&sib, "lib.txt", "v2\n", "chore: child");
    let main = scratch.path().join("main");
    init_repo(&main);
    let recipe = format!(
        "version = 1\ntimeout = \"20s\"\n\n[[sibling]]\nname = \"sib\"\nrepo = \"owner/sib\"\n\
rev = \"{parent}\"\n\n[[job]]\nname = \"test\"\n[[job.step]]\nname = \"unit\"\nrun = \"echo ok\"\n"
    );
    let (sha, _) = commit_file(&main, ".agent-ci.toml", &recipe, "chore: recipe");
    let out = scratch.path().join("out");
    let sib_arg = format!("sib={}", sib.display());
    assert_code(
        &kitline(&[
            "report",
            "request",
            main.to_str().unwrap(),
            "--sha",
            &sha,
            "--base",
            "HEAD~1",
            "--out",
            out.to_str().unwrap(),
            "--repo",
            "owner/demo",
            "--sibling",
            &sib_arg,
        ]),
        0,
        "pinned sibling",
    );
    let body = fs::read_to_string(out.join("request.json")).unwrap();
    assert!(body.contains(&parent), "{body}");
    let head = git(&sib, &["rev-parse", "HEAD"]);
    assert_ne!(parent, head);
    assert!(!body.contains(&format!("\"sha\":\"{head}\"")), "{body}");

    let std_repo = scratch.path().join("std");
    init_repo(&std_repo);
    commit_file(&std_repo, "guide.txt", "be kind\n", "chore: guide");
    let required = [
        "version = 1",
        "timeout = \"20s\"",
        "",
        "[standards]",
        "required = true",
        "blocking = true",
        "",
        "[[job]]",
        "name = \"test\"",
        "[[job.step]]",
        "name = \"unit\"",
        "run = \"echo ok\"",
        "",
    ]
    .join("\n");
    let req_repo = scratch.path().join("reqrepo");
    init_repo(&req_repo);
    let (req_sha, _) = commit_file(&req_repo, ".agent-ci.toml", &required, "chore: required");
    let missing = scratch.path().join("missing-std");
    let no_std = kitline(&[
        "report",
        "request",
        req_repo.to_str().unwrap(),
        "--sha",
        &req_sha,
        "--base",
        "HEAD~1",
        "--out",
        missing.to_str().unwrap(),
        "--repo",
        "owner/demo",
    ]);
    assert_ne!(
        no_std.status.code(),
        Some(0),
        "standards.required was ignored"
    );
    assert!(
        !missing.exists(),
        "request without standards left a directory"
    );
}

#[test]
fn nonce_is_checked_before_request_hash() {
    let scratch = Scratch::new();
    let (_repo, req, out, _sha, _tree) = good_report(scratch.path(), "out");
    patch_report(&out, |text| {
        text.replace("\"nonce\": \"", "\"nonce\": \"deadbeef")
            .replace("\"request_sha256\": \"", "\"request_sha256\": \"0000")
    });
    let verified = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
    ]);
    assert_code(&verified, 2, "both nonce and hash wrong");
    let err = String::from_utf8_lossy(&verified.stderr);
    assert!(err.contains("nonce mismatch"), "{err}");
    assert!(!err.contains("request_sha256 mismatch"), "{err}");
}

#[test]
fn pending_refuses_a_token_shaped_sha() {
    let out = kitline(&[
        "report",
        "publish",
        "--pending",
        "--repo",
        "owner/demo",
        "--sha",
        "ghp_1234567890abcdef1234",
        "--dry-run",
    ]);
    assert_code(&out, 6, "pending token sha");
    let rendered = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!rendered.contains("ghp_1234567890abcdef1234"), "{rendered}");
}

#[test]
fn top_level_help_names_request_and_repo_dir() {
    let out = kitline(&["--help"]);
    assert_code(&out, 0, "help");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("--request"), "{text}");
    assert!(text.contains("--repo-dir"), "{text}");
}

fn combined(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn assert_secret_hidden(out: &Output, secret: &str, what: &str) {
    let rendered = combined(out);
    assert!(
        !rendered.contains(secret),
        "{what} printed the refused value"
    );
    assert!(!rendered.contains("panicked"), "{what} panicked");
}

fn request_with_override(repo: &Path, sha: &str, out: &Path, extra: &[&str]) -> Output {
    let mut args = vec![
        "report",
        "request",
        repo.to_str().unwrap(),
        "--sha",
        sha,
        "--base",
        "HEAD~1",
        "--out",
        out.to_str().unwrap(),
        "--repo",
        "owner/demo",
        "--override-dir",
        "/tmp/kitline-no-such-overrides",
    ];
    args.extend_from_slice(extra);
    kitline(&args)
}

#[test]
fn publish_refuses_token_repo_also_sha_and_comment_link() {
    let scratch = Scratch::new();
    let secret = "ghp_1234567890abcdef1234";
    let (_repo, req, out, _sha, _tree) = good_report(scratch.path(), "clean");
    let stub = scratch.path().join("gh");
    let capture = scratch.path().join("gh.txt");
    write_exec(
        &stub,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 0\n",
            capture.display()
        ),
    );
    let repo_arg = format!("owner/{secret}");
    let dry = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        &repo_arg,
        "--request",
        req.to_str().unwrap(),
        "--status",
        "--dry-run",
        "--gh-bin",
        stub.to_str().unwrap(),
    ]);
    assert_code(&dry, 6, "token repo dry-run");
    assert!(dry.stdout.is_empty(), "dry-run wrote a plan");
    assert_secret_hidden(&dry, secret, "token repo dry-run");

    let live = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        &repo_arg,
        "--request",
        req.to_str().unwrap(),
        "--status",
        "--gh-bin",
        stub.to_str().unwrap(),
    ]);
    assert_code(&live, 6, "token repo live");
    assert!(!capture.exists(), "gh was invoked for a token repo");
    assert_secret_hidden(&live, secret, "token repo live");

    let repo = scratch.path().join("clean").join("repo");
    let also = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "owner/demo",
        "--request",
        req.to_str().unwrap(),
        "--repo-dir",
        repo.to_str().unwrap(),
        "--status",
        "--also",
        secret,
        "--gh-bin",
        stub.to_str().unwrap(),
    ]);
    assert_code(&also, 6, "token also");
    assert!(!capture.exists(), "gh was invoked for a token --also");
    assert_secret_hidden(&also, secret, "token also");
    let also_err = String::from_utf8_lossy(&also.stderr);
    assert!(!also_err.contains("tree not found"), "{also_err}");

    let escaped = "\\u0067\\u0068\\u0070\\u005f1234567890abcdef1234";
    let unicode_dir = scratch.path().join("unicode");
    write_skip_report(&unicode_dir, escaped);
    let unicode = kitline(&[
        "report",
        "publish",
        unicode_dir.to_str().unwrap(),
        "--repo",
        "owner/demo",
        "--status",
        "--dry-run",
        "--gh-bin",
        stub.to_str().unwrap(),
    ]);
    assert_code(&unicode, 6, "unicode sha");
    assert!(unicode.stdout.is_empty(), "unicode sha wrote a plan");
    assert_secret_hidden(&unicode, secret, "unicode sha");
}

fn write_skip_report(dir: &Path, sha_json: &str) {
    fs::create_dir_all(dir).unwrap();
    let zeros = "0".repeat(64);
    let report = format!(
        "{{\n\
  \"schema\": \"kitline.report/1\",\n\
  \"nonce\": \"abc\",\n\
  \"request_sha256\": \"{zeros}\",\n\
  \"repo\": \"owner/demo\",\n\
  \"branch\": \"develop\",\n\
  \"sha\": \"{sha_json}\",\n\
  \"tree\": \"{zeros}\",\n\
  \"patch_id\": \"\",\n\
  \"recipe\": {{\"source\": \"workflows\", \"sha256\": \"\"}},\n\
  \"agent\": {{\"model\": \"agent\", \"run_id\": \"run-1\"}},\n\
  \"started\": \"2099-01-01T00:00:00Z\",\n\
  \"finished\": \"2099-01-01T00:01:00Z\",\n\
  \"env\": {{\"os\": \"linux\", \"arch\": \"x86_64\", \"cpus\": 1}},\n\
  \"toolchain\": {{}},\n\
  \"siblings\": [],\n\
  \"steps\": [{{\n\
    \"id\": \"test/unit\",\n\
    \"job\": \"test\",\n\
    \"name\": \"unit\",\n\
    \"cmd\": \"echo ok\",\n\
    \"status\": \"skip\",\n\
    \"exit\": 1,\n\
    \"duration_ms\": 0,\n\
    \"log\": \"\",\n\
    \"log_sha256\": \"\",\n\
    \"log_bytes\": 0,\n\
    \"tail\": [],\n\
    \"skip_reason\": \"needs-secret\"\n\
  }}],\n\
  \"skipped_jobs\": [],\n\
  \"overall\": \"PASS\",\n\
  \"infra_failure\": false\n\
}}\n"
    );
    fs::write(dir.join("report.json"), report).unwrap();
    write_sums(dir);
}

#[test]
fn request_substitutes_matrix_into_the_runner() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    init_repo(&repo);
    let yaml = r#"
name: ci
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        target: [x86_64-unknown-linux-musl]
    env:
      TARGET: ${{ matrix.target }}
    steps:
      - run: echo target=${{ matrix.target }}
"#;
    let (sha, _) = commit_file(&repo, ".github/workflows/ci.yml", yaml, "chore: workflow");
    let out = scratch.path().join("out");
    assert_code(
        &request_with_override(&repo, &sha, &out, &[]),
        0,
        "matrix request",
    );
    let script = fs::read_to_string(out.join("ci-run.sh")).unwrap();
    assert!(
        script.contains("export TARGET='x86_64-unknown-linux-musl'"),
        "{script}"
    );
    assert!(
        script.contains("echo target=x86_64-unknown-linux-musl"),
        "{script}"
    );
    assert!(!script.contains("${{ matrix.target }}"), "{script}");
}

#[test]
fn request_does_not_export_a_workflow_secret() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    init_repo(&repo);
    let yaml = r#"
env:
  TOKEN: ${{ secrets.API_KEY }}
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - run: echo "$TOKEN"
      - run: echo plain
"#;
    let (sha, _) = commit_file(&repo, ".github/workflows/ci.yml", yaml, "chore: workflow");
    let out = scratch.path().join("out");
    assert_code(
        &request_with_override(&repo, &sha, &out, &[]),
        0,
        "secret workflow",
    );
    let script = fs::read_to_string(out.join("ci-run.sh")).unwrap();
    assert!(script.contains("echo plain"), "{script}");
    assert!(script.contains("needs-secret"), "{script}");
    assert!(!script.contains("export TOKEN"), "{script}");
    assert!(!script.contains("secrets."), "{script}");
}

#[test]
fn request_sees_objects_hidden_by_replace_and_grafts() {
    let scratch = Scratch::new();
    let token = "ghp_1234567890abcdef1234";
    let repo = scratch.path().join("replace");
    init_repo(&repo);
    let (clean, _) = commit_file(&repo, ".agent-ci.toml", &echo_recipe(), "chore: recipe");
    commit_file(
        &repo,
        "secret.txt",
        &format!("token {token}\n"),
        "chore: secret",
    );
    let tip = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["replace", &tip, &clean]);
    let hidden = git(&repo, &["rev-list", "--objects", &tip]);
    assert!(
        !hidden.contains("secret.txt"),
        "replace fixture still lists secret.txt"
    );
    let out = scratch.path().join("replace-out");
    let replaced = kitline(&[
        "report",
        "request",
        repo.to_str().unwrap(),
        "--sha",
        &tip,
        "--base",
        "HEAD~1",
        "--out",
        out.to_str().unwrap(),
        "--repo",
        "owner/demo",
    ]);
    assert_code(&replaced, 6, "replace");
    assert!(!out.exists(), "replace output remained");
    assert_secret_hidden(&replaced, token, "replace");

    let grepo = scratch.path().join("graft");
    init_repo(&grepo);
    let (c1, _) = commit_file(&grepo, ".agent-ci.toml", &echo_recipe(), "chore: recipe");
    commit_file(
        &grepo,
        "secret.txt",
        &format!("token {token}\n"),
        "chore: secret",
    );
    git(&grepo, &["rm", "secret.txt"]);
    git(&grepo, &["commit", "-q", "-m", "chore: drop secret"]);
    let c3 = git(&grepo, &["rev-parse", "HEAD"]);
    fs::create_dir_all(grepo.join(".git/info")).unwrap();
    fs::write(grepo.join(".git/info/grafts"), format!("{c3} {c1}\n")).unwrap();
    let listed = git(&grepo, &["rev-list", "--objects", &c3]);
    if listed.contains("secret.txt") {
        return;
    }
    let gout = scratch.path().join("graft-out");
    let grafted = kitline(&[
        "report",
        "request",
        grepo.to_str().unwrap(),
        "--sha",
        &c3,
        "--base",
        "HEAD~1",
        "--out",
        gout.to_str().unwrap(),
        "--repo",
        "owner/demo",
    ]);
    assert_code(&grafted, 6, "graft");
    assert!(!gout.exists(), "graft output remained");
    assert_secret_hidden(&grafted, token, "graft");
}

#[test]
fn verify_rejects_huge_years_without_panicking() {
    for stamp in ["300000000000-01-01", "999999999999999999-01-01"] {
        let scratch = Scratch::new();
        let (_repo, req, out, _sha, _tree) = good_report(scratch.path(), stamp);
        patch_report(&out, |text| {
            text.replace("2099-01-01T00:00:00Z", &format!("{stamp}T00:00:00Z"))
                .replace("2099-01-01T00:01:00Z", &format!("{stamp}T00:01:00Z"))
        });
        let verified = kitline(&[
            "report",
            "verify",
            out.to_str().unwrap(),
            "--request",
            req.to_str().unwrap(),
        ]);
        assert_ne!(verified.status.code(), Some(101), "year {stamp} panicked");
        assert_code(&verified, 2, stamp);
        let err = String::from_utf8_lossy(&verified.stderr);
        assert!(!err.contains("panicked"), "{err}");
    }
}

#[test]
fn pin_matches_the_repository_name_exactly() {
    let scratch = Scratch::new();
    let sib = scratch.path().join("dep");
    init_repo(&sib);
    let (tools_rev, _) = commit_file(&sib, "a.txt", "a\n", "chore: tools");
    let (dep_rev, _) = commit_file(&sib, "b.txt", "b\n", "chore: dep");
    let main = scratch.path().join("main");
    init_repo(&main);
    let cargo = format!(
        "tools = {{ git = \"https://github.com/owner/dep-tools\", rev = \"{tools_rev}\" }}\n\
dep = {{ git = \"https://github.com/owner/dep.git\", rev = \"{dep_rev}\" }}\n"
    );
    let recipe = "\
version = 1
timeout = \"20s\"

[[sibling]]
name = \"dep\"
repo = \"owner/dep\"
rev = \"pin:Cargo.toml\"

[[job]]
name = \"test\"
[[job.step]]
name = \"unit\"
run = \"echo ok\"
";
    commit_file(&main, "Cargo.toml", &cargo, "chore: pins");
    commit_file(&main, ".agent-ci.toml", recipe, "chore: recipe");
    let tip = git(&main, &["rev-parse", "HEAD"]);
    let out = scratch.path().join("out");
    let sib_arg = format!("dep={}", sib.display());
    let pinned = kitline(&[
        "report",
        "request",
        main.to_str().unwrap(),
        "--sha",
        &tip,
        "--base",
        "HEAD~1",
        "--out",
        out.to_str().unwrap(),
        "--repo",
        "owner/demo",
        "--sibling",
        &sib_arg,
    ]);
    assert_code(&pinned, 0, "exact pin");
    let body = fs::read_to_string(out.join("request.json")).unwrap();
    assert!(body.contains(&dep_rev), "pinned the wrong rev: {body}");
    assert!(!body.contains(&tools_rev), "pinned dep-tools: {body}");

    let missing_repo = scratch.path().join("missing");
    init_repo(&missing_repo);
    let missing_cargo =
        format!("other = {{ git = \"https://github.com/owner/other\", rev = \"{tools_rev}\" }}\n");
    commit_file(&missing_repo, "Cargo.toml", &missing_cargo, "chore: pins");
    commit_file(&missing_repo, ".agent-ci.toml", recipe, "chore: recipe");
    let missing_sha = git(&missing_repo, &["rev-parse", "HEAD"]);
    let missing_out = scratch.path().join("missing-out");
    let missing = kitline(&[
        "report",
        "request",
        missing_repo.to_str().unwrap(),
        "--sha",
        &missing_sha,
        "--base",
        "HEAD~1",
        "--out",
        missing_out.to_str().unwrap(),
        "--repo",
        "owner/demo",
        "--sibling",
        &sib_arg,
    ]);
    assert_code(&missing, 1, "missing pin");
    assert!(!missing_out.exists(), "missing pin left a directory");
    let err = String::from_utf8_lossy(&missing.stderr);
    assert!(err.contains("pin not found"), "{err}");
    assert!(!err.contains(&tools_rev), "{err}");
}

#[test]
fn pin_window_and_short_run_block_do_not_panic() {
    let scratch = Scratch::new();
    let sib = scratch.path().join("sib");
    init_repo(&sib);
    let (rev, _) = commit_file(&sib, "lib.txt", "v\n", "chore: lib");
    let main = scratch.path().join("main");
    init_repo(&main);
    let mut cargo =
        format!("dep = {{ git = \"https://github.com/owner/sib\", rev = \"{rev}\" }}\n");
    let pos = cargo.find("owner/sib").unwrap();
    let end = pos + "owner/sib".len() + 800;
    while cargo.len() < end - 1 {
        cargo.push('a');
    }
    cargo.push('é');
    let recipe = "\
version = 1
timeout = \"20s\"

[[sibling]]
name = \"sib\"
repo = \"owner/sib\"
rev = \"pin:Cargo.toml\"

[[job]]
name = \"test\"
[[job.step]]
name = \"unit\"
run = \"echo ok\"
";
    commit_file(&main, "Cargo.toml", &cargo, "chore: pins");
    commit_file(&main, ".agent-ci.toml", recipe, "chore: recipe");
    let sha = git(&main, &["rev-parse", "HEAD"]);
    let out = scratch.path().join("out");
    let sib_arg = format!("sib={}", sib.display());
    let pinned = kitline(&[
        "report",
        "request",
        main.to_str().unwrap(),
        "--sha",
        &sha,
        "--base",
        "HEAD~1",
        "--out",
        out.to_str().unwrap(),
        "--repo",
        "owner/demo",
        "--sibling",
        &sib_arg,
    ]);
    assert_ne!(pinned.status.code(), Some(101), "pin window panicked");
    assert_code(&pinned, 0, "pin window");
    let body = fs::read_to_string(out.join("request.json")).unwrap();
    assert!(body.contains(&rev), "{body}");

    let wf = scratch.path().join("wf");
    init_repo(&wf);
    let yaml = "\
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - run: |
          echo hello
         é
";
    let (wf_sha, _) = commit_file(&wf, ".github/workflows/ci.yml", yaml, "chore: workflow");
    let recipe_out = kitline(&[
        "report",
        "recipe",
        wf.to_str().unwrap(),
        "--sha",
        &wf_sha,
        "--workflows-only",
    ]);
    assert_ne!(recipe_out.status.code(), Some(101), "yaml block panicked");
    assert_code(&recipe_out, 0, "yaml block");
    let text = String::from_utf8_lossy(&recipe_out.stdout);
    assert!(text.contains('é'), "{text}");
}

#[test]
fn verify_missing_directory_is_io_and_empty_directory_is_invalid() {
    let scratch = Scratch::new();
    let missing = scratch.path().join("missing-report");
    let plain = kitline(&["report", "verify", missing.to_str().unwrap()]);
    assert_code(&plain, 1, "missing directory");
    assert!(plain.stdout.is_empty(), "missing directory wrote stdout");
    let as_json = kitline(&["report", "verify", missing.to_str().unwrap(), "--json"]);
    assert_code(&as_json, 1, "missing directory json");
    assert!(
        as_json.stdout.is_empty(),
        "missing directory json wrote stdout"
    );
    let err = String::from_utf8_lossy(&as_json.stderr);
    assert!(!err.contains("panicked"), "{err}");

    let empty = scratch.path().join("empty-report");
    fs::create_dir(&empty).unwrap();
    let empty_out = kitline(&["report", "verify", empty.to_str().unwrap()]);
    assert_code(&empty_out, 2, "empty directory");
}

#[test]
fn escaped_token_fields_are_refused_before_verify_echoes_them() {
    let scratch = Scratch::new();
    let secret = "ghp_1234567890abcdef1234";
    let escaped = "\\u0067\\u0068\\u0070\\u005f1234567890abcdef1234";
    let (repo, req, out, sha, _tree) = good_report(scratch.path(), "escaped");
    let from = format!("\"sha\": \"{sha}\"");
    let to = format!("\"sha\": \"{escaped}\"");
    patch_report(&out, |text| text.replacen(&from, &to, 1));

    let publish = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req.to_str().unwrap(),
        "--repo-dir",
        repo.to_str().unwrap(),
        "--status",
        "--dry-run",
    ]);
    assert_code(&publish, 6, "publish escaped sha");
    assert!(publish.stdout.is_empty(), "publish wrote a plan");
    assert_secret_hidden(&publish, secret, "publish escaped sha");

    let json = kitline(&["report", "verify", out.to_str().unwrap(), "--json"]);
    assert_code(&json, 6, "verify --json escaped sha");
    assert!(json.stdout.is_empty(), "verify --json wrote an object");
    assert_secret_hidden(&json, secret, "verify --json escaped sha");

    let bound = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
    ]);
    assert_code(&bound, 6, "verify escaped sha against the request");
    assert!(bound.stdout.is_empty(), "verify wrote a summary");
    assert_secret_hidden(&bound, secret, "verify escaped sha against the request");

    let (repo2, req2, out2, _sha2, _tree2) = good_report(scratch.path(), "started");
    let from = "\"started\": \"2099-01-01T00:00:00Z\"";
    let to = format!("\"started\": \"{secret}\"");
    patch_report(&out2, |text| text.replacen(from, &to, 1));
    let started = kitline(&[
        "report",
        "publish",
        out2.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req2.to_str().unwrap(),
        "--repo-dir",
        repo2.to_str().unwrap(),
        "--status",
        "--dry-run",
    ]);
    assert_code(&started, 6, "publish token in started");
    assert!(started.stdout.is_empty(), "publish wrote a plan");
    assert_secret_hidden(&started, secret, "publish token in started");
}

#[test]
fn publish_redact_env_value_in_an_escaped_sha_is_not_echoed() {
    let _lock = ENV_LOCK.lock().unwrap();
    let scratch = Scratch::new();
    let value = "plain-secret-value-xyz";
    let (repo, req, out, sha, _tree) = good_report(scratch.path(), "env");
    let from = format!("\"sha\": \"{sha}\"");
    patch_report(&out, |text| {
        text.replacen(&from, "\"sha\": \"\\u0070lain-secret-value-xyz\"", 1)
    });
    let run = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "report",
            "publish",
            out.to_str().unwrap(),
            "--repo",
            "HaoZeke/demo",
            "--request",
            req.to_str().unwrap(),
            "--repo-dir",
            repo.to_str().unwrap(),
            "--redact-env",
            "KITREPORT_TEST_SECRET",
            "--status",
            "--dry-run",
        ])
        .env("KITREPORT_TEST_SECRET", value)
        .output()
        .unwrap();
    assert_code(&run, 6, "env value in an escaped sha");
    assert!(run.stdout.is_empty(), "publish wrote a plan");
    assert_secret_hidden(&run, value, "env value in an escaped sha");
}

#[test]
fn multibyte_sha_does_not_panic_in_verify_or_publish() {
    let scratch = Scratch::new();
    let dir = scratch.path().join("multibyte");
    write_skip_report(&dir, "aaaaaaaaaaaé0123456789");
    let verify = kitline(&["report", "verify", dir.to_str().unwrap()]);
    assert_code(&verify, 2, "verify multibyte sha");
    let verify_err = String::from_utf8_lossy(&verify.stderr);
    assert!(!verify_err.contains("panicked"), "{verify_err}");
    assert!(verify.stdout.is_empty(), "verify printed a summary");

    let flag_sets: [&[&str]; 2] = [&["--comment", "--comment-on", "always"], &["--status"]];
    for flags in flag_sets {
        let mut args = vec![
            "report",
            "publish",
            dir.to_str().unwrap(),
            "--repo",
            "owner/demo",
            "--dry-run",
        ];
        args.extend_from_slice(flags);
        let publish = kitline(&args);
        assert_code(&publish, 2, "publish multibyte sha");
        let publish_err = String::from_utf8_lossy(&publish.stderr);
        assert!(!publish_err.contains("panicked"), "{publish_err}");
        assert!(publish.stdout.is_empty(), "publish wrote a plan");
    }
}

#[test]
fn deeply_nested_report_is_invalid_not_a_crash() {
    let scratch = Scratch::new();
    let dir = scratch.path().join("deep");
    fs::create_dir_all(&dir).unwrap();
    let deep = format!("{}{}", "[".repeat(200_000), "]".repeat(200_000));
    fs::write(dir.join("report.json"), deep).unwrap();
    write_sums(&dir);
    let verify = kitline(&["report", "verify", dir.to_str().unwrap()]);
    assert_code(&verify, 2, "verify deep report");
    let publish = kitline(&[
        "report",
        "publish",
        dir.to_str().unwrap(),
        "--repo",
        "owner/demo",
        "--dry-run",
    ]);
    assert_code(&publish, 2, "publish deep report");
}

#[test]
fn sums_errors_do_not_echo_a_token_or_redact_env_value() {
    let _lock = ENV_LOCK.lock().unwrap();
    let scratch = Scratch::new();
    let token = "ghp_ABCDEFGHIJKLMNOPQRSTUV";
    let named = scratch.path().join("named");
    write_skip_report(&named, &"a".repeat(40));
    fs::write(named.join(token), "x").unwrap();
    for sub in ["verify", "publish"] {
        let mut args = vec!["report", sub, named.to_str().unwrap()];
        if sub == "publish" {
            args.extend_from_slice(&["--repo", "owner/demo", "--dry-run"]);
        }
        let out = kitline(&args);
        assert_code(&out, 2, sub);
        assert_secret_hidden(&out, token, sub);
    }

    let value = "plain-secret-value-xyz";
    let listed = scratch.path().join("listed");
    write_skip_report(&listed, &"a".repeat(40));
    let mut sums = fs::read_to_string(listed.join("SHA256SUMS")).unwrap();
    sums.push_str(&format!("{}  {value}\n", "0".repeat(64)));
    fs::write(listed.join("SHA256SUMS"), sums).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "report",
            "publish",
            listed.to_str().unwrap(),
            "--repo",
            "owner/demo",
            "--redact-env",
            "KITREPORT_TEST_SECRET",
            "--dry-run",
        ])
        .env("KITREPORT_TEST_SECRET", value)
        .output()
        .unwrap();
    assert_code(&out, 2, "redact-env value in SHA256SUMS");
    assert_secret_hidden(&out, value, "redact-env value in SHA256SUMS");
}

#[test]
fn publish_refuses_a_path_shaped_sha_repo_or_also() {
    let scratch = Scratch::new();
    let stub = scratch.path().join("gh");
    let capture = scratch.path().join("gh.txt");
    write_exec(
        &stub,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 0\n",
            capture.display()
        ),
    );
    let dir = scratch.path().join("traversal");
    write_skip_report(&dir, "../../../../user/repos");
    let verify = kitline(&["report", "verify", dir.to_str().unwrap()]);
    assert_code(&verify, 2, "verify path-shaped sha");
    assert!(verify.stdout.is_empty(), "verify printed a summary");
    let publish = kitline(&[
        "report",
        "publish",
        dir.to_str().unwrap(),
        "--repo",
        "owner/demo",
        "--status",
        "--comment",
        "--comment-on",
        "always",
        "--gh-bin",
        stub.to_str().unwrap(),
    ]);
    assert_code(&publish, 2, "publish path-shaped sha");
    assert!(!capture.exists(), "gh was invoked for a path-shaped sha");

    let hex = "a".repeat(40);
    let clean = scratch.path().join("clean");
    write_skip_report(&clean, &hex);
    for repo in ["owner/demo/../../../user", "owner", "../demo", "owner/"] {
        let bad = kitline(&[
            "report",
            "publish",
            clean.to_str().unwrap(),
            "--repo",
            repo,
            "--status",
            "--gh-bin",
            stub.to_str().unwrap(),
        ]);
        assert_code(&bad, 1, repo);
        assert!(!capture.exists(), "gh was invoked for --repo {repo}");
    }

    let pending = kitline(&[
        "report",
        "publish",
        "--pending",
        "--repo",
        "owner/demo",
        "--sha",
        "HEAD/../../../../user/repos",
        "--gh-bin",
        stub.to_str().unwrap(),
    ]);
    assert_code(&pending, 2, "pending path-shaped sha");
    assert!(!capture.exists(), "gh was invoked for a pending path sha");

    let (repo, req, out, _sha, _tree) = good_report(scratch.path(), "also");
    let also = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "owner/demo",
        "--request",
        req.to_str().unwrap(),
        "--repo-dir",
        repo.to_str().unwrap(),
        "--status",
        "--also",
        "HEAD",
        "--gh-bin",
        stub.to_str().unwrap(),
    ]);
    assert_code(&also, 2, "--also HEAD");
    assert!(!capture.exists(), "gh was invoked for --also HEAD");
}

#[test]
fn pin_reads_a_rev_written_before_the_name_on_the_same_line() {
    let scratch = Scratch::new();
    let sib = scratch.path().join("dep");
    init_repo(&sib);
    let (dep_rev, _) = commit_file(&sib, "a.txt", "a\n", "chore: dep");
    let (other_rev, _) = commit_file(&sib, "b.txt", "b\n", "chore: other");
    let main = scratch.path().join("main");
    init_repo(&main);
    let cargo = format!(
        "dep = {{ rev = \"{dep_rev}\", git = \"https://github.com/owner/dep\" }}\n\
other = {{ rev = \"{other_rev}\", git = \"https://github.com/owner/other\" }}\n"
    );
    let recipe = "\
version = 1
timeout = \"20s\"

[[sibling]]
name = \"dep\"
repo = \"owner/dep\"
rev = \"pin:Cargo.toml\"

[[job]]
name = \"test\"
[[job.step]]
name = \"unit\"
run = \"echo ok\"
";
    commit_file(&main, "Cargo.toml", &cargo, "chore: pins");
    commit_file(&main, ".agent-ci.toml", recipe, "chore: recipe");
    let tip = git(&main, &["rev-parse", "HEAD"]);
    let out = scratch.path().join("out");
    let sib_arg = format!("dep={}", sib.display());
    let pinned = kitline(&[
        "report",
        "request",
        main.to_str().unwrap(),
        "--sha",
        &tip,
        "--base",
        "HEAD~1",
        "--out",
        out.to_str().unwrap(),
        "--repo",
        "owner/demo",
        "--sibling",
        &sib_arg,
    ]);
    assert_code(&pinned, 0, "same-line pin");
    let body = fs::read_to_string(out.join("request.json")).unwrap();
    assert!(body.contains(&dep_rev), "pinned the wrong rev: {body}");
    assert!(
        !body.contains(&other_rev),
        "pinned the next dependency: {body}"
    );
}

#[test]
fn publish_comment_carries_no_log_content_and_rejects_gist() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    let (sha, tree) = init_repo_with_recipe(&repo);
    let req = scratch.path().join("req");
    assert_code(&stage_request(&repo, &sha, &req), 0, "request");
    let nonce = nonce_of(&req);
    let head = banner(&tree, &sha);
    let log = format!("{head}PRIVATE_BUILD_OUTPUT_MARKER\n```\nrun `make`\n");
    let out = scratch.path().join("out");
    write_report(&ReportSpec {
        out: &out,
        req: &req,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: &nonce,
        overall: "FAIL",
        infra: false,
        log_body: &log,
        tamper_log_sha: false,
        tail_lines: None,
    });
    let rejected = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req.to_str().unwrap(),
        "--gist",
        "--dry-run",
    ]);
    assert_code(&rejected, 1, "--gist flag removed");

    let dry = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req.to_str().unwrap(),
        "--status",
        "--comment",
        "--dry-run",
    ]);
    assert_code(&dry, 0, "comment dry-run");
    let plan = String::from_utf8_lossy(&dry.stdout).into_owned();
    assert!(
        !plan.contains("PRIVATE_BUILD_OUTPUT_MARKER"),
        "log leaked into publish output: {plan}"
    );
    assert!(!plan.contains("Tail of"), "tail block leaked: {plan}");
    assert!(!plan.contains("/gists"), "gist endpoint leaked: {plan}");
    assert!(plan.contains(&sha[..12]), "{plan}");
    assert!(plan.contains(&tree[..12]), "{plan}");
    assert!(plan.contains("test/unit exit 1"), "{plan}");
    assert!(
        plan.contains("Logs are kept locally in the report output directory."),
        "{plan}"
    );
    assert!(plan.contains("\"target_url\":\"\""), "{plan}");
}

fn json_stub(dir: &Path, name: &str, body: &str) -> PathBuf {
    let stub = dir.join(name);
    write_exec(&stub, body);
    stub
}

#[test]
fn publish_json_refuses_a_token_or_env_value_echoed_by_gh() {
    let scratch = Scratch::new();
    let (repo, req, out, _sha, _tree) = good_report(scratch.path(), "json");
    let run = |stub: &Path, extra: &[&str], var: Option<(&str, &str)>| -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kitline"));
        cmd.args([
            "report",
            "publish",
            out.to_str().unwrap(),
            "--repo",
            "HaoZeke/demo",
            "--request",
            req.to_str().unwrap(),
            "--repo-dir",
            repo.to_str().unwrap(),
            "--status",
            "--json",
            "--gh-bin",
            stub.to_str().unwrap(),
        ]);
        cmd.args(extra);
        if let Some((key, val)) = var {
            cmd.env(key, val);
        }
        cmd.output().unwrap()
    };
    let needle = "1234567890abcdef1234";

    let clean = json_stub(
        scratch.path(),
        "gh-clean.sh",
        "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"id\":7}'\n",
    );
    let shown = run(&clean, &[], None);
    assert_code(&shown, 0, "clean gh response");
    let shown_out = String::from_utf8_lossy(&shown.stdout);
    assert!(shown_out.contains("{\\\"id\\\":7}"), "{shown_out}");

    let plain = json_stub(
        scratch.path(),
        "gh-plain.sh",
        "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"id\":\"ghp_1234567890abcdef1234\"}'\n",
    );
    let refused = run(&plain, &[], None);
    assert_code(&refused, 6, "token in the gh response");
    assert!(refused.stdout.is_empty(), "publish --json echoed a token");
    assert_secret_hidden(&refused, needle, "token in the gh response");

    let escaped = json_stub(
        scratch.path(),
        "gh-escaped.sh",
        "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"id\":\"\\u0067hp_1234567890abcdef1234\"}'\n",
    );
    let refused = run(&escaped, &[], None);
    assert_code(&refused, 6, "escaped token in the gh response");
    assert!(refused.stdout.is_empty(), "publish --json echoed a token");
    assert_secret_hidden(&refused, needle, "escaped token in the gh response");

    let echo = json_stub(
        scratch.path(),
        "gh-env.sh",
        "#!/bin/sh\ncat >/dev/null\nprintf '{\"id\":\"%s\"}\\n' \"$KITFU_SECRET\"\n",
    );
    let value = "plain-value-xyz-789";
    let refused = run(
        &echo,
        &["--redact-env", "KITFU_SECRET"],
        Some(("KITFU_SECRET", value)),
    );
    assert_code(&refused, 6, "redact-env value in the gh response");
    assert!(refused.stdout.is_empty(), "publish --json echoed a value");
    assert_secret_hidden(&refused, value, "redact-env value in the gh response");
}

#[test]
fn strict_needs_the_request_and_its_recipe() {
    let scratch = Scratch::new();
    let (repo, req, out, _sha, _tree) = good_report(scratch.path(), "strict");
    let bare = kitline(&["report", "verify", out.to_str().unwrap(), "--strict"]);
    assert_code(&bare, 2, "verify --strict without --request");
    assert!(bare.stdout.is_empty(), "verify wrote a summary");
    let text = combined(&bare);
    assert!(text.contains("--strict requires --request"), "{text}");

    let publish = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--strict",
        "--dry-run",
    ]);
    assert_code(&publish, 2, "publish --strict without --request");
    assert!(publish.stdout.is_empty(), "publish wrote a plan");
    let text = combined(&publish);
    assert!(text.contains("--strict requires --request"), "{text}");

    let args = [
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
    ];
    let mut strict_args = args.to_vec();
    strict_args.push("--strict");
    assert_code(&kitline(&strict_args), 0, "strict with the request");

    fs::remove_file(req.join("recipe.toml")).unwrap();
    assert_code(&kitline(&args), 0, "plain verify without a recipe");
    let no_recipe = kitline(&strict_args);
    assert_code(&no_recipe, 2, "strict without a recipe");
    let text = combined(&no_recipe);
    assert!(text.contains("request has no recipe.toml"), "{text}");
}

#[test]
fn runner_writes_a_relative_out_dir_where_it_was_asked() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    let (sha, _) = init_repo_with_recipe(&repo);
    let req = scratch.path().join("req");
    assert_code(&stage_request(&repo, &sha, &req), 0, "request");
    let ran = Command::new("sh")
        .arg(req.join("ci-run.sh"))
        .arg("rel/out")
        .arg("repo")
        .current_dir(scratch.path())
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "runner\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
    let out = scratch.path().join("rel/out");
    assert!(out.join("report.json").is_file(), "no report.json");
    assert!(out.join("SHA256SUMS").is_file(), "no SHA256SUMS");
    let verified = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--strict",
    ]);
    assert_code(&verified, 0, "relative out verifies");
}

fn stage_timeout_recipe(scratch: &Scratch, run: &str, timeout: &str) -> PathBuf {
    let repo = scratch.path().join("repo");
    init_repo(&repo);
    let recipe = [
        "version = 1",
        "timeout = \"30s\"",
        "max_jobs = 2",
        "",
        "[[job]]",
        "name = \"test\"",
        "os = \"linux\"",
        "[[job.step]]",
        "name = \"unit\"",
        format!("run = \"{run}\"").as_str(),
        format!("timeout = \"{timeout}\"").as_str(),
        "",
    ]
    .join("\n");
    let (sha, _) = commit_file(&repo, ".agent-ci.toml", &recipe, "chore: recipe");
    let req = scratch.path().join("req");
    assert_code(&stage_request(&repo, &sha, &req), 0, "request");
    req
}

#[test]
fn watchdog_sleep_leaves_the_runner_pipes_closed() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let scratch = Scratch::new();
    let req = stage_timeout_recipe(&scratch, "echo ok", "30s");
    let script = req.join("ci-run.sh");
    let text = fs::read_to_string(&script).unwrap();
    assert!(text.contains("exec >/dev/null 2>&1 </dev/null"), "{text}");

    let stubs = scratch.path().join("stubs");
    fs::create_dir_all(&stubs).unwrap();
    write_exec(&stubs.join("pkill"), "#!/bin/sh\nexit 0\n");
    let path = format!(
        "{}:{}",
        stubs.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    for shell in ["/bin/dash", "/bin/bash"] {
        let out = scratch.path().join(shell.rsplit('/').next().unwrap());
        let script = script.clone();
        let repo = scratch.path().join("repo");
        let path = path.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let ran = Command::new(shell)
                .arg(&script)
                .arg(&out)
                .arg(&repo)
                .env("PATH", path)
                .output();
            let _ = tx.send(ran.map(|o| o.status.success()));
        });
        let done = rx.recv_timeout(std::time::Duration::from_secs(15));
        assert_eq!(
            done.ok().and_then(Result::ok),
            Some(true),
            "{shell} did not finish: a watchdog sleep keeps its pipes open"
        );
    }
}

#[test]
fn runner_stops_and_reports_a_timed_out_step() {
    let scratch = Scratch::new();
    let req = stage_timeout_recipe(&scratch, "sleep 25", "1s");
    for shell in ["/bin/dash", "/bin/bash"] {
        let out = scratch.path().join(shell.rsplit('/').next().unwrap());
        let started = std::time::Instant::now();
        let ran = run_request(shell, &req, &out, &scratch.path().join("repo"));
        assert!(
            ran.status.success(),
            "{shell} {}",
            String::from_utf8_lossy(&ran.stderr)
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "{shell} did not stop the timed out step"
        );
        let report = fs::read_to_string(out.join("report.json")).unwrap();
        assert!(
            report.contains("\"status\":\"timeout\""),
            "{shell} {report}"
        );
        assert!(
            report.contains("\"overall\": \"ERROR\""),
            "{shell} {report}"
        );
    }
}

#[test]
fn verify_caps_a_twenty_thousand_deep_array_inside_a_report() {
    let scratch = Scratch::new();
    let (repo, req, out, _sha, _tree) = good_report(scratch.path(), "deep");
    let deep = format!("{}{}", "[".repeat(20_000), "]".repeat(20_000));
    patch_report(&out, |text| {
        text.replacen("{\n", &format!("{{\n\"extra\": {deep},\n"), 1)
    });
    let args = [
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
    ];
    let plain = kitline(&args);
    assert_code(&plain, 2, "verify deep array");
    let text = combined(&plain);
    assert!(text.contains("nesting deeper than 128"), "{text}");
    let mut json_args = args.to_vec();
    json_args.push("--json");
    let json = kitline(&json_args);
    assert_code(&json, 2, "verify --json deep array");
    assert!(json.stdout.is_empty(), "verify --json wrote an object");
}

#[test]
fn publish_json_and_stderr_scrub_duplicate_surrogate_and_deep_responses() {
    let scratch = Scratch::new();
    let (repo, req, out, _sha, _tree) = good_report(scratch.path(), "scrub-r2");
    let run = |stub: &Path, extra: &[&str], var: Option<(&str, &str)>| -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kitline"));
        cmd.args([
            "report",
            "publish",
            out.to_str().unwrap(),
            "--repo",
            "HaoZeke/demo",
            "--request",
            req.to_str().unwrap(),
            "--repo-dir",
            repo.to_str().unwrap(),
            "--status",
            "--json",
            "--gh-bin",
            stub.to_str().unwrap(),
        ]);
        cmd.args(extra);
        if let Some((key, val)) = var {
            cmd.env(key, val);
        }
        cmd.output().unwrap()
    };
    let needle = "1234567890abcdef1234";

    let dup = json_stub(
        scratch.path(),
        "gh-dup.sh",
        concat!(
            "#!/bin/sh\ncat >/dev/null\n",
            "printf '%s\\n' '{\"id\":\"\\u0067hp_1234567890abcdef1234\",\"id\":\"ok\"}'\n",
        ),
    );
    let refused = run(&dup, &[], None);
    assert_code(&refused, 6, "duplicate key escaped token");
    assert!(refused.stdout.is_empty(), "duplicate key echoed stdout");
    assert_secret_hidden(&refused, needle, "duplicate key escaped token");
    let err = String::from_utf8_lossy(&refused.stderr);
    assert!(
        err.contains("redaction refused output: matched ghp_"),
        "{err}"
    );

    let surr = json_stub(
        scratch.path(),
        "gh-surr.sh",
        concat!(
            "#!/bin/sh\ncat >/dev/null\n",
            "printf '%s\\n' ",
            "'{\"note\":\"\\uD83D\\uDE00\",\"id\":\"\\u0067hp_1234567890abcdef1234\"}'\n",
        ),
    );
    let refused = run(&surr, &[], None);
    assert_code(&refused, 6, "surrogate pair alongside escaped token");
    assert!(refused.stdout.is_empty(), "surrogate pair echoed stdout");
    assert_secret_hidden(&refused, needle, "surrogate pair escaped token");

    let deep_body = format!(
        "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' \
         '{open}{{\"id\":\"\\u0067hp_{needle}\"}}{close}'\n",
        open = "[".repeat(200),
        needle = needle,
        close = "]".repeat(200),
    );
    let deep = json_stub(scratch.path(), "gh-deep.sh", &deep_body);
    let refused = run(&deep, &[], None);
    assert_code(&refused, 6, "200-deep array escaped token");
    assert!(refused.stdout.is_empty(), "deep array echoed stdout");
    assert_secret_hidden(&refused, needle, "deep array escaped token");

    let broken = json_stub(
        scratch.path(),
        "gh-broken.sh",
        "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"id\":\"unterminated'\n",
    );
    let refused = run(&broken, &[], None);
    assert_code(&refused, 6, "unscannable response fails closed");
    assert!(refused.stdout.is_empty(), "unscannable echoed stdout");

    let surr_env = json_stub(
        scratch.path(),
        "gh-surr-env.sh",
        concat!(
            "#!/bin/sh\ncat >/dev/null\n",
            "printf '%s\\n' ",
            "'{\"note\":\"\\uD83D\\uDE00\",\"id\":\"\\u0070lain-secret-xyz-99\"}'\n",
        ),
    );
    let refused = run(
        &surr_env,
        &["--redact-env", "KITFU_R2_SECRET"],
        Some(("KITFU_R2_SECRET", "plain-secret-xyz-99")),
    );
    assert_code(&refused, 6, "escaped redact-env in surrogate response");
    assert!(refused.stdout.is_empty(), "surrogate redact-env stdout");
    assert_secret_hidden(&refused, "plain-secret-xyz-99", "surrogate redact-env");

    let fail_stderr = json_stub(
        scratch.path(),
        "gh-fail-esc.sh",
        concat!(
            "#!/bin/sh\ncat >/dev/null\n",
            "printf '%s\\n' '{\"id\":\"\\u0067hp_1234567890abcdef1234\"}' >&2\nexit 1\n",
        ),
    );
    let failed = run(&fail_stderr, &[], None);
    assert_code(&failed, 5, "failing gh with escaped token on stderr");
    assert!(failed.stdout.is_empty(), "failing gh wrote stdout");
    assert_secret_hidden(&failed, needle, "failing gh escaped stderr");
    let err = String::from_utf8_lossy(&failed.stderr);
    assert!(err.contains("[redacted]"), "{err}");
}

#[test]
fn comment_sanitizes_newlines_and_fences_in_branch_and_env_fields() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    let (sha, tree) = init_repo_with_recipe(&repo);
    let req = scratch.path().join("req");
    assert_code(&stage_request(&repo, &sha, &req), 0, "request");
    let nonce = nonce_of(&req);
    let head = banner(&tree, &sha);
    let log = format!("{head}   ```   \n**BROKENFENCE**\n");
    let out = scratch.path().join("out");
    write_report(&ReportSpec {
        out: &out,
        req: &req,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: &nonce,
        overall: "FAIL",
        infra: false,
        log_body: &log,
        tamper_log_sha: false,
        tail_lines: None,
    });
    patch_report(&out, |text| {
        text.replace(
            "\"branch\": \"develop\"",
            "\"branch\": \"dev\\n```\\nextra\"",
        )
        .replace(
            "\"os\": \"Ubuntu 24.04\"",
            "\"os\": \"Ubuntu 24.04\\n~~~\\n\"",
        )
    });
    let dry = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req.to_str().unwrap(),
        "--comment",
        "--dry-run",
    ]);
    assert_code(&dry, 0, "comment dry-run with hostile branch and env");
    let plan = String::from_utf8_lossy(&dry.stdout).into_owned();
    assert!(!plan.contains("```"), "fence leaked into comment: {plan}");
    assert!(
        !plan.contains("~~~"),
        "tilde fence leaked into comment: {plan}"
    );
    assert!(
        !plan.contains("**BROKENFENCE**"),
        "log content leaked into comment: {plan}"
    );
    assert!(plan.contains("HaoZeke/demo@dev"), "{plan}");
}

#[test]
fn runner_timeout_stops_grandchildren_and_keeps_sha256sums_valid() {
    for shell in ["/bin/dash", "/bin/bash"] {
        let scratch = Scratch::new();
        let repo = scratch.path().join("repo");
        init_repo(&repo);
        let pidfile = scratch.path().join("hang.pid");
        let pid_lit = pidfile.display().to_string().replace('\'', "'\\''");
        let hang = format!(
            "trap '' TERM\nprintf '%s\\n' \"$$\" > '{pid_lit}'\nsleep 45\nprintf LEAKED >&2\n"
        );
        let recipe = [
            "version = 1",
            "timeout = \"30s\"",
            "max_jobs = 2",
            "",
            "[[job]]",
            "name = \"test\"",
            "os = \"linux\"",
            "[[job.step]]",
            "name = \"unit\"",
            "run = \"sh hang.sh\"",
            "timeout = \"1s\"",
            "",
        ]
        .join("\n");
        commit_file(&repo, "hang.sh", &hang, "chore: hang script");
        let (sha, _) = commit_file(&repo, ".agent-ci.toml", &recipe, "chore: recipe");
        let req = scratch.path().join("req");
        assert_code(&stage_request(&repo, &sha, &req), 0, "request");
        let out = scratch.path().join("out");
        let started = std::time::Instant::now();
        let ran = run_request(shell, &req, &out, &scratch.path().join("repo"));
        assert!(
            ran.status.success(),
            "{shell} {}",
            String::from_utf8_lossy(&ran.stderr)
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "{shell} did not return after the timeout"
        );
        let pid = fs::read_to_string(&pidfile).unwrap_or_default();
        let pid = pid.trim();
        assert!(!pid.is_empty(), "{shell} hang.sh did not record its pid");
        let alive = Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(
            !alive.success(),
            "{shell} left pid {pid} running after timeout"
        );
        std::thread::sleep(std::time::Duration::from_secs(2));
        let log = fs::read_to_string(out.join("logs/test-unit.log")).unwrap();
        assert!(
            !log.contains("LEAKED"),
            "{shell} grandchild wrote after timeout: {log}"
        );
        let verified = kitline(&[
            "report",
            "verify",
            out.to_str().unwrap(),
            "--request",
            req.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
        ]);
        assert_code(&verified, 4, shell);
    }
}

#[test]
fn publish_pending_rejects_strict_with_exit_two() {
    let scratch = Scratch::new();
    let (_repo, req, _out, sha, _tree) = good_report(scratch.path(), "pending-strict");
    let without_req = kitline(&[
        "report",
        "publish",
        "--pending",
        "--sha",
        &sha,
        "--repo",
        "HaoZeke/demo",
        "--strict",
        "--dry-run",
    ]);
    assert_code(&without_req, 2, "pending --strict without request");
    assert!(without_req.stdout.is_empty(), "pending --strict wrote plan");
    let text = combined(&without_req);
    assert!(
        text.contains("--strict") && text.contains("--pending"),
        "{text}"
    );

    let with_req = kitline(&[
        "report",
        "publish",
        "--pending",
        "--sha",
        &sha,
        "--repo",
        "HaoZeke/demo",
        "--request",
        req.to_str().unwrap(),
        "--strict",
        "--dry-run",
    ]);
    assert_code(&with_req, 2, "pending --strict with request");
    assert!(with_req.stdout.is_empty(), "pending --strict wrote plan");

    let help = kitline(&["--help"]);
    assert_code(&help, 0, "top-level help");
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_text.contains("[--strict] [--dry-run] [--json]"),
        "{help_text}"
    );
}

#[test]
fn oversized_log_keeps_the_verified_archive_and_fits_the_encoded_update() {
    let scratch = Scratch::new();
    let dir = scratch.path();
    let repo = dir.join("repo");
    let (sha, tree) = init_repo_with_recipe(&repo);
    let req = dir.join("req");
    assert_code(&stage_request(&repo, &sha, &req), 0, "request");
    let out = dir.join("out");
    let mut log = banner(&tree, &sha);
    let ending = "end of step\n".repeat(41);
    log.push_str(&"a".repeat(22_701_750 - log.len() - ending.len()));
    log.push_str(&ending);
    write_report(&ReportSpec {
        out: &out,
        req: &req,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: &nonce_of(&req),
        overall: "PASS",
        infra: false,
        log_body: &log,
        tamper_log_sha: false,
        tail_lines: None,
    });
    let sums = fs::read(out.join("SHA256SUMS")).unwrap();
    let stub = dir.join("capture.sh");
    let blob = "a".repeat(64);
    write_exec(
        &stub,
        &format!(
            "#!/bin/sh\nset -eu\ncase \"$3\" in\n\
             GET) echo '{{\"sha\":\"{blob}\"}}'\n             exit 0 ;;\n\
             PUT) cat > \"$(dirname \"$0\")/put.json\" ;;\n\
             POST) cat >/dev/null ;;\n\
             *) exit 9 ;;\nesac\necho '{{}}'\n"
        ),
    );
    let args = [
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req.to_str().unwrap(),
        "--logs-repo",
        "owner/logs",
        "--gh-bin",
        stub.to_str().unwrap(),
        "--status",
    ];
    let dry = kitline(&[&args[..], &["--dry-run"]].concat());
    assert_code(&dry, 0, "preview oversized report");
    assert!(!dir.join("put.json").exists());
    let preview = String::from_utf8(dry.stdout).unwrap();
    let size = preview
        .split_once("\"content_bytes\":")
        .unwrap()
        .1
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap()
        .parse::<usize>()
        .unwrap();
    assert!(size > 0 && size < log.len());
    assert_code(&kitline(&args), 0, "capture encoded update");
    let body = fs::read_to_string(dir.join("put.json")).unwrap();
    assert!(body.len() <= 8 * 1024 * 1024);
    assert!(body.contains(&format!("\"sha\":\"{blob}\"")));
    let encoded = body
        .split_once("\"content\":\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    assert_eq!(encoded.len(), size.div_ceil(3) * 4);
    assert_eq!(fs::read(out.join("SHA256SUMS")).unwrap(), sums);
    assert_eq!(
        fs::read(out.join("logs/test-unit.log")).unwrap(),
        log.as_bytes()
    );
    let verify = kitline(&[
        "report",
        "verify",
        out.to_str().unwrap(),
        "--request",
        req.to_str().unwrap(),
        "--strict",
    ]);
    assert_code(&verify, 0, "full archive after upload");
}

#[test]
fn publish_commits_scrubbed_logs_to_logs_repo_and_links_only() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    let (sha, tree) = init_repo_with_recipe(&repo);
    let req = scratch.path().join("req");
    assert_code(&stage_request(&repo, &sha, &req), 0, "request");
    let nonce = nonce_of(&req);
    let head = banner(&tree, &sha);
    let log = format!("{head}PRIVATE_STEP_LOG_LINE\necho \"hello\n```\nrun ok\n");
    let out = scratch.path().join("out");
    write_report(&ReportSpec {
        out: &out,
        req: &req,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: &nonce,
        overall: "FAIL",
        infra: false,
        log_body: &log,
        tamper_log_sha: false,
        tail_lines: None,
    });

    // 1. --dry-run shows planned PUT with content_bytes and content_sha256, not content
    let dry = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req.to_str().unwrap(),
        "--logs-repo",
        "HaoZeke/agent-ci-logs",
        "--status",
        "--comment",
        "--dry-run",
    ]);
    assert_code(&dry, 0, "logs-repo dry-run");
    let plan = String::from_utf8_lossy(&dry.stdout);
    let want_path = format!("HaoZeke/demo/{sha}.md");
    let want_url = format!("https://github.com/HaoZeke/agent-ci-logs/blob/HEAD/{want_path}");
    assert!(
        plan.contains(&format!(
            "/repos/HaoZeke/agent-ci-logs/contents/{want_path}"
        )),
        "{plan}"
    );
    assert!(plan.contains("\"method\":\"PUT\""), "{plan}");
    assert!(plan.contains("\"content_bytes\":"), "{plan}");
    assert!(plan.contains("\"content_sha256\":"), "{plan}");
    assert!(
        !plan.contains("\"content\":"),
        "dry-run leaked content: {plan}"
    );
    assert!(
        !plan.contains("PRIVATE_STEP_LOG_LINE"),
        "log leaked: {plan}"
    );
    assert!(plan.contains(&want_url), "{plan}");

    // 2. Live run (new file: GET 404 -> PUT without sha, status & comment link to html_url)
    let log_dir = scratch.path().join("gh-capture");
    fs::create_dir_all(&log_dir).unwrap();
    let stub = scratch.path().join("gh-logs.sh");
    let existing_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let stub_body = format!(
        concat!(
            "#!/bin/sh\n",
            "mode_file=\"{dir}/mode\"\n",
            "calls_file=\"{dir}/calls.txt\"\n",
            "body_file=\"{dir}/put-body.json\"\n",
            "printf '%s\\n' \"$*\" >> \"$calls_file\"\n",
            "if [ \"$2\" = \"-X\" ] && [ \"$3\" = \"GET\" ]; then\n",
            "  if [ -f \"$mode_file\" ]; then\n",
            "    printf '{{\"sha\":\"{es}\"}}\\n'\n",
            "    exit 0\n",
            "  fi\n",
            "  printf 'HTTP 404 Not Found\\n' >&2\n",
            "  exit 1\n",
            "fi\n",
            "if [ \"$2\" = \"-X\" ] && [ \"$3\" = \"PUT\" ]; then\n",
            "  cat > \"$body_file\"\n",
            "  printf '{{\"content\":{{\"html_url\":\"{url}\"}}}}\\n'\n",
            "  exit 0\n",
            "fi\n",
            "cat >> \"{dir}/follow-bodies.txt\"\n",
            "printf '\\n' >> \"{dir}/follow-bodies.txt\"\n",
            "printf '{{\"id\":1}}\\n'\n",
        ),
        dir = log_dir.display(),
        es = existing_sha,
        url = want_url,
    );
    write_exec(&stub, &stub_body);

    let live = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req.to_str().unwrap(),
        "--logs-repo",
        "HaoZeke/agent-ci-logs",
        "--status",
        "--comment",
        "--gh-bin",
        stub.to_str().unwrap(),
    ]);
    assert_code(&live, 0, "live logs-repo publish");
    let calls = fs::read_to_string(log_dir.join("calls.txt")).unwrap();
    assert!(
        calls.contains(&format!(
            "-X PUT /repos/HaoZeke/agent-ci-logs/contents/{want_path}"
        )),
        "{calls}"
    );
    let put_body = fs::read_to_string(log_dir.join("put-body.json")).unwrap();
    assert!(put_body.contains("\"content\":\""), "{put_body}");
    assert!(
        !put_body.contains("\"sha\":"),
        "new file included sha: {put_body}"
    );
    let follow = fs::read_to_string(log_dir.join("follow-bodies.txt")).unwrap();
    assert!(follow.contains(&want_url), "{follow}");
    assert!(
        !follow.contains("PRIVATE_STEP_LOG_LINE"),
        "log leaked: {follow}"
    );

    // 3. Existing-file case (GET returns existing blob sha -> PUT includes sha)
    fs::write(log_dir.join("mode"), "exists").unwrap();
    let update = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .env("KITLINE_REPORT_LOGS_REPO", "HaoZeke/agent-ci-logs")
        .args([
            "report",
            "publish",
            out.to_str().unwrap(),
            "--repo",
            "HaoZeke/demo",
            "--request",
            req.to_str().unwrap(),
            "--status",
            "--gh-bin",
            stub.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_code(&update, 0, "existing file update via env var");
    let put_body2 = fs::read_to_string(log_dir.join("put-body.json")).unwrap();
    assert!(
        put_body2.contains(&format!("\"sha\":\"{existing_sha}\"")),
        "update missing blob sha: {put_body2}"
    );

    // 4. Secret in log refuses publish with exit 6 and makes NO PUT call
    let tok_calls = scratch.path().join("tok-calls.txt");
    let tok_stub = scratch.path().join("gh-tok.sh");
    write_exec(
        &tok_stub,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 0\n",
            tok_calls.display()
        ),
    );
    let out_tok = scratch.path().join("out-tok");
    let log_tok = format!("{head}leaked ghp_1234567890abcdef1234\n");
    write_report(&ReportSpec {
        out: &out_tok,
        req: &req,
        repo: "HaoZeke/demo",
        sha: &sha,
        tree: &tree,
        nonce: &nonce,
        overall: "FAIL",
        infra: false,
        log_body: &log_tok,
        tamper_log_sha: false,
        tail_lines: None,
    });
    let refused = kitline(&[
        "report",
        "publish",
        out_tok.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req.to_str().unwrap(),
        "--logs-repo",
        "HaoZeke/agent-ci-logs",
        "--status",
        "--gh-bin",
        tok_stub.to_str().unwrap(),
    ]);
    assert_code(&refused, 6, "secret in log refuses PUT");
    assert!(refused.stdout.is_empty(), "refusal wrote stdout");
    assert!(!tok_calls.exists(), "gh was called despite secret in log");

    // 5. Invalid --logs-repo rejected before any gh call
    let bad_lr = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req.to_str().unwrap(),
        "--logs-repo",
        "../bad",
        "--status",
        "--gh-bin",
        tok_stub.to_str().unwrap(),
    ]);
    assert_code(&bad_lr, 1, "invalid logs-repo");
    let bad_err = String::from_utf8_lossy(&bad_lr.stderr);
    assert!(
        bad_err.contains("--logs-repo (or KITLINE_REPORT_LOGS_REPO) must be OWNER/NAME"),
        "{bad_err}"
    );
    assert!(!bad_err.contains("--repo must"), "{bad_err}");
    assert!(!tok_calls.exists(), "gh called with invalid logs-repo");
}

#[test]
fn publish_uses_logs_repo_from_recipe_toml() {
    let scratch = Scratch::new();
    let (repo, req, out, sha, _tree) = good_report(scratch.path(), "recipe-logs");
    let recipe_path = req.join("recipe.toml");
    let mut recipe = fs::read_to_string(&recipe_path).unwrap();
    recipe.insert_str(0, "logs_repo = \"HaoZeke/agent-ci-logs\"\n");
    fs::write(&recipe_path, recipe).unwrap();
    let dry = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "HaoZeke/demo",
        "--request",
        req.to_str().unwrap(),
        "--repo-dir",
        repo.to_str().unwrap(),
        "--dry-run",
    ]);
    assert_code(&dry, 0, "recipe logs_repo dry-run");
    let plan = String::from_utf8_lossy(&dry.stdout);
    let want = format!("/repos/HaoZeke/agent-ci-logs/contents/HaoZeke/demo/{sha}.md");
    assert!(plan.contains(&want), "{plan}");
    assert!(plan.contains("\"content_bytes\":"), "{plan}");
    assert!(plan.contains("\"content_sha256\":"), "{plan}");
    assert!(!plan.contains("\"content\":"), "{plan}");
}

fn publish_dry_run(dirs: (&Path, &Path, &Path), extra: &[&str], logs_var: Option<&str>) -> Output {
    let (out, req, repo) = dirs;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kitline"));
    cmd.env_remove("KITLINE_REPORT_LOGS_REPO");
    if let Some(value) = logs_var {
        cmd.env("KITLINE_REPORT_LOGS_REPO", value);
    }
    cmd.args(["report", "publish"])
        .arg(out)
        .args(["--repo", "HaoZeke/demo", "--request"])
        .arg(req)
        .arg("--repo-dir")
        .arg(repo)
        .arg("--dry-run")
        .args(extra)
        .output()
        .unwrap()
}

fn assert_slug_error(out: &Output, code: i32, want: &str, what: &str) {
    assert_code(out, code, what);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(want), "{what}: {err}");
    assert!(out.stdout.is_empty(), "{what} wrote stdout");
}

#[test]
fn bad_logs_repo_errors_name_the_flag_variable_or_recipe_key() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let scratch = Scratch::new();
    let (repo, req, out, _sha, _tree) = good_report(scratch.path(), "bad-logs-repo");
    let dirs = (out.as_path(), req.as_path(), repo.as_path());
    let flag_msg = "--logs-repo (or KITLINE_REPORT_LOGS_REPO) must be OWNER/NAME";
    for bad in ["../bad", "not-a-slug", "owner/a/b", "owner/name "] {
        let flagged = publish_dry_run(dirs, &["--logs-repo", bad], None);
        assert_slug_error(&flagged, 1, flag_msg, bad);
        let err = String::from_utf8_lossy(&flagged.stderr);
        assert!(!err.contains("--repo must"), "{bad}: {err}");
        let via_var = publish_dry_run(dirs, &[], Some(bad));
        assert_slug_error(&via_var, 1, flag_msg, bad);
        let err = String::from_utf8_lossy(&via_var.stderr);
        assert!(!err.contains("--repo must"), "{bad}: {err}");
    }

    let bad_repo = kitline(&[
        "report",
        "publish",
        out.to_str().unwrap(),
        "--repo",
        "not-a-slug",
        "--request",
        req.to_str().unwrap(),
        "--logs-repo",
        "HaoZeke/agent-ci-logs",
        "--dry-run",
    ]);
    assert_slug_error(&bad_repo, 1, "--repo must be OWNER/NAME", "bad --repo");
    let err = String::from_utf8_lossy(&bad_repo.stderr);
    assert!(!err.contains("--logs-repo"), "{err}");

    let recipe_path = req.join("recipe.toml");
    let mut recipe = fs::read_to_string(&recipe_path).unwrap();
    recipe.insert_str(0, "logs_repo = \"../bad\"\n");
    fs::write(&recipe_path, recipe).unwrap();
    let from_recipe = publish_dry_run(dirs, &[], None);
    assert_slug_error(
        &from_recipe,
        2,
        "logs_repo in recipe.toml must be OWNER/NAME",
        "bad recipe logs_repo",
    );
    let overridden = publish_dry_run(dirs, &["--logs-repo", "HaoZeke/agent-ci-logs"], None);
    assert_code(&overridden, 0, "flag overrides a bad recipe key");
}

#[test]
fn publish_help_does_not_print_the_logs_repo_variable() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let marker = "HaoZeke/logs-marker-not-for-help";
    let out = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .env("KITLINE_REPORT_LOGS_REPO", marker)
        .args(["report", "publish", "--help"])
        .output()
        .unwrap();
    assert_code(&out, 0, "publish help");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("--logs-repo"), "{text}");
    assert!(text.contains("KITLINE_REPORT_LOGS_REPO"), "{text}");
    assert!(
        !text.contains(marker),
        "help printed the variable value: {text}"
    );
    let top = kitline(&["--help"]);
    assert_code(&top, 0, "top-level help");
    let top_text = String::from_utf8_lossy(&top.stdout);
    assert!(top_text.contains("private logs repository"), "{top_text}");
}

/// Hide the session launchers while keeping the other PATH entries in
/// order. A wrapper can need the next executable with the same name.
fn path_without(dir: &Path, deny: &[&str]) -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    filtered_path(dir, std::env::split_paths(&path), deny)
}

fn filtered_path(
    dir: &Path,
    entries: impl IntoIterator<Item = PathBuf>,
    deny: &[&str],
) -> std::ffi::OsString {
    let mut result = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for entry in entries {
        let Ok(source) = entry.canonicalize() else {
            continue;
        };
        let Ok(rd) = fs::read_dir(&source) else {
            continue;
        };
        if !seen.insert(source) {
            continue;
        }
        let dest = dir.join(result.len().to_string());
        fs::create_dir(&dest).unwrap();
        for item in rd.flatten() {
            let name = item.file_name();
            if deny.iter().any(|den| name == *den) || item.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            std::os::unix::fs::symlink(item.path(), dest.join(name)).unwrap();
        }
        result.push(dest);
    }
    std::env::join_paths(result).unwrap()
}

#[test]
fn filtered_path_keeps_wrappers_and_their_delegates_in_order() {
    let scratch = Scratch::new();
    let dirs = ["first", "second"].map(|name| scratch.path().join(name));
    for dir in &dirs {
        fs::create_dir(dir).unwrap();
        for tool in ["program", "setsid", "perl"] {
            write_exec(&dir.join(tool), "#!/bin/sh\nexit 0\n");
        }
    }
    let path = filtered_path(scratch.path(), dirs.clone(), &["setsid", "perl"]);
    let filtered: Vec<_> = std::env::split_paths(&path).collect();
    assert_eq!(filtered.len(), dirs.len());
    for (bin, source) in filtered.iter().zip(dirs) {
        assert_eq!(
            bin.join("program").canonicalize().unwrap(),
            source.join("program").canonicalize().unwrap()
        );
        assert!(!bin.join("setsid").exists());
        assert!(!bin.join("perl").exists());
    }
}

/// Runs one timed step under dash and bash and checks that no survivor
/// appends to the hashed log. `@LOG@` is the log path inside the output.
fn assert_timeout_leaves_no_writer(script: &str, hide_session_tools: bool) {
    for shell in ["/bin/dash", "/bin/bash"] {
        let scratch = Scratch::new();
        let repo = scratch.path().join("repo");
        init_repo(&repo);
        let out = scratch.path().join("out");
        let log = out.join("logs/test-unit.log");
        let log_lit = log.display().to_string().replace('\'', "'\\''");
        commit_file(
            &repo,
            "hang.sh",
            &script.replace("@LOG@", &log_lit),
            "chore: hang script",
        );
        let recipe = [
            "version = 1",
            "timeout = \"30s\"",
            "max_jobs = 2",
            "",
            "[[job]]",
            "name = \"test\"",
            "os = \"linux\"",
            "[[job.step]]",
            "name = \"unit\"",
            "run = \"sh hang.sh\"",
            "timeout = \"1s\"",
            "",
        ]
        .join("\n");
        let (sha, _) = commit_file(&repo, ".agent-ci.toml", &recipe, "chore: recipe");
        let req = scratch.path().join("req");
        assert_code(&stage_request(&repo, &sha, &req), 0, "request");
        let mut cmd = Command::new(shell);
        cmd.arg(req.join("ci-run.sh")).arg(&out).arg(&repo);
        if hide_session_tools {
            let bin = scratch.path().join("bin");
            fs::create_dir_all(&bin).unwrap();
            let path = path_without(&bin, &["setsid", "perl"]);
            let probe = Command::new(shell)
                .arg("-c")
                .arg("command -v setsid >/dev/null || command -v perl >/dev/null")
                .env("PATH", &path)
                .status()
                .unwrap();
            assert!(!probe.success(), "{shell} can still launch a session");
            cmd.env("PATH", &path);
        }
        let started = std::time::Instant::now();
        let ran = cmd.output().unwrap();
        assert!(
            ran.status.success(),
            "{shell} {}\n{}",
            String::from_utf8_lossy(&ran.stderr),
            String::from_utf8_lossy(&ran.stdout)
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "{shell} did not return after the timeout"
        );
        std::thread::sleep(std::time::Duration::from_secs(4));
        let text = fs::read_to_string(&log).unwrap();
        assert!(
            !text.contains("LEAKED"),
            "{shell} wrote after timeout: {text}"
        );
        let verified = kitline(&[
            "report",
            "verify",
            out.to_str().unwrap(),
            "--request",
            req.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
        ]);
        assert_code(&verified, 4, shell);
    }
}

#[test]
fn timeout_ignoring_parent_cannot_background_a_writer_after_its_child_dies() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    assert_timeout_leaves_no_writer(
        "trap '' TERM\n\
         (trap - TERM; sleep 45)\n\
         (trap '' TERM HUP; sleep 3; printf LEAKED >> '@LOG@') &\n",
        false,
    );
}

#[test]
fn timeout_term_handler_cannot_fork_a_writer_above_a_running_child() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    assert_timeout_leaves_no_writer(
        "writer() { trap '' TERM HUP; sleep 3; printf LEAKED >> '@LOG@'; }\n\
         on_term() { writer & exit 0; }\n\
         trap on_term TERM\n\
         sleep 45 &\n\
         wait\n",
        false,
    );
}

#[test]
fn timeout_leaf_term_handler_writer_is_killed_with_the_group() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    assert_timeout_leaves_no_writer(
        "writer() { trap '' TERM HUP; sleep 3; printf LEAKED >> '@LOG@'; }\n\
         on_term() { writer & exit 0; }\n\
         trap on_term TERM\n\
         while :; do :; done\n",
        false,
    );
}

#[test]
fn timeout_leaf_term_handler_setpgid_writer_is_killed_with_session() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    assert_timeout_leaves_no_writer(
        "ready=\"$PWD/pgid-ready\"\n\
         on_term() {\n\
           perl -e '\n\
             use POSIX ();\n\
             POSIX::setpgid(0, 0) or die $!;\n\
             $SIG{TERM} = \"IGNORE\";\n\
             $SIG{HUP} = \"IGNORE\";\n\
             open my $r, \">\", $ARGV[1] or die $!;\n\
             close $r;\n\
             sleep 3;\n\
             open my $fh, \">>\", $ARGV[0] or die $!;\n\
             print $fh \"LEAKED\\n\";\n\
           ' '@LOG@' \"$ready\" &\n\
           i=0\n\
           while [ ! -f \"$ready\" ] && [ \"$i\" -lt 50 ]; do\n\
             sleep 0.01\n\
             i=$((i + 1))\n\
           done\n\
           exit 0\n\
         }\n\
         trap on_term TERM\n\
         while :; do :; done\n",
        false,
    );
}

#[test]
fn timeout_ignoring_parent_is_stopped_without_setsid_or_perl() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    assert_timeout_leaves_no_writer(
        "trap '' TERM\n\
         (trap - TERM; sleep 45)\n\
         (trap '' TERM HUP; sleep 3; printf LEAKED >> '@LOG@') &\n",
        true,
    );
}

#[test]
fn timeout_reparented_setpgid_writer_is_killed_with_session() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    assert_timeout_leaves_no_writer(
        "(perl -e '\n\
           use POSIX ();\n\
           POSIX::setpgid(0, 0) or die $!;\n\
           $SIG{TERM} = \"IGNORE\";\n\
           $SIG{HUP} = \"IGNORE\";\n\
           sleep 4;\n\
           open my $fh, \">>\", $ARGV[0] or die $!;\n\
           print $fh \"LEAKED\\n\";\n\
         ' '@LOG@' &)\n\
         sleep 45\n",
        false,
    );
}

#[test]
fn publish_pending_refuses_bad_logs_repo_before_calling_gh() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let scratch = Scratch::new();
    let (_repo, req, _out, sha, _tree) = good_report(scratch.path(), "pending-bad-logs-repo");
    let called = scratch.path().join("gh-called");
    let stub = scratch.path().join("gh-stub.sh");
    let script = format!(
        "#!/bin/sh\nprintf called > '{}'\nprintf '{{\"id\":1}}\\n'\n",
        called.display()
    );
    write_exec(&stub, &script);

    let flag_msg = "--logs-repo (or KITLINE_REPORT_LOGS_REPO) must be OWNER/NAME";
    let run_pending = |extra: &[&str], logs_var: Option<&str>| -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kitline"));
        cmd.env_remove("KITLINE_REPORT_LOGS_REPO");
        if let Some(value) = logs_var {
            cmd.env("KITLINE_REPORT_LOGS_REPO", value);
        }
        cmd.args([
            "report",
            "publish",
            "--pending",
            "--sha",
            &sha,
            "--repo",
            "HaoZeke/demo",
            "--gh-bin",
            stub.to_str().unwrap(),
        ])
        .args(extra)
        .output()
        .unwrap()
    };

    for bad in ["../bad", "not-a-slug", "owner/a/b", "owner/name "] {
        let flagged = run_pending(&["--logs-repo", bad], None);
        assert_slug_error(&flagged, 1, flag_msg, bad);
        let err = String::from_utf8_lossy(&flagged.stderr);
        assert!(!err.contains("--repo must"), "{bad}: {err}");
        assert!(!called.exists(), "gh stub was called for --logs-repo {bad}");

        let via_var = run_pending(&[], Some(bad));
        assert_slug_error(&via_var, 1, flag_msg, bad);
        let err = String::from_utf8_lossy(&via_var.stderr);
        assert!(!err.contains("--repo must"), "{bad}: {err}");
        assert!(!called.exists(), "gh stub was called for env {bad}");
    }

    let recipe_path = req.join("recipe.toml");
    let mut recipe = fs::read_to_string(&recipe_path).unwrap();
    recipe.insert_str(0, "logs_repo = \"../bad\"\n");
    fs::write(&recipe_path, recipe).unwrap();

    let from_recipe = run_pending(&["--request", req.to_str().unwrap()], None);
    assert_slug_error(
        &from_recipe,
        2,
        "logs_repo in recipe.toml must be OWNER/NAME",
        "pending bad recipe logs_repo",
    );
    assert!(!called.exists(), "gh stub was called for bad recipe key");

    let overridden = run_pending(
        &[
            "--request",
            req.to_str().unwrap(),
            "--logs-repo",
            "HaoZeke/agent-ci-logs",
            "--dry-run",
        ],
        None,
    );
    assert_code(&overridden, 0, "pending flag overrides a bad recipe key");
    assert!(!called.exists(), "gh stub was called during --dry-run");
}

#[test]
fn publish_refuses_a_skipped_step_log_outside_the_report() {
    let scratch = Scratch::new();
    let (_repo, req, out, _sha, _tree) = good_report(scratch.path(), "skip-log-escape");
    let outside = scratch.path().join("outside.txt");
    fs::write(&outside, "OUTSIDE_FILE_MARKER\n").unwrap();
    let called = scratch.path().join("gh-called");
    let stub = scratch.path().join("gh-stub.sh");
    let script = format!(
        "#!/bin/sh\nprintf called > '{}'\ncat > /dev/null\nprintf '{{\"id\":1}}\\n'\n",
        called.display()
    );
    write_exec(&stub, &script);
    let original = fs::read_to_string(out.join("report.json")).unwrap();
    let anchor = "\"skip_reason\": null\n}";
    assert!(original.contains(anchor), "{original}");
    let absolute = outside.display().to_string();
    for log in [absolute.as_str(), "../../outside.txt"] {
        let step = format!(
            "{anchor}, {{\"id\": \"test/skipped\", \"job\": \"test\", \"name\": \"skipped\", \
             \"cmd\": \"echo no\", \"status\": \"skip\", \"exit\": 1, \"duration_ms\": 0, \
             \"log\": \"{log}\", \"log_sha256\": \"\", \"log_bytes\": 0, \"tail\": [], \
             \"skip_reason\": \"needs-secret\"}}"
        );
        patch_report(&out, |_| original.replacen(anchor, &step, 1));
        for extra in [&["--dry-run"][..], &[][..]] {
            let published = Command::new(env!("CARGO_BIN_EXE_kitline"))
                .env_remove("KITLINE_REPORT_LOGS_REPO")
                .args(["report", "publish"])
                .arg(&out)
                .args(["--repo", "HaoZeke/demo", "--request"])
                .arg(&req)
                .args([
                    "--logs-repo",
                    "HaoZeke/agent-ci-logs",
                    "--status",
                    "--gh-bin",
                ])
                .arg(&stub)
                .args(extra)
                .output()
                .unwrap();
            assert_code(&published, 2, log);
            assert!(published.stdout.is_empty(), "{log} wrote stdout");
            let err = String::from_utf8_lossy(&published.stderr);
            assert!(!err.contains("OUTSIDE_FILE_MARKER"), "{log}: {err}");
            assert!(!called.exists(), "gh was called for skipped log {log}");
        }
    }
}
