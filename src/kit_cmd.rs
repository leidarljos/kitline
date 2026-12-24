//! Build, verify, and freeze Git kits from the CLI.

use clap::{Parser, Subcommand};
use kitline_core::wire::{encode_kit_summary, WireKitSummary};
use kitline_core::{
    default_deedar_store, kit_check, kit_diff, kit_freeze, kit_make, kit_pack, kit_provenance,
    kit_verify_made, DeedId,
};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "kitline kit", about = "Build or verify a Git kit directory")]
struct KitCli {
    #[command(subcommand)]
    cmd: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Check a series and its change IDs without writing a kit or a deed.
    Preflight {
        /// Commit range BASE..TIP.
        range: String,
        /// Repository containing the range.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
    },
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
        /// Deedar store directory (defaults to $DEEDAR_URL, $DEEDAR_STORE, or ~/.local/share/deedar/store).
        #[arg(long)]
        store: Option<PathBuf>,
        /// Write the kit files without opening or writing a deedar store.
        #[arg(long, conflicts_with = "store")]
        no_deed: bool,
        /// Previous kit deed this series supersedes.
        #[arg(long)]
        supersedes: Option<String>,
        /// Emit the kit summary as a Cap'n Proto KitSummary message on stdout.
        #[arg(long)]
        capnp: bool,
    },
    /// Verify SHA256SUMS, kit.bundle, series.mbox, git am, and revision against a repo.
    Verify {
        /// Kit directory holding manifest.toml, SHA256SUMS, kit.bundle, and series.mbox.
        kit_dir: PathBuf,
        /// Repository holding the base prerequisite commit. Defaults to current directory.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Deedar store directory (defaults to $DEEDAR_URL, $DEEDAR_STORE, or ~/.local/share/deedar/store).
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
        /// Emit the kit summary as a Cap'n Proto KitSummary message on stdout.
        #[arg(long)]
        capnp: bool,
    },
    /// Semantically diff two kits by Kitline-Change trailer and canonical git patch-id.
    Diff {
        /// First (older/baseline) kit directory.
        kit_a: PathBuf,
        /// Second (newer/updated) kit directory.
        kit_b: PathBuf,
        /// Emit machine-readable JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Emit an in-toto Statement v1 + SLSA Provenance v1 JSON attestation for a kit.
    Provenance {
        /// Kit directory holding manifest.toml, SHA256SUMS, kit.bundle, and series.mbox.
        kit_dir: PathBuf,
        /// Builder URI recorded in runDetails.builder.id.
        #[arg(long, default_value = "https://kitline.leidarljos.dev/builder/v1")]
        builder: String,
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

fn env_store_path(var: &str) -> Result<Option<PathBuf>, String> {
    let Some(raw) = std::env::var_os(var).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let s = raw.to_str().ok_or_else(|| format!("{var} is not utf-8"))?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let path = trimmed.strip_prefix("file://").unwrap_or(trimmed);
    Ok(Some(PathBuf::from(path)))
}

fn default_store() -> Result<PathBuf, String> {
    if let Some(path) = env_store_path("DEEDAR_URL")? {
        return Ok(path);
    }
    if let Some(path) = env_store_path("DEEDAR_STORE")? {
        return Ok(path);
    }
    if let Some(path) = default_deedar_store() {
        return Ok(path);
    }
    Err("set --store, DEEDAR_URL, DEEDAR_STORE, or HOME, or pass --no-deed".into())
}

fn parse_supersedes(raw: Option<&str>) -> Result<Option<DeedId>, String> {
    match raw {
        Some(text) => DeedId::parse(text)
            .map(Some)
            .map_err(|e| format!("supersedes: {e}")),
        None => Ok(None),
    }
}

fn emit_summary(
    deed: &DeedId,
    base: &str,
    tip: &str,
    rev: &str,
    stored: bool,
    dir: &Path,
    capnp_out: bool,
) -> Result<(), String> {
    if capnp_out {
        let payload = encode_kit_summary(&WireKitSummary {
            deed: deed.to_string(),
            base: base.to_string(),
            tip: tip.to_string(),
            rev: rev.to_string(),
            stored,
            dir: dir.display().to_string(),
        });
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(&payload)
            .map_err(|e| format!("stdout: {e}"))?;
        return Ok(());
    }
    println!("deed {deed}");
    println!("base {base}");
    println!("tip  {tip}");
    println!("rev  {rev}");
    println!("stored {}", if stored { "yes" } else { "no" });
    println!("dir  {}", dir.display());
    Ok(())
}

fn dispatch(cmd: Action) -> Result<(), String> {
    match cmd {
        Action::Preflight { range, repo } => {
            let (series, tip) =
                kitline_core::kit_preflight(&repo, &range).map_err(|e| e.to_string())?;
            println!("base {}", series.base.as_str());
            println!("tip  {}", tip.as_str());
            println!("rev  {}", series.rev);
            Ok(())
        }
        Action::Make {
            range,
            out,
            repo,
            store,
            no_deed,
            supersedes,
            capnp,
        } => {
            let sup = parse_supersedes(supersedes.as_deref())?;
            if no_deed {
                if sup.is_some() {
                    return Err("--supersedes requires a deedar store (omit --no-deed)".into());
                }
                let made = kit_pack(&repo, &range, &out).map_err(|e| e.to_string())?;
                emit_summary(
                    &made.deed_id,
                    made.revision.base.as_str(),
                    made.tip.as_str(),
                    &made.revision.rev.to_string(),
                    false,
                    &out,
                    capnp,
                )?;
            } else {
                let store_path = match store {
                    Some(p) => p,
                    None => default_store()?,
                };
                let made = kit_make(&repo, &range, &out, &store_path, sup.as_ref())
                    .map_err(|e| e.to_string())?;
                emit_summary(
                    &made.deed_id,
                    made.revision.base.as_str(),
                    made.tip.as_str(),
                    &made.revision.rev.to_string(),
                    true,
                    &out,
                    capnp,
                )?;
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
            capnp,
        } => {
            if no_deed {
                let made = kit_check(&repo, &kit_dir).map_err(|e| e.to_string())?;
                emit_summary(
                    &made.deed_id,
                    made.revision.base.as_str(),
                    made.tip.as_str(),
                    &made.revision.rev.to_string(),
                    false,
                    &kit_dir,
                    capnp,
                )?;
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
                emit_summary(
                    &made.deed_id,
                    made.revision.base.as_str(),
                    made.tip.as_str(),
                    &made.revision.rev.to_string(),
                    true,
                    &kit_dir,
                    capnp,
                )?;
            } else {
                let made =
                    kit_verify_made(&repo, &kit_dir, &store_path).map_err(|e| e.to_string())?;
                emit_summary(
                    &made.deed_id,
                    made.revision.base.as_str(),
                    made.tip.as_str(),
                    &made.revision.rev.to_string(),
                    true,
                    &kit_dir,
                    capnp,
                )?;
            }
            Ok(())
        }
        Action::Diff { kit_a, kit_b, json } => {
            let report = kit_diff(&kit_a, &kit_b).map_err(|e| e.to_string())?;
            if json {
                print!("{}", report.render_json());
            } else {
                print!("{}", report.render_text());
            }
            Ok(())
        }
        Action::Provenance { kit_dir, builder } => {
            let doc = kit_provenance(&kit_dir, &builder).map_err(|e| e.to_string())?;
            print!("{doc}");
            Ok(())
        }
    }
}
