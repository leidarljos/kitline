//! How kitline runs git: one place for the environment every call gets.
//!
//! Hermetic (the default) replaces the global and system config with
//! `/dev/null`, so an operator's aliases, signing, `url.*.insteadOf`,
//! `trailer.*` commands or diff settings cannot change what kitline reads or
//! the change id it stamps.
//!
//! Some hosts forbid replacing the config: a guard in front of `git` refuses
//! `GIT_CONFIG_GLOBAL`, because a replacement file could drop the shared
//! hooks path. Kitline then uses the operator's own config, which is theirs
//! to trust, and pins with `-c` the settings that change output it parses.
//! It never moves `HOME` or `XDG_CONFIG_HOME` to dodge such a guard.
//!
//! Both modes drop every inherited `GIT_*` variable first: an inherited
//! `GIT_DIR` beats `-C`, and `GIT_CONFIG_COUNT` can install a command.
//!
//! `KITLINE_GIT_CONFIG=hermetic` or `operator` chooses the mode. Unset, the
//! first Git call checks whether the replacement hides file-based configuration.
//! Other values of the mode variable also select automatic detection.

use std::ffi::OsString;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// The environment variable that forces a mode.
pub const MODE_ENV: &str = "KITLINE_GIT_CONFIG";

/// Optional environment variable overriding the `git` executable path.
pub const GIT_ENV: &str = "KITLINE_GIT";

/// Resolve the `git` executable to invoke (`KITLINE_GIT` when non-empty, else `"git"`).
pub fn git_program() -> OsString {
    match std::env::var_os(GIT_ENV) {
        Some(path) if !path.is_empty() => path,
        _ => OsString::from("git"),
    }
}

/// Build a configured `Command` targeting [`git_program`].
pub fn command() -> Command {
    let mut cmd = Command::new(git_program());
    configure(&mut cmd);
    cmd
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Global and system config replaced by `/dev/null`.
    Hermetic,
    /// The operator's config, with output-affecting keys pinned.
    Operator,
}

/// Settings for machine-readable output when Git reads operator configuration.
const PINNED: &[&str] = &[
    "color.ui=false",
    "core.quotePath=true",
    "core.pager=cat",
    "log.showSignature=false",
    "log.decorate=false",
    "diff.noprefix=false",
    "diff.mnemonicPrefix=false",
    "diff.relative=false",
    "diff.algorithm=myers",
    "diff.renames=false",
];
// Signing keys are left alone: kitline never creates a commit or a tag, and
// a guard may read a signing override as skipping a safety check.

fn parse_mode(value: &str) -> Option<Mode> {
    match value.trim() {
        "hermetic" => Some(Mode::Hermetic),
        "operator" => Some(Mode::Operator),
        _ => None,
    }
}

fn apply_mode(cmd: &mut Command, mode: Mode) {
    apply_mode_with_keys(cmd, mode, std::env::vars_os().map(|(key, _)| key));
}

fn apply_mode_with_keys(cmd: &mut Command, mode: Mode, keys: impl IntoIterator<Item = OsString>) {
    for key in keys {
        if key.to_str().is_some_and(|name| name.starts_with("GIT_")) {
            cmd.env_remove(key);
        }
    }
    cmd.env("GIT_ATTR_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env("GIT_PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0");
    match mode {
        Mode::Hermetic => {
            cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
                // GIT_CONFIG_NOSYSTEM keeps the system config out; a GIT_CONFIG_SYSTEM
                // path is refused by git wrappers that keep a hooks path there.
                .env("GIT_CONFIG_NOSYSTEM", "1");
        }
        Mode::Operator => {
            for pin in PINNED {
                cmd.arg("-c").arg(pin);
            }
        }
    }
}

/// With no repository and no configuration files in effect, Git reports no keys.
fn operator_config_needed() -> bool {
    let program = git_program();
    let mut probe = Command::new(&program);
    apply_mode(&mut probe, Mode::Hermetic);
    let result = probe
        .current_dir("/")
        .args(["config", "--name-only", "--list"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match result {
        Ok(output) if output.status.success() && output.stdout.is_empty() => return false,
        Err(_) => return false,
        _ => {}
    }
    let mut ordinary = Command::new(&program);
    apply_mode(&mut ordinary, Mode::Operator);
    ordinary
        .current_dir("/")
        .arg("version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The mode for this process, decided once.
pub fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        if let Some(forced) = std::env::var(MODE_ENV).ok().as_deref().and_then(parse_mode) {
            return forced;
        }
        if operator_config_needed() {
            eprintln!(
                "kitline: could not establish an empty Git configuration; using the operator's config with output settings pinned ({MODE_ENV}=operator)"
            );
            Mode::Operator
        } else {
            Mode::Hermetic
        }
    })
}

/// Configure a fresh `Command::new("git")` before any other argument.
pub fn configure(cmd: &mut Command) {
    apply_mode(cmd, mode());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envs(cmd: &Command) -> Vec<(String, Option<String>)> {
        cmd.get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect()
    }

    #[test]
    fn modes_parse_and_reject_anything_else() {
        assert_eq!(parse_mode("hermetic"), Some(Mode::Hermetic));
        assert_eq!(parse_mode(" operator "), Some(Mode::Operator));
        assert_eq!(parse_mode("off"), None);
    }

    #[test]
    fn hermetic_replaces_config_and_adds_no_pins() {
        let mut cmd = Command::new("git");
        apply_mode(&mut cmd, Mode::Hermetic);
        let env = envs(&cmd);
        assert!(env.contains(&("GIT_CONFIG_GLOBAL".into(), Some("/dev/null".into()))));
        assert!(env.contains(&("GIT_CONFIG_NOSYSTEM".into(), Some("1".into()))));
        assert!(!env
            .iter()
            .any(|(k, v)| k == "GIT_CONFIG_SYSTEM" && v.is_some()));
        assert_eq!(cmd.get_args().count(), 0);
    }

    #[test]
    fn operator_never_replaces_config_and_pins_output_settings() {
        let mut cmd = Command::new("git");
        apply_mode(&mut cmd, Mode::Operator);
        let env = envs(&cmd);
        for name in [
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_SYSTEM",
            "GIT_CONFIG",
            "HOME",
            "XDG_CONFIG_HOME",
        ] {
            assert!(
                !env.iter().any(|(k, v)| k == name && v.is_some()),
                "{name} must not be set in operator mode"
            );
        }
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args.len(), PINNED.len() * 2);
        assert!(args.windows(2).any(|w| w == ["-c", "core.quotePath=true"]));
        assert!(!args.iter().any(|v| v.starts_with("core.fsmonitor=")));
        assert!(
            !args
                .iter()
                .any(|v| v.to_ascii_lowercase().contains("hookspath")),
            "operator mode must not override core.hooksPath"
        );
    }

    #[test]
    fn both_modes_drop_inherited_git_variables() {
        for mode in [Mode::Hermetic, Mode::Operator] {
            let mut cmd = Command::new("git");
            apply_mode_with_keys(&mut cmd, mode, [OsString::from("GIT_DIR")]);
            assert!(envs(&cmd).contains(&("GIT_DIR".into(), None)), "{mode:?}");
        }
    }

    #[test]
    fn kitline_git_selects_the_program() {
        let prior = std::env::var_os(GIT_ENV);
        // SAFETY: this test is the only writer of KITLINE_GIT here, and it
        // restores the previous value before returning. The override is a
        // real git binary, so a concurrent mode probe still succeeds.
        unsafe {
            std::env::set_var(GIT_ENV, "/usr/bin/git");
        }
        assert_eq!(git_program(), OsString::from("/usr/bin/git"));
        assert_eq!(
            command().get_program(),
            std::ffi::OsStr::new("/usr/bin/git")
        );
        unsafe {
            std::env::set_var(GIT_ENV, "");
        }
        assert_eq!(git_program(), OsString::from("git"));
        unsafe {
            match &prior {
                Some(value) => std::env::set_var(GIT_ENV, value),
                None => std::env::remove_var(GIT_ENV),
            }
        }
    }
}
