//! The file system side: copying trees with progress, moving across drives, and the system trash (the freedesktop
//! trash other apps see: the home trash on the home drive, a drive's own `.Trash-<uid>` elsewhere).

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// Progress for big copies: bytes done of the total, and the file being copied. Return `false` to cancel.
pub type Progress<'a> = &'a mut dyn FnMut(u64, u64, &Path) -> bool;

pub fn exists(p: &Path) -> bool {
    p.symlink_metadata().is_ok()
}

/// Total bytes under `p` (files only; links count as nothing).
pub fn size_of(p: &Path) -> u64 {
    match p.symlink_metadata() {
        Ok(m) if m.is_dir() => fs::read_dir(p)
            .map(|rd| rd.flatten().map(|e| size_of(&e.path())).sum())
            .unwrap_or(0),
        Ok(m) if m.is_file() => m.len(),
        _ => 0,
    }
}

/// Copy a file, folder or link to `to`, which must not exist. On failure or cancel the partial copy is removed
/// (it is our own half-made copy, never anything that was there before).
pub fn copy_tree(from: &Path, to: &Path, total: u64, done: &mut u64, progress: Progress) -> Result<(), String> {
    if exists(to) {
        return Err(format!("{} already exists", to.display()));
    }
    let result = copy_inner(from, to, total, done, progress);
    if result.is_err() && exists(to) {
        let _ = remove_tree(to);
    }
    result
}

fn copy_inner(from: &Path, to: &Path, total: u64, done: &mut u64, progress: &mut dyn FnMut(u64, u64, &Path) -> bool) -> Result<(), String> {
    let meta = from.symlink_metadata().map_err(|e| format!("{}: {e}", from.display()))?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(from).map_err(|e| format!("{}: {e}", from.display()))?;
        std::os::unix::fs::symlink(&target, to).map_err(|e| format!("{}: {e}", to.display()))?;
    } else if ft.is_dir() {
        fs::create_dir(to).map_err(|e| format!("{}: {e}", to.display()))?;
        let mut entries: Vec<_> = fs::read_dir(from)
            .map_err(|e| format!("{}: {e}", from.display()))?
            .flatten()
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            copy_inner(&e.path(), &to.join(e.file_name()), total, done, progress)?;
        }
        let _ = fs::set_permissions(to, meta.permissions());
    } else {
        copy_file(from, to, total, done, progress)?;
        let _ = fs::set_permissions(to, meta.permissions());
    }
    Ok(())
}

fn copy_file(from: &Path, to: &Path, total: u64, done: &mut u64, progress: &mut dyn FnMut(u64, u64, &Path) -> bool) -> Result<(), String> {
    let mut src = fs::File::open(from).map_err(|e| format!("{}: {e}", from.display()))?;
    let mut dst = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)
        .map_err(|e| format!("{}: {e}", to.display()))?;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = src.read(&mut buf).map_err(|e| format!("{}: {e}", from.display()))?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n]).map_err(|e| format!("{}: {e}", to.display()))?;
        *done += n as u64;
        if !progress(*done, total, from) {
            return Err("cancelled".into());
        }
    }
    dst.sync_all().map_err(|e| format!("{}: {e}", to.display()))?;
    if let Ok(m) = from.metadata() {
        if let Ok(t) = m.modified() {
            let _ = dst.set_modified(t);
        }
    }
    Ok(())
}

/// Remove a tree for good. Only used on fileop's own partial copies and on a move's source once the copy at the
/// destination is complete (the data lives on there).
pub fn remove_tree(p: &Path) -> Result<(), String> {
    let meta = p.symlink_metadata().map_err(|e| format!("{}: {e}", p.display()))?;
    if meta.is_dir() {
        fs::remove_dir_all(p)
    } else {
        fs::remove_file(p)
    }
    .map_err(|e| format!("{}: {e}", p.display()))
}

/// Move `from` to `to` (which must not exist): a rename on one drive; copy then remove across drives.
pub fn move_tree(from: &Path, to: &Path, progress: Progress) -> Result<(), String> {
    if exists(to) {
        return Err(format!("{} already exists", to.display()));
    }
    if !exists(from) {
        return Err(format!("{} doesn't exist", from.display()));
    }
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            let total = size_of(from);
            let mut done = 0;
            copy_tree(from, to, total, &mut done, progress)?;
            remove_tree(from)
        }
        Err(e) => Err(format!("{} → {}: {e}", from.display(), to.display())),
    }
}

fn abs(p: &Path) -> PathBuf {
    // the trash records absolute paths; match on the same form (parent canonicalised, the name as given)
    let parent = p.parent().filter(|x| !x.as_os_str().is_empty()).unwrap_or(Path::new("."));
    match (parent.canonicalize(), p.file_name()) {
        (Ok(dir), Some(name)) => dir.join(name),
        _ => p.to_path_buf(),
    }
}

/// Move paths to the system trash; returns each one's trash item id, in order.
pub fn trash(paths: &[PathBuf]) -> Result<Vec<String>, String> {
    let wanted: Vec<PathBuf> = paths.iter().map(|p| abs(p)).collect();
    let before: std::collections::HashSet<_> = trash::os_limited::list()
        .map_err(|e| format!("can't read the trash: {e}"))?
        .into_iter()
        .map(|i| i.id)
        .collect();
    let mut ids = Vec::new();
    for p in &wanted {
        trash::delete(p).map_err(|e| format!("{}: can't move to trash: {e}", p.display()))?;
        // the item this delete made: the newest one for this path that wasn't there before
        let item = trash::os_limited::list()
            .map_err(|e| format!("can't read the trash: {e}"))?
            .into_iter()
            .filter(|i| !before.contains(&i.id) && i.original_path() == *p)
            .max_by_key(|i| i.time_deleted)
            .ok_or_else(|| format!("{}: trashed, but its trash entry wasn't found", p.display()))?;
        ids.push(item.id.to_string_lossy().into_owned());
    }
    Ok(ids)
}

pub fn trash_items() -> Result<Vec<trash::TrashItem>, String> {
    trash::os_limited::list().map_err(|e| format!("can't read the trash: {e}"))
}

fn find(id: &str) -> Result<trash::TrashItem, String> {
    trash_items()?
        .into_iter()
        .find(|i| i.id.to_string_lossy() == id)
        .ok_or_else(|| format!("{id} is no longer in the trash"))
}

/// The original path of a trash item (where restoring puts it).
pub fn trash_origin(id: &str) -> Result<PathBuf, String> {
    Ok(find(id)?.original_path())
}

/// Put a trash item back where it was; fails if something now exists there.
pub fn restore(id: &str) -> Result<PathBuf, String> {
    let item = find(id)?;
    let to = item.original_path();
    if exists(&to) {
        return Err(format!("{} exists again; move it away first", to.display()));
    }
    if let Some(dir) = to.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    trash::os_limited::restore_all([item]).map_err(|e| format!("{}: can't restore: {e}", to.display()))?;
    Ok(to)
}

/// Remove trash items for good.
pub fn purge(ids: &[String]) -> Result<(), String> {
    let items: Vec<_> = trash_items()?.into_iter().filter(|i| ids.iter().any(|id| *id == i.id.to_string_lossy())).collect();
    trash::os_limited::purge_all(items).map_err(|e| format!("can't empty the trash: {e}"))
}
