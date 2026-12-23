//! The shared history: one JSON object per line, append-only, at `$FILEOP_JOURNAL` or
//! `$XDG_STATE_HOME/fileop/journal.jsonl` (`~/.local/state/fileop/journal.jsonl`). Every program that changes files
//! through fileop (Browse, agents, the shell) writes here, so any of them can see and undo the others' actions.
//!
//! An `op` event records an action and its items; `undo` / `redo` events record taking it back or doing it again,
//! item by item (a partial undo is possible: an item whose way back is blocked stays done). The current state of
//! every item is the replay of the events. Writers hold an exclusive lock on the file while they read and append.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Copy,
    Move,
    Rename,
    Trash,
    Restore,
    Empty,
}

impl Kind {
    pub fn verb(self) -> &'static str {
        match self {
            Kind::Copy => "copied",
            Kind::Move => "moved",
            Kind::Rename => "renamed",
            Kind::Trash => "moved to trash",
            Kind::Restore => "restored from trash",
            Kind::Empty => "emptied from trash (permanent)",
        }
    }
}

/// One file or folder an action touched. `from` → `to` for copy / move / rename; `from` (the original path) and
/// `trash` (the trash item's id) for trash / restore / empty.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Item {
    pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trash: Option<String>,
}

/// What an undo / redo did to one item: its index in the op, and the trash id it now has if it went to the trash
/// (undoing a copy trashes the copy; redoing a trash trashes the file again).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Change {
    pub item: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Event {
    Op { id: String, at: String, by: String, op: Kind, items: Vec<Item> },
    Undo { id: String, at: String, by: String, target: String, changes: Vec<Change>, #[serde(default, skip_serializing_if = "Vec::is_empty")] errors: Vec<String> },
    Redo { id: String, at: String, by: String, target: String, changes: Vec<Change>, #[serde(default, skip_serializing_if = "Vec::is_empty")] errors: Vec<String> },
}

impl Event {
    pub fn id(&self) -> &str {
        match self {
            Event::Op { id, .. } | Event::Undo { id, .. } | Event::Redo { id, .. } => id,
        }
    }
}

/// An item's state now: done (as the op left it) or undone, and the trash id that brings it back.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ItemState {
    pub done: bool,
    pub trash: Option<String>,
}

/// An op with the current state of its items.
#[derive(Debug, Clone, Serialize)]
pub struct OpState {
    pub id: String,
    pub at: String,
    pub by: String,
    pub op: Kind,
    pub items: Vec<Item>,
    pub states: Vec<ItemState>,
    /// When the op, or its last undo / redo, happened (its place in "the last thing").
    pub last_at: String,
    /// The id of the event that last changed it (an undo or redo), if any.
    pub last_event: Option<String>,
    pub last_was_undo: bool,
}

impl OpState {
    pub fn all_done(&self) -> bool {
        self.states.iter().all(|s| s.done)
    }
    pub fn any_done(&self) -> bool {
        self.states.iter().any(|s| s.done)
    }
    pub fn any_undone(&self) -> bool {
        self.states.iter().any(|s| !s.done)
    }
    /// "done", "undone" or "partly undone".
    pub fn status(&self) -> &'static str {
        if self.all_done() {
            "done"
        } else if !self.any_done() {
            "undone"
        } else {
            "partly undone"
        }
    }
    pub fn undoable(&self) -> bool {
        self.op != Kind::Empty && self.any_done()
    }
}

pub fn path() -> PathBuf {
    if let Some(p) = std::env::var_os("FILEOP_JOURNAL") {
        return PathBuf::from(p);
    }
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    state.join("fileop/journal.jsonl")
}

/// The journal, locked for as long as this value lives: read it, act, append, drop.
pub struct Journal {
    file: File,
    path: PathBuf,
}

impl Journal {
    pub fn open() -> Result<Journal, String> {
        let path = path();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("can't open {}: {e}", path.display()))?;
        // an exclusive lock: two programs acting at once take turns
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!("can't lock {}", path.display()));
        }
        Ok(Journal { file, path })
    }

    pub fn events(&self) -> Result<Vec<Event>, String> {
        let f = File::open(&self.path).map_err(|e| format!("can't read {}: {e}", self.path.display()))?;
        let mut out = Vec::new();
        for (n, line) in BufReader::new(f).lines().enumerate() {
            let line = line.map_err(|e| format!("can't read {}: {e}", self.path.display()))?;
            if line.trim().is_empty() {
                continue;
            }
            // a damaged line (a crash mid-write) is skipped, not fatal: the rest of the history still counts
            match serde_json::from_str::<Event>(&line) {
                Ok(e) => out.push(e),
                Err(e) => eprintln!("fileop: skipping line {} of the history: {e}", n + 1),
            }
        }
        Ok(out)
    }

    pub fn append(&mut self, event: &Event) -> Result<(), String> {
        let mut line = serde_json::to_string(event).map_err(|e| e.to_string())?;
        line.push('\n');
        self.file
            .write_all(line.as_bytes())
            .and_then(|_| self.file.sync_data())
            .map_err(|e| format!("can't write {}: {e}", self.path.display()))
    }
}

/// Replay the events into each op's current state, oldest first.
pub fn replay(events: &[Event]) -> Vec<OpState> {
    let mut ops: Vec<OpState> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for e in events {
        match e {
            Event::Op { id, at, by, op, items } => {
                index.insert(id.clone(), ops.len());
                ops.push(OpState {
                    id: id.clone(),
                    at: at.clone(),
                    by: by.clone(),
                    op: *op,
                    states: items.iter().map(|i| ItemState { done: true, trash: i.trash.clone() }).collect(),
                    items: items.clone(),
                    last_at: at.clone(),
                    last_event: None,
                    last_was_undo: false,
                });
            }
            Event::Undo { id, at, target, changes, .. } | Event::Redo { id, at, target, changes, .. } => {
                let undo = matches!(e, Event::Undo { .. });
                let Some(&i) = index.get(target) else { continue };
                let op = &mut ops[i];
                for c in changes {
                    if let Some(s) = op.states.get_mut(c.item) {
                        s.done = !undo;
                        // the trash id that brings this item back now (or clears once restored)
                        s.trash = c.trash.clone();
                    }
                }
                op.last_at = at.clone();
                op.last_event = Some(id.clone());
                op.last_was_undo = undo;
            }
        }
    }
    ops
}

/// A new event id: time plus a few random-ish hex digits, sortable and unique enough for one user.
pub fn new_id() -> String {
    let now = chrono::Local::now();
    let nanos = now.timestamp_subsec_nanos() as u64;
    let salt = (nanos ^ (std::process::id() as u64).rotate_left(17)) & 0xffff;
    format!("{}-{:04x}", now.format("%Y%m%d-%H%M%S"), salt)
}

pub fn now() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}
