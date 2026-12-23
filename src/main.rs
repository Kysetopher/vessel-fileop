//! The `fileop` command: the same actions as the library, for agents, scripts and Browse. `--json` prints the
//! result (and, with `--progress`, one progress line per step) as JSON lines on stdout.

use clap::{Parser, Subcommand};
use fileop::journal::OpState;
use fileop::{fsops, Report};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(name = "fileop", version, about = "File operations with undo, one shared history (docs/fileop.md)")]
struct Cli {
    /// Who is acting: browse, claude, agent:local, shell… (default: $FILEOP_BY, else "shell")
    #[arg(long, global = true)]
    by: Option<String>,
    /// Print results as JSON
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Copy files or folders: SRC… DEST (into DEST when it's a folder or there are several sources). Never overwrites.
    Copy {
        /// SRC… DEST, or nothing with --pairs
        #[arg(num_args = 0..)]
        paths: Vec<PathBuf>,
        /// Read [[from, to], …] (JSON) from stdin: one action, each item to its own path
        #[arg(long)]
        pairs: bool,
        /// Print progress as JSON lines (with --json)
        #[arg(long)]
        progress: bool,
    },
    /// Move files or folders: SRC… DEST (works across drives). Never overwrites.
    Move {
        #[arg(num_args = 0..)]
        paths: Vec<PathBuf>,
        #[arg(long)]
        pairs: bool,
        #[arg(long)]
        progress: bool,
    },
    /// Rename PATH to NEW (a name in the same folder, or a path); --pairs renames many as one action.
    Rename {
        path: Option<PathBuf>,
        new: Option<String>,
        /// Read [[from, to], …] (JSON) from stdin
        #[arg(long)]
        pairs: bool,
    },
    /// Move files or folders to the system trash (the drive's own trash on other drives).
    Trash {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Put trash items back where they were (ids from `fileop trash-list`).
    Restore {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// Remove trash items for good (all, or the given ids). The one permanent action: needs --yes.
    Empty {
        ids: Vec<String>,
        #[arg(long)]
        yes: bool,
    },
    /// List what's in the trash (every drive's).
    TrashList,
    /// Undo an action: by id, else the last one by --of WHO (anyone's when not given).
    Undo {
        id: Option<String>,
        /// Only consider actions by this actor
        #[arg(long)]
        of: Option<String>,
    },
    /// Redo the last undone action (by id, or of --of WHO).
    Redo {
        id: Option<String>,
        #[arg(long)]
        of: Option<String>,
    },
    /// The history, newest first.
    History {
        /// Only actions by this actor
        #[arg(long)]
        of: Option<String>,
        /// How many (default 20; 0 = all)
        #[arg(short = 'n', default_value_t = 20)]
        n: usize,
    },
}

/// Set by SIGTERM / SIGINT: a running copy stops at the next block and removes its half-made item (Browse's Cancel).
static CANCEL: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    CANCEL.store(true, Ordering::SeqCst);
}

fn progress_printer(on: bool) -> impl FnMut(u64, u64, &std::path::Path) -> bool {
    let mut last = Instant::now() - Duration::from_secs(1);
    move |done, total, file| {
        if CANCEL.load(Ordering::SeqCst) {
            return false;
        }
        // at most ~10 lines a second, plus the last one
        if on && (last.elapsed() >= Duration::from_millis(100) || done == total) {
            last = Instant::now();
            println!("{}", serde_json::json!({ "progress": { "done": done, "total": total, "file": file } }));
        }
        true
    }
}

/// The (from, to) pairs: from stdin with --pairs, else SRC… DEST.
fn pairs_of(paths: Vec<PathBuf>, from_stdin: bool) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    if from_stdin {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text).map_err(|e| format!("can't read the pairs: {e}"))?;
        let v: Vec<(PathBuf, PathBuf)> = serde_json::from_str(&text).map_err(|e| format!("--pairs wants [[from, to], …]: {e}"))?;
        if v.is_empty() {
            return Err("no pairs given".into());
        }
        return Ok(v);
    }
    if paths.len() < 2 {
        return Err("give SRC… DEST (or --pairs on stdin)".into());
    }
    let mut p = paths;
    let dest = p.pop().unwrap();
    fileop::targets(&p, &dest)
}

fn line(o: &OpState) -> String {
    let first = o.items.first().map(|i| i.to.as_deref().unwrap_or(&i.from)).unwrap_or("");
    let more = if o.items.len() > 1 { format!(" (+{} more)", o.items.len() - 1) } else { String::new() };
    format!("{}  {:<13} {:<12} {:<26} {first}{more}", o.id, o.status(), o.by, o.op.verb())
}

fn main() {
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
    let cli = Cli::parse();
    let by = cli.by.clone().or_else(|| std::env::var("FILEOP_BY").ok()).unwrap_or_else(|| "shell".into());
    let json = cli.json;
    let out: Result<Report, String> = match cli.cmd {
        Cmd::Copy { paths, pairs, progress } => pairs_of(paths, pairs)
            .and_then(|p| fileop::copy_pairs(&by, &p, &mut progress_printer(json && progress))),
        Cmd::Move { paths, pairs, progress } => pairs_of(paths, pairs)
            .and_then(|p| fileop::move_pairs(&by, fileop::journal::Kind::Move, &p, &mut progress_printer(json && progress))),
        Cmd::Rename { path, new, pairs } => match (pairs, path, new) {
            (true, _, _) => pairs_of(vec![], true).and_then(|p| {
                fileop::move_pairs(&by, fileop::journal::Kind::Rename, &p, &mut |_, _, _| true)
            }),
            (false, Some(path), Some(new)) => fileop::rename(&by, &path, &new),
            _ => Err("give PATH NEW (or --pairs on stdin)".into()),
        },
        Cmd::Trash { paths } => fileop::trash(&by, &paths),
        Cmd::Restore { ids } => fileop::restore(&by, &ids),
        Cmd::Empty { ids, yes } => {
            if !yes {
                eprintln!("fileop: emptying the trash is permanent; run again with --yes");
                std::process::exit(2);
            }
            fileop::empty(&by, &ids)
        }
        Cmd::TrashList => {
            match fsops::trash_items() {
                Ok(items) => {
                    let rows: Vec<_> = items
                        .iter()
                        .map(|i| {
                            // a file's size in bytes; a folder: is_dir and its entry count
                            let size = trash::os_limited::metadata(i).ok().map(|m| m.size);
                            serde_json::json!({
                                "id": i.id.to_string_lossy(),
                                "name": i.name.to_string_lossy(),
                                "original_path": i.original_path(),
                                "deleted": i.time_deleted,
                                "is_dir": size.is_some_and(|s| s.entries().is_some()),
                                "size": size.and_then(|s| s.size()).unwrap_or(0),
                            })
                        })
                        .collect();
                    if json {
                        println!("{}", serde_json::to_string(&rows).unwrap());
                    } else {
                        for r in &rows {
                            println!("{}  {}", r["original_path"].as_str().unwrap_or(""), r["id"].as_str().unwrap_or(""));
                        }
                    }
                    return;
                }
                Err(e) => Err(e),
            }
        }
        Cmd::Undo { id, of } => fileop::undo(&by, id.as_deref(), of.as_deref()),
        Cmd::Redo { id, of } => fileop::redo(&by, id.as_deref(), of.as_deref()),
        Cmd::History { of, n } => match fileop::history(of.as_deref()) {
            Ok(ops) => {
                let take = if n == 0 { ops.len() } else { n };
                let newest: Vec<_> = ops.into_iter().rev().take(take).collect();
                if json {
                    println!("{}", serde_json::to_string(&newest).unwrap());
                } else {
                    for o in &newest {
                        println!("{}", line(o));
                    }
                }
                return;
            }
            Err(e) => Err(e),
        },
    };
    match out {
        Ok(r) => {
            if json {
                println!("{}", serde_json::json!({ "result": r }));
            } else {
                println!("{}  ({})", r.summary, r.event.id());
                for e in &r.errors {
                    eprintln!("  not done: {e}");
                }
            }
            if !r.errors.is_empty() {
                std::process::exit(1);
            }
        }
        Err(e) => {
            if json {
                println!("{}", serde_json::json!({ "error": e }));
            } else {
                eprintln!("fileop: {e}");
            }
            std::process::exit(1);
        }
    }
}
