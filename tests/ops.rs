//! fileop on real files and the real system trash. Each test works in its own folder under ~/.cache (the home
//! drive, so its trash is the home trash), with its own history file, and empties its own trash entries after.
//! Cross-drive: set FILEOP_TEST_OTHER_DRIVE to a writable folder on another drive (e.g. /mnt/ssd/tmp).

use fileop::journal::{self, Kind};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(()); // the history path is an env var: one test at a time

struct Sandbox {
    dir: PathBuf,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl Sandbox {
    fn new(name: &str) -> Sandbox {
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = PathBuf::from(std::env::var("HOME").unwrap());
        let dir = home.join(".cache/fileop-test").join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        std::env::set_var("FILEOP_JOURNAL", dir.join("journal.jsonl"));
        Sandbox { dir, _guard: guard }
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }
    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let p = self.p(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, text).unwrap();
        p
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        // empty what these tests put in the trash (anything that came from this sandbox)
        if let Ok(items) = fileop::fsops::trash_items() {
            let mine: Vec<String> = items
                .into_iter()
                .filter(|i| i.original_path().starts_with(&self.dir))
                .map(|i| i.id.to_string_lossy().into_owned())
                .collect();
            let _ = fileop::fsops::purge(&mine);
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn no_progress() -> impl FnMut(u64, u64, &Path) -> bool {
    |_, _, _| true
}

fn read(p: &Path) -> String {
    fs::read_to_string(p).unwrap()
}

fn in_trash(original: &Path) -> bool {
    fileop::fsops::trash_items().unwrap().iter().any(|i| i.original_path() == original)
}

#[test]
fn copy_undo_redo() {
    let sb = Sandbox::new("copy");
    let a = sb.write("a.txt", "alpha");
    sb.write("dir/inner/b.txt", "beta");
    fs::create_dir(sb.p("dest")).unwrap();
    let r = fileop::copy("browse", &[a.clone(), sb.p("dir")], &sb.p("dest"), &mut no_progress()).unwrap();
    assert_eq!(r.summary, "Copied 2 items");
    assert_eq!(read(&sb.p("dest/a.txt")), "alpha");
    assert_eq!(read(&sb.p("dest/dir/inner/b.txt")), "beta");

    // undo moves the copies to the trash (never deletes them), the originals stay
    let u = fileop::undo("browse", None, Some("browse")).unwrap();
    assert!(u.summary.starts_with("Undid: copied 2 items"), "{}", u.summary);
    assert!(!sb.p("dest/a.txt").exists() && !sb.p("dest/dir").exists());
    assert!(in_trash(&sb.p("dest/a.txt")) && in_trash(&sb.p("dest/dir")));
    assert_eq!(read(&a), "alpha");

    // redo restores them from the trash
    fileop::redo("browse", None, Some("browse")).unwrap();
    assert_eq!(read(&sb.p("dest/dir/inner/b.txt")), "beta");
    assert!(!in_trash(&sb.p("dest/a.txt")));
}

#[test]
fn never_overwrites_and_records_nothing_on_refusal() {
    let sb = Sandbox::new("overwrite");
    let a = sb.write("a.txt", "new");
    let b = sb.write("b.txt", "precious");
    let e = fileop::copy("shell", &[a.clone()], &b, &mut no_progress()).unwrap_err();
    assert!(e.contains("already exists"), "{e}");
    assert_eq!(read(&b), "precious");
    assert!(fileop::history(None).unwrap().is_empty());
    let e = fileop::move_to("shell", Kind::Move, &[sb.p("missing")], &sb.p("x"), &mut no_progress()).unwrap_err();
    assert!(e.contains("doesn't exist"), "{e}");
}

#[test]
fn move_and_rename_undo_redo() {
    let sb = Sandbox::new("move");
    let a = sb.write("a.txt", "alpha");
    fs::create_dir(sb.p("sub")).unwrap();
    fileop::move_to("shell", Kind::Move, &[a.clone()], &sb.p("sub"), &mut no_progress()).unwrap();
    assert!(!a.exists() && sb.p("sub/a.txt").exists());
    fileop::rename("shell", &sb.p("sub/a.txt"), "b.txt").unwrap();
    assert!(sb.p("sub/b.txt").exists());

    fileop::undo("shell", None, None).unwrap(); // the rename
    assert!(sb.p("sub/a.txt").exists());
    fileop::undo("shell", None, None).unwrap(); // the move
    assert_eq!(read(&a), "alpha");
    fileop::redo("shell", None, None).unwrap(); // the move again
    assert!(sb.p("sub/a.txt").exists() && !a.exists());
}

#[test]
fn trash_is_one_entry_and_undoes_in_one_step() {
    let sb = Sandbox::new("trash");
    let files: Vec<PathBuf> = (0..5).map(|i| sb.write(&format!("f{i}.txt"), &format!("n{i}"))).collect();
    let r = fileop::trash("browse", &files).unwrap();
    assert_eq!(r.summary, "Moved 5 items to trash");
    assert!(files.iter().all(|f| !f.exists() && in_trash(f)));
    assert_eq!(fileop::history(None).unwrap().len(), 1);

    fileop::undo("browse", None, Some("browse")).unwrap();
    assert!(files.iter().all(|f| f.exists()));
    assert_eq!(read(&files[3]), "n3");

    // redo trashes them again; undo brings them back again (through the new trash entries)
    fileop::redo("browse", None, Some("browse")).unwrap();
    assert!(files.iter().all(|f| !f.exists()));
    fileop::undo("browse", None, Some("browse")).unwrap();
    assert!(files.iter().all(|f| f.exists()));
}

#[test]
fn a_blocked_item_leaves_a_partial_undo_that_can_finish_later() {
    let sb = Sandbox::new("partial");
    let a = sb.write("a.txt", "alpha");
    let b = sb.write("b.txt", "beta");
    fileop::trash("shell", &[a.clone(), b.clone()]).unwrap();
    fs::write(&b, "someone made a new b").unwrap(); // the way back for b is now blocked

    let u = fileop::undo("shell", None, None).unwrap();
    assert!(u.summary.contains("(partly)"), "{}", u.summary);
    assert_eq!(u.errors.len(), 1);
    assert_eq!(read(&a), "alpha");
    assert_eq!(read(&b), "someone made a new b"); // never overwritten
    assert_eq!(fileop::history(None).unwrap()[0].status(), "partly undone");

    fs::remove_file(&b).unwrap();
    fileop::undo("shell", None, None).unwrap(); // finishes the rest
    assert_eq!(read(&b), "beta");
    assert_eq!(fileop::history(None).unwrap()[0].status(), "undone");
}

#[test]
fn undo_of_an_actor_only_takes_its_own_actions() {
    let sb = Sandbox::new("actors");
    let mine = sb.write("mine.txt", "browse");
    let theirs = sb.write("theirs.txt", "agent");
    fileop::trash("browse", &[mine.clone()]).unwrap();
    fileop::trash("agent:local", &[theirs.clone()]).unwrap();

    // Browse's Ctrl+Z: its own last action, not the agent's newer one
    fileop::undo("browse", None, Some("browse")).unwrap();
    assert!(mine.exists() && !theirs.exists());

    // the agent's action, undone from the history (by id, by someone else)
    let ops = fileop::history(Some("agent:local")).unwrap();
    let u = fileop::undo("browse", Some(&ops[0].id), None).unwrap();
    assert!(theirs.exists());
    if let journal::Event::Undo { by, .. } = &u.event {
        assert_eq!(by, "browse"); // who undid it is recorded
    } else {
        panic!("not an undo event");
    }
}

#[test]
fn redo_ends_with_a_newer_action() {
    let sb = Sandbox::new("redo");
    let a = sb.write("a.txt", "alpha");
    let b = sb.write("b.txt", "beta");
    fileop::trash("shell", &[a.clone()]).unwrap();
    fileop::undo("shell", None, None).unwrap();
    fileop::trash("shell", &[b.clone()]).unwrap(); // a new action: the undone one can't be redone any more
    let e = fileop::redo("shell", None, None).unwrap_err();
    assert!(e.contains("nothing to redo"), "{e}");
    assert!(a.exists());
}

#[test]
fn restore_from_the_trash_is_an_action_too() {
    let sb = Sandbox::new("restore");
    let a = sb.write("a.txt", "alpha");
    fileop::fsops::trash(&[a.clone()]).unwrap(); // trashed outside fileop's history (e.g. by another app)
    let id = fileop::fsops::trash_items()
        .unwrap()
        .into_iter()
        .find(|i| i.original_path() == a)
        .unwrap()
        .id
        .to_string_lossy()
        .into_owned();
    fileop::restore("browse", &[id]).unwrap();
    assert_eq!(read(&a), "alpha");
    fileop::undo("browse", None, None).unwrap(); // undo the restore: back to the trash
    assert!(!a.exists() && in_trash(&a));
}

#[test]
fn emptying_is_recorded_but_cannot_be_undone() {
    let sb = Sandbox::new("empty");
    let a = sb.write("a.txt", "alpha");
    let r = fileop::trash("shell", &[a.clone()]).unwrap();
    let id = match &r.event {
        journal::Event::Op { items, .. } => items[0].trash.clone().unwrap(),
        _ => unreachable!(),
    };
    fileop::empty("shell", &[id]).unwrap();
    assert!(!in_trash(&a));
    let ops = fileop::history(None).unwrap();
    assert_eq!(ops.last().unwrap().op, Kind::Empty);
    let e = fileop::undo("shell", Some(&ops.last().unwrap().id), None).unwrap_err();
    assert!(e.contains("can't be undone"), "{e}");
}

#[test]
fn many_writers_at_once_keep_the_history_whole() {
    let sb = Sandbox::new("concurrent");
    let files: Vec<PathBuf> = (0..8).map(|i| sb.write(&format!("c{i}.txt"), "x")).collect();
    // separate journal opens, as separate programs would: each takes the lock in turn
    let handles: Vec<_> = files
        .into_iter()
        .map(|f| {
            let dest = f.with_extension("copy");
            std::thread::spawn(move || fileop::copy("shell", &[f], &dest, &mut |_, _, _| true).unwrap())
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let j = journal::Journal::open().unwrap();
    assert_eq!(j.events().unwrap().len(), 8);
    drop(sb);
}

#[test]
fn across_drives() {
    let Ok(other) = std::env::var("FILEOP_TEST_OTHER_DRIVE") else {
        eprintln!("skipped: set FILEOP_TEST_OTHER_DRIVE to a folder on another drive");
        return;
    };
    let sb = Sandbox::new("drives");
    let far = PathBuf::from(other).join(format!("fileop-test-{}", std::process::id()));
    fs::create_dir_all(&far).unwrap();
    let a = sb.write("big/a.bin", &"z".repeat(3 << 20));

    // move home → other drive (copy + remove), undo brings it back
    let mut steps = 0;
    fileop::move_to("shell", Kind::Move, &[sb.p("big")], &far, &mut |_, _, _| { steps += 1; true }).unwrap();
    assert!(!sb.p("big").exists() && far.join("big/a.bin").exists());
    assert!(steps >= 3, "progress was reported ({steps} steps)");
    fileop::undo("shell", None, None).unwrap();
    assert_eq!(fs::metadata(&a).unwrap().len(), 3 << 20);

    // a file on the other drive goes to that drive's own trash, and comes back
    let f = far.join("on-other-drive.txt");
    fs::write(&f, "far").unwrap();
    let r = fileop::trash("shell", &[f.clone()]).unwrap();
    let id = match &r.event {
        journal::Event::Op { items, .. } => items[0].trash.clone().unwrap(),
        _ => unreachable!(),
    };
    println!("other drive's trash entry: {id}");
    assert!(!id.contains("/.local/share/Trash"), "went to the home trash: {id}");
    fileop::undo("shell", None, None).unwrap();
    assert_eq!(read(&f), "far");
    fs::remove_dir_all(&far).unwrap();
}

#[test]
fn pairs_are_one_action_with_their_own_names() {
    let sb = Sandbox::new("pairs");
    let a = sb.write("a.txt", "alpha");
    let pairs = vec![(a.clone(), sb.p("a (2).txt")), (a.clone(), sb.p("a (3).txt"))];
    let r = fileop::copy_pairs("browse", &pairs, &mut no_progress()).unwrap();
    assert_eq!(r.summary, "Copied 2 items");
    assert!(sb.p("a (2).txt").exists() && sb.p("a (3).txt").exists());
    fileop::undo("browse", None, Some("browse")).unwrap(); // one undo takes both back
    assert!(!sb.p("a (2).txt").exists() && !sb.p("a (3).txt").exists());
}

#[test]
fn a_cancelled_copy_leaves_nothing_half_made() {
    let sb = Sandbox::new("cancel");
    let big = sb.write("big.bin", &"x".repeat(5 << 20));
    let e = fileop::copy("browse", &[big.clone()], &sb.p("copy.bin"), &mut |done, _, _| done < (2 << 20)).unwrap_err();
    assert_eq!(e, "cancelled");
    assert!(!sb.p("copy.bin").exists());
    assert!(fileop::history(None).unwrap().is_empty()); // nothing finished, nothing recorded
}
