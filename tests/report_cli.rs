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
        "--repo",
        "HaoZeke/demo",
    ])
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
    let ran = Command::new("sh")
        .arg(req_dir.join("ci-run.sh"))
        .arg(&out)
        .output()
        .unwrap();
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
    let ran = Command::new("sh")
        .arg(req.join("ci-run.sh"))
        .arg(&out)
        .output()
        .unwrap();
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
    let ran = Command::new("sh")
        .arg(win_req.join("ci-run.sh"))
        .arg(&win_out)
        .output()
        .unwrap();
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
fn publish_gist_does_not_call_gh_when_also_tree_differs() {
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
        "--gist",
        "--status",
        "--also",
        &other,
        "--gh-bin",
        stub.to_str().unwrap(),
    ]);
    assert_code(&published, 2, "gist also mismatch");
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
    let ran = Command::new("sh")
        .arg(crlf_req.join("ci-run.sh"))
        .arg(&crlf_out)
        .output()
        .unwrap();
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
        "--gist",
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

    let gist_secret = "ghp_COMMENTPATH12345678";
    let (_grepo, greq, gout, _gsha, _gtree) = good_report(scratch.path(), gist_secret);
    let gist = kitline(&[
        "report",
        "publish",
        gout.to_str().unwrap(),
        "--repo",
        "owner/demo",
        "--request",
        greq.to_str().unwrap(),
        "--gist",
        "--status",
        "--comment",
        "--comment-on",
        "always",
        "--gh-bin",
        stub.to_str().unwrap(),
    ]);
    assert_code(&gist, 6, "comment link");
    assert!(
        !capture.exists(),
        "gist was posted for a token comment link"
    );
    assert_secret_hidden(&gist, gist_secret, "comment link");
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
fn multibyte_sha_does_not_panic_in_verify_comment_or_gist() {
    let scratch = Scratch::new();
    let dir = scratch.path().join("multibyte");
    write_skip_report(&dir, "aaaaaaaaaaaé0123456789");
    let verify = kitline(&["report", "verify", dir.to_str().unwrap()]);
    assert_code(&verify, 2, "verify multibyte sha");
    let verify_err = String::from_utf8_lossy(&verify.stderr);
    assert!(!verify_err.contains("panicked"), "{verify_err}");
    assert!(verify.stdout.is_empty(), "verify printed a summary");

    let flag_sets: [&[&str]; 2] = [
        &["--comment", "--comment-on", "always"],
        &["--gist", "--status"],
    ];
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
