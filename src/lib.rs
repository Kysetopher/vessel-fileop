//! fileop: file operations with undo for the whole system (docs/fileop.md in ~/system).
//!
//! Every action goes into one shared history (`journal`), with who did it. Delete always means the system trash;
//! no undo destroys data (undoing a copy moves the copy to the trash); a multi-file action is one entry.

pub mod fsops;
pub mod journal;

use journal::{Change, Event, Item, Journal, Kind, OpState};
use serde::Serialize;
use std::path::{Path, PathBuf};

/// What an action did, for the caller (and `--json`).
#[derive(Debug, Serialize)]
pub struct Report {
    /// One line for a person: "Moved 3 items to trash".
    pub summary: String,
    /// The history entry this action wrote.
    pub event: Event,
    /// The op it acted on (for undo / redo), with its items' state after.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub op: Option<OpState>,
    /// Items that couldn't be done (the rest were).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn count(n: usize) -> String {
    if n == 1 { "1 item".into() } else { format!("{n} items") }
}

fn summary(kind: Kind, items: &[Item]) -> String {
    let what = if items.len() == 1 {
        Path::new(items[0].to.as_deref().unwrap_or(&items[0].from))
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| count(1))
    } else {
        count(items.len())
    };
    let v = kind.verb();
    let mut out = format!("{}{} {what}", v[..1].to_uppercase(), &v[1..]);
    // "Moved to trash foo" reads badly: put the object first for the two-word verbs
    if matches!(kind, Kind::Trash | Kind::Restore | Kind::Empty) {
        let (verb, rest) = v.split_once(' ').unwrap();
        out = format!("{}{} {what} {rest}", verb[..1].to_uppercase(), &verb[1..]);
    }
    out
}

/// Where each source goes: into `dest` when there are several sources or `dest` is a folder, else to `dest` itself.
pub fn targets(sources: &[PathBuf], dest: &Path) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    if sources.is_empty() {
        return Err("nothing to do: no source given".into());
    }
    let into = sources.len() > 1 || dest.is_dir();
    let mut out = Vec::new();
    for src in sources {
        let to = if into {
            let name = src.file_name().ok_or_else(|| format!("{}: no file name", src.display()))?;
            dest.join(name)
        } else {
            dest.to_path_buf()
        };
        out.push((src.clone(), to));
    }
    Ok(out)
}

fn check_pairs(pairs: &[(PathBuf, PathBuf)]) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for (from, to) in pairs {
        if !fsops::exists(from) {
            return Err(format!("{} doesn't exist", from.display()));
        }
        if fsops::exists(to) {
            return Err(format!("{} already exists (fileop never overwrites)", to.display()));
        }
        if !seen.insert(to.clone()) {
            return Err(format!("two items would both go to {}", to.display()));
        }
        if let (Ok(f), Some(parent)) = (from.canonicalize(), to.parent()) {
            if let Ok(p) = parent.canonicalize() {
                if p.starts_with(&f) {
                    return Err(format!("can't put {} inside itself", from.display()));
                }
            }
        }
    }
    Ok(())
}

fn record(j: &mut Journal, by: &str, op: Kind, items: Vec<Item>) -> Result<Event, String> {
    let e = Event::Op { id: journal::new_id(), at: journal::now(), by: by.into(), op, items };
    j.append(&e)?;
    Ok(e)
}

fn finish(j: &mut Journal, by: &str, kind: Kind, items: Vec<Item>, failure: Option<String>) -> Result<Report, String> {
    if items.is_empty() {
        return Err(failure.unwrap_or_else(|| "nothing was done".into()));
    }
    let summary = summary(kind, &items);
    let event = record(j, by, kind, items)?;
    Ok(Report { summary, event, op: None, errors: failure.into_iter().collect() })
}

/// Copy `sources` to `dest` (see `targets`). Progress is over all bytes; cancelling keeps what finished.
pub fn copy(by: &str, sources: &[PathBuf], dest: &Path, progress: fsops::Progress) -> Result<Report, String> {
    copy_pairs(by, &targets(sources, dest)?, progress)
}

/// Copy each `(from, to)` pair, as one action (a paste of several items, each with its own name).
pub fn copy_pairs(by: &str, pairs: &[(PathBuf, PathBuf)], progress: fsops::Progress) -> Result<Report, String> {
    check_pairs(pairs)?;
    let mut j = Journal::open()?;
    let total: u64 = pairs.iter().map(|(f, _)| fsops::size_of(f)).sum();
    let mut done = 0;
    let mut items = Vec::new();
    let mut failure = None;
    for (from, to) in pairs {
        match fsops::copy_tree(from, to, total, &mut done, progress) {
            Ok(()) => items.push(Item { from: s(from), to: Some(s(to)), trash: None }),
            Err(e) => {
                failure = Some(e);
                break;
            }
        }
    }
    finish(&mut j, by, Kind::Copy, items, failure)
}

/// Move (or, with `kind = Rename`, rename) `sources` to `dest`.
pub fn move_to(by: &str, kind: Kind, sources: &[PathBuf], dest: &Path, progress: fsops::Progress) -> Result<Report, String> {
    move_pairs(by, kind, &targets(sources, dest)?, progress)
}

/// Move each `(from, to)` pair, as one action.
pub fn move_pairs(by: &str, kind: Kind, pairs: &[(PathBuf, PathBuf)], progress: fsops::Progress) -> Result<Report, String> {
    check_pairs(pairs)?;
    let mut j = Journal::open()?;
    let mut items = Vec::new();
    let mut failure = None;
    for (from, to) in pairs {
        match fsops::move_tree(from, to, progress) {
            Ok(()) => items.push(Item { from: s(from), to: Some(s(to)), trash: None }),
            Err(e) => {
                failure = Some(e);
                break;
            }
        }
    }
    finish(&mut j, by, kind, items, failure)
}

/// Rename `path` to `new` (a name, kept in the same folder, or a path).
pub fn rename(by: &str, path: &Path, new: &str) -> Result<Report, String> {
    let to = if new.contains('/') {
        PathBuf::from(new)
    } else {
        path.parent().unwrap_or(Path::new(".")).join(new)
    };
    move_to(by, Kind::Rename, &[path.to_path_buf()], &to, &mut |_, _, _| true)
}

/// Move paths to the system trash.
pub fn trash(by: &str, paths: &[PathBuf]) -> Result<Report, String> {
    for p in paths {
        if !fsops::exists(p) {
            return Err(format!("{} doesn't exist", p.display()));
        }
    }
    let mut j = Journal::open()?;
    let mut items = Vec::new();
    let mut failure = None;
    for p in paths {
        match fsops::trash(std::slice::from_ref(p)) {
            Ok(ids) => items.push(Item { from: s(&fsops::trash_origin(&ids[0]).unwrap_or_else(|_| p.clone())), to: None, trash: Some(ids[0].clone()) }),
            Err(e) => {
                failure = Some(e);
                break;
            }
        }
    }
    finish(&mut j, by, Kind::Trash, items, failure)
}

/// Put trash items back where they were.
pub fn restore(by: &str, ids: &[String]) -> Result<Report, String> {
    let mut j = Journal::open()?;
    let mut items = Vec::new();
    let mut failure = None;
    for id in ids {
        match fsops::restore(id) {
            Ok(to) => items.push(Item { from: s(&to), to: None, trash: Some(id.clone()) }),
            Err(e) => {
                failure = Some(e);
                break;
            }
        }
    }
    finish(&mut j, by, Kind::Restore, items, failure)
}

/// Remove trash items for good (all of them when `ids` is empty). Recorded, but can't be undone.
pub fn empty(by: &str, ids: &[String]) -> Result<Report, String> {
    let mut j = Journal::open()?;
    let all = fsops::trash_items()?;
    let chosen: Vec<_> = all
        .into_iter()
        .filter(|i| ids.is_empty() || ids.iter().any(|id| *id == i.id.to_string_lossy()))
        .collect();
    if chosen.is_empty() {
        return Err("the trash is already empty".into());
    }
    let items: Vec<Item> = chosen
        .iter()
        .map(|i| Item { from: s(&i.original_path()), to: None, trash: Some(i.id.to_string_lossy().into_owned()) })
        .collect();
    let ids: Vec<String> = items.iter().filter_map(|i| i.trash.clone()).collect();
    fsops::purge(&ids)?;
    finish(&mut j, by, Kind::Empty, items, None)
}

/// Every op with its current state, oldest first; only those by `filter` when given.
pub fn history(filter: Option<&str>) -> Result<Vec<OpState>, String> {
    let j = Journal::open()?;
    Ok(journal::replay(&j.events()?)
        .into_iter()
        .filter(|o| filter.is_none_or(|b| o.by == b))
        .collect())
}

/// Take back one item; returns its trash id afterwards (when it went to the trash).
fn undo_item(op: &OpState, i: usize) -> Result<Option<String>, String> {
    let it = &op.items[i];
    let from = PathBuf::from(&it.from);
    match op.op {
        Kind::Copy => {
            let to = PathBuf::from(it.to.as_deref().unwrap_or_default());
            if !fsops::exists(&to) {
                return Ok(None); // the copy is already gone: nothing to take back
            }
            Ok(Some(fsops::trash(&[to])?.remove(0)))
        }
        Kind::Move | Kind::Rename => {
            let to = PathBuf::from(it.to.as_deref().unwrap_or_default());
            if !fsops::exists(&to) {
                return Err(format!("{} is gone, so it can't be moved back", to.display()));
            }
            fsops::move_tree(&to, &from, &mut |_, _, _| true)?;
            Ok(None)
        }
        Kind::Trash => {
            let id = op.states[i].trash.as_deref().ok_or("no trash entry recorded")?;
            fsops::restore(id)?;
            Ok(None)
        }
        Kind::Restore => Ok(Some(fsops::trash(&[from])?.remove(0))),
        Kind::Empty => Err("emptying the trash can't be undone".into()),
    }
}

/// Do one item again.
fn redo_item(op: &OpState, i: usize) -> Result<Option<String>, String> {
    let it = &op.items[i];
    let from = PathBuf::from(&it.from);
    match op.op {
        Kind::Copy => {
            let to = PathBuf::from(it.to.as_deref().unwrap_or_default());
            match op.states[i].trash.as_deref() {
                Some(id) => fsops::restore(id).map(|_| None),
                None => {
                    let total = fsops::size_of(&from);
                    fsops::copy_tree(&from, &to, total, &mut 0, &mut |_, _, _| true).map(|_| None)
                }
            }
        }
        Kind::Move | Kind::Rename => {
            let to = PathBuf::from(it.to.as_deref().unwrap_or_default());
            fsops::move_tree(&from, &to, &mut |_, _, _| true).map(|_| None)
        }
        Kind::Trash => Ok(Some(fsops::trash(&[from])?.remove(0))),
        Kind::Restore => {
            let id = op.states[i].trash.as_deref().ok_or("no trash entry recorded")?;
            fsops::restore(id).map(|_| None)
        }
        Kind::Empty => Err("emptying the trash can't be redone".into()),
    }
}

fn apply(j: &mut Journal, by: &str, op: OpState, undo: bool) -> Result<Report, String> {
    let mut changes = Vec::new();
    let mut errors = Vec::new();
    // undo in reverse order (a folder made by an earlier item may hold a later one), redo in order
    let order: Vec<usize> = if undo { (0..op.items.len()).rev().collect() } else { (0..op.items.len()).collect() };
    for i in order {
        if op.states[i].done != undo {
            continue;
        }
        let r = if undo { undo_item(&op, i) } else { redo_item(&op, i) };
        match r {
            Ok(trash) => changes.push(Change { item: i, trash }),
            Err(e) => errors.push(format!("{}: {e}", op.items[i].from)),
        }
    }
    if changes.is_empty() {
        return Err(if errors.is_empty() { "nothing to do".into() } else { errors.join("; ") });
    }
    let (id, at) = (journal::new_id(), journal::now());
    let event = if undo {
        Event::Undo { id, at, by: by.into(), target: op.id.clone(), changes: changes.clone(), errors: errors.clone() }
    } else {
        Event::Redo { id, at, by: by.into(), target: op.id.clone(), changes: changes.clone(), errors: errors.clone() }
    };
    j.append(&event)?;
    let after = journal::replay(&j.events()?).into_iter().find(|o| o.id == op.id);
    let what = summary(op.op, &op.items);
    let partly = if errors.is_empty() { "" } else { " (partly)" };
    let summary = format!("{}{partly}: {}{}", if undo { "Undid" } else { "Redid" }, what[..1].to_lowercase(), &what[1..]);
    Ok(Report { summary, event, op: after, errors })
}

/// Undo an op: the one with `target` id, else the last undoable op by `filter` (anyone's when `None`).
pub fn undo(by: &str, target: Option<&str>, filter: Option<&str>) -> Result<Report, String> {
    let mut j = Journal::open()?;
    let ops = journal::replay(&j.events()?);
    let op = match target {
        Some(id) => ops.into_iter().find(|o| o.id == id).ok_or_else(|| format!("no action {id} in the history"))?,
        None => ops
            .into_iter()
            .rev()
            .find(|o| o.undoable() && filter.is_none_or(|b| o.by == b))
            .ok_or("nothing to undo")?,
    };
    if !op.undoable() {
        return Err(if op.op == Kind::Empty { "emptying the trash can't be undone".into() } else { format!("{} is already undone", op.id) });
    }
    apply(&mut j, by, op, true)
}

/// Redo the op of the last undo by `filter` (anyone's when `None`), unless a newer action by it came after.
pub fn redo(by: &str, target: Option<&str>, filter: Option<&str>) -> Result<Report, String> {
    let mut j = Journal::open()?;
    let events = j.events()?;
    let ops = journal::replay(&events);
    let op = match target {
        Some(id) => ops.into_iter().find(|o| o.id == id).ok_or_else(|| format!("no action {id} in the history"))?,
        None => {
            let mine = |b: &str| filter.is_none_or(|f| f == b);
            let mut candidate = None;
            for e in events.iter().rev() {
                match e {
                    // a newer action of its own ends what can be redone, as in any editor
                    Event::Op { by, .. } if mine(by) => break,
                    Event::Undo { by, target, .. } if mine(by) => {
                        if let Some(o) = ops.iter().find(|o| &o.id == target && o.any_undone()) {
                            candidate = Some(o.clone());
                            break;
                        }
                    }
                    _ => {}
                }
            }
            candidate.ok_or("nothing to redo")?
        }
    };
    if !op.any_undone() || op.op == Kind::Empty {
        return Err(format!("{} has nothing to redo", op.id));
    }
    apply(&mut j, by, op, false)
}
