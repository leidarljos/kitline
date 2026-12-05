//! Build, verify, and freeze Git kits from the CLI.

use clap::{Parser, Subcommand};
use kitline_core::{kit_check, kit_freeze, kit_make, kit_pack, kit_verify, DeedId};
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "kitline kit", about = "Build or verify a Git kit directory")]
struct KitCli {
    #[command(subcommand)]
    cmd: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Pack BASE..TIP into a kit directory (bundle, mbox, manifest, sums).
    Make {
        /// Commit range BASE..TIP; every commit in the range must carry Kitline-Change.
        range: String,
        /// Output directory for kit.bundle, series.mbox, manifest.toml, MSG.txt, SHA256SUMS.
        #[arg(long)]
        out: PathBuf,
        /// Repository path. Defaults to the current directory.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Deedar store directory (defaults to $DEEDAR_STORE or ~/.local/share/deedar).
        #[arg(long)]
        store: Option<PathBuf>,
        /// Write the kit files without opening or writing a deedar store.
        #[arg(long, conflicts_with = "store")]
        no_deed: bool,
        /// Previous kit deed this series supersedes.
        #[arg(long)]
        supersedes: Option<String>,
    },
    /// Verify SHA256SUMS, kit.bundle, series.mbox, git am, and revision against a repo.
    Verify {
        /// Kit directory holding manifest.toml, SHA256SUMS, kit.bundle, and series.mbox.
        kit_dir: PathBuf,
        /// Repository holding the base prerequisite commit. Defaults to current directory.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Deedar store directory (defaults to $DEEDAR_STORE or ~/.local/share/deedar).
        #[arg(long)]
        store: Option<PathBuf>,
        /// Verify Git and checksums only, without checking a deedar store.
        #[arg(long, conflicts_with_all = ["store", "freeze"])]
        no_deed: bool,
        /// Freeze a received no-deed kit into the deedar store after Git verification.
        #[arg(long)]
        freeze: bool,
        /// Previous kit deed this frozen series supersedes (with --freeze).
        #[arg(long, requires = "freeze")]
        supersedes: Option<String>,
    },
}

pub fn run_kit() -> i32 {
    let mut argv = vec!["kitline kit".to_string()];
    for arg in std::env::args_os().skip(2) {
        match arg.to_str() {
            Some(s) => argv.push(s.to_string()),
            None => {
                eprintln!("kit: argument is not utf-8");
                return 1;
            }
        }
    }
    let cli = KitCli::parse_from(argv);
    match dispatch(cli.cmd) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("kit: {err}");
            1
        }
    }
}

fn default_store() -> Result<PathBuf, String> {
    if let Some(raw) = std::env::var_os("DEEDAR_STORE").filter(|s| !s.is_empty()) {
        let s = raw
            .to_str()
            .ok_or_else(|| "DEEDAR_STORE is not utf-8".to_string())?;
        let path = s.strip_prefix("file://").unwrap_or(s);
        return Ok(PathBuf::from(path));
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(xdg).join("deedar"));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(home).join(".local/share/deedar"));
    }
    Err("set --store, DEEDAR_STORE, or HOME, or pass --no-deed".into())
}

fn parse_supersedes(raw: Option<&str>) -> Result<Option<DeedId>, String> {
    match raw {
        Some(text) => DeedId::parse(text)
            .map(Some)
            .map_err(|e| format!("supersedes: {e}")),
        None => Ok(None),
    }
}

fn print_summary(deed: &DeedId, base: &str, tip: &str, rev: &str, stored: bool, dir: &Path) {
    println!("deed {deed}");
    println!("base {base}");
    println!("tip  {tip}");
    println!("rev  {rev}");
    println!("stored {}", if stored { "yes" } else { "no" });
    println!("dir  {}", dir.display());
}

fn dispatch(cmd: Action) -> Result<(), String> {
    match cmd {
        Action::Make {
            range,
            out,
            repo,
            store,
            no_deed,
            supersedes,
        } => {
            let sup = parse_supersedes(supersedes.as_deref())?;
            if no_deed {
                if sup.is_some() {
                    return Err("--supersedes requires a deedar store (omit --no-deed)".into());
                }
                let made = kit_pack(&repo, &range, &out).map_err(|e| e.to_string())?;
                print_summary(
                    &made.deed_id,
                    made.revision.base.as_str(),
                    made.tip.as_str(),
                    &made.revision.rev.to_string(),
                    false,
                    &out,
                );
            } else {
                let store_path = match store {
                    Some(p) => p,
                    None => default_store()?,
                };
                let made = kit_make(&repo, &range, &out, &store_path, sup.as_ref())
                    .map_err(|e| e.to_string())?;
                print_summary(
                    &made.deed_id,
                    made.revision.base.as_str(),
                    made.tip.as_str(),
                    &made.revision.rev.to_string(),
                    true,
                    &out,
                );
            }
            Ok(())
        }
        Action::Verify {
            kit_dir,
            repo,
            store,
            no_deed,
            freeze,
            supersedes,
        } => {
            if no_deed {
                let made = kit_check(&repo, &kit_dir).map_err(|e| e.to_string())?;
                print_summary(
                    &made.deed_id,
                    made.revision.base.as_str(),
                    made.tip.as_str(),
                    &made.revision.rev.to_string(),
                    false,
                    &kit_dir,
                );
                return Ok(());
            }
            let store_path = match store {
                Some(p) => p,
                None => default_store()?,
            };
            if freeze {
                let sup = parse_supersedes(supersedes.as_deref())?;
                let made = kit_freeze(&repo, &kit_dir, &store_path, sup.as_ref())
                    .map_err(|e| e.to_string())?;
                print_summary(
                    &made.deed_id,
                    made.revision.base.as_str(),
                    made.tip.as_str(),
                    &made.revision.rev.to_string(),
                    true,
                    &kit_dir,
                );
            } else {
                let checked =
                    kit_verify(&repo, &kit_dir, &store_path).map_err(|e| e.to_string())?;
                let made = kit_check(&repo, &kit_dir).map_err(|e| e.to_string())?;
                print_summary(
                    &made.deed_id,
                    checked.base.as_str(),
                    made.tip.as_str(),
                    &checked.rev.to_string(),
                    true,
                    &kit_dir,
                );
            }
            Ok(())
        }
    }
}
