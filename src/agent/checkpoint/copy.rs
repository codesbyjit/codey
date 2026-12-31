//! Copies of the workspace for subagents that write files, and merging them back.
//!
//! A copy is a directory in `.codey/history/copies`, checked out from a snapshot of the
//! workspace that is taken for it, so it has everything but ignored files. What changed
//! in it is first saved as a commit in the shadow repository, whatever happens next.
//!
//! Merging compares three states of each changed file: as it was copied, as the subagent
//! left it, and as it is now in the workspace, read from the disk so that ignored files
//! count too. A file that only the subagent changed is taken over. If both changed it,
//! the changes are merged when they are in different places. Everything else is a
//! conflict, and that file in the workspace stays as it is. The other files are still
//! merged, except that nothing is deleted if there is any conflict: the deleted file may
//! be the old name of one that could not be merged.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Weak;

use super::*;

pub(super) const COPIES: &str = "copies";
const LINK_MODE: &str = "120000";

/// Dropped copies whose changes are being saved right now.
static SAVING: AtomicUsize = AtomicUsize::new(0);

/// Gives dropped copies a moment to be saved and removed, before the process ends. If it
/// isn't enough, the next turn does it.
pub async fn wait_for_dropped() {
    let deadline = Instant::now() + Duration::from_secs(5);
    while SAVING.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A subagent's own copy of the workspace. Dropping it, as cancelling a run does, saves
/// its changes without merging them, on another thread.
#[derive(Debug)]
pub struct WorkCopy {
    workspace: PathBuf,
    turn: u64,
    name: String,
    /// Whether the changes are saved, so that the directory isn't needed any more.
    done: bool,
}

/// What became of the changes in a copy.
#[derive(Debug, Default, PartialEq)]
pub struct Merged {
    pub merged: Vec<String>,
    /// Files that were left as they are in the workspace, and why.
    pub conflicts: Vec<(String, String)>,
}

/// The state of a file.
#[derive(Debug, Clone, PartialEq)]
enum Node {
    Absent,
    File { bytes: Vec<u8>, exec: bool },
    Link(Vec<u8>),
}

struct Step {
    path: PathBuf,
    /// What the workspace had when the merge was planned.
    before: Node,
    after: Node,
}

impl WorkCopy {
    /// Copies the workspace as it is now. Fails if the running turn has no checkpoint.
    pub fn create(workspace: &Path, name: &str) -> Result<Self, String> {
        let workspace = supported(workspace)?;
        let turn = with_live(&workspace, |live| live.open);
        let turn = turn.ok_or("there is no checkpoint of this turn")?;
        let store = Store::open(&workspace)?;
        store.update_index()?;
        store.index_from_shared()?;
        let tree = store.write_tree()?;

        let mut copy = Self {
            workspace: workspace.clone(),
            turn,
            name: name.to_string(),
            done: true,
        };
        // Under this name until it is complete, so that a crash can't make files that are
        // still missing look deleted.
        let unfinished = copy.dir().with_extension("new");
        fs::create_dir(&unfinished).map_err(|e| format!("could not create a copy: {e}"))?;
        let git = |args: &[&str]| {
            let index = copy.index();
            check(
                args,
                store.run_in(&unfinished, &unfinished, args, Some(&index), &[])?,
            )
        };
        let result = (|| {
            store.commit(turn, &copy.base_name(), &tree, None)?;
            git(&["read-tree", &tree])?;
            git(&["checkout-index", "-a", "-q", "-u"])?;
            // Fails if a file could not be written as it should be.
            git(&["diff-files", "--quiet"])?;
            fs::rename(&unfinished, copy.dir()).map_err(|e| e.to_string())
        })();
        if let Err(reason) = result {
            copy.discard(&store);
            return Err(format!("the workspace could not be copied: {reason}"));
        }
        copy.done = false;
        Ok(copy)
    }

    pub fn dir(&self) -> PathBuf {
        self.workspace
            .join(HISTORY_DIR)
            .join(COPIES)
            .join(format!("{:08}-{}", self.turn, self.name))
    }

    /// The ref that has the changes if they are kept and not merged.
    pub fn changes_ref(&self) -> String {
        turn_ref(self.turn, &self.name)
    }

    fn base_name(&self) -> String {
        format!("{}-base", self.name)
    }

    fn index(&self) -> PathBuf {
        self.dir().with_extension("index")
    }

    /// Saves the changes without merging them, and returns whether there are any.
    pub fn keep(mut self) -> Result<bool, String> {
        self.keep_changes()
    }

    fn keep_changes(&mut self) -> Result<bool, String> {
        // On an error the directory stays, and the next turn tries again.
        self.done = true;
        let store = Store::open(&self.workspace)?;
        let saved = self.save(&store)?;
        self.discard(&store);
        Ok(saved.is_some())
    }

    /// Merges the changes into the workspace as a part of the running turn. If the run
    /// was cancelled, which also drops the other end of `alive`, they are only kept.
    pub fn merge(mut self, alive: &Weak<()>) -> Result<Merged, String> {
        self.done = true;
        let store = Store::open(&self.workspace)?;
        let Some((base, result)) = self.save(&store)? else {
            self.discard(&store);
            return Ok(Merged::default());
        };
        self.discard(&store);
        // The turn's end snapshot needs the lock that `store` holds. So if the turn is
        // still open here, the snapshot will have all of the merge.
        let open = with_live(&self.workspace, |live| live.open);
        if alive.strong_count() == 0 || open != Some(self.turn) {
            return Err("the run was cancelled".into());
        }

        let mut out = Merged::default();
        let mut steps = Vec::new();
        for (path, change) in store.changes(&base, &result)? {
            match store.plan(&path, &change) {
                Ok(Some(step)) => steps.push(step),
                Ok(None) => out.merged.push(printable(&path)),
                Err(reason) => out.conflicts.push((printable(&path), reason)),
            }
        }
        // Deletions last, when it is known whether there are conflicts.
        steps.sort_by_key(|step| step.after == Node::Absent);
        for step in steps {
            let result = if step.after == Node::Absent && !out.conflicts.is_empty() {
                Err("it is deleted only when there are no conflicts".into())
            } else {
                store.apply(self.turn, &step)
            };
            match result {
                Ok(()) => out.merged.push(printable(&step.path)),
                Err(reason) => out.conflicts.push((printable(&step.path), reason)),
            }
        }
        out.merged.sort();
        out.conflicts.sort();
        if out.conflicts.is_empty() {
            self.forget(&store);
        }
        Ok(out)
    }

    /// Commits what is in the copy, and returns the commits before and after the changes,
    /// or `None` if there are no changes.
    fn save(&self, store: &Store) -> Result<Option<(String, String)>, String> {
        let dir = self.dir();
        if !dir.is_dir() {
            return Err("its copy of the workspace is gone".into());
        }
        let base = turn_ref(self.turn, &self.base_name());
        let base = store
            .git(&["rev-parse", "-q", "--verify", &base])
            .and_then(oid)?;
        let index = self.index();
        let git = |args: &[&str]| check(args, store.run_in(&dir, &dir, args, Some(&index), &[])?);
        // Also what is ignored: nothing gets in there except by a file tool.
        let add = ["add", "-A", "-f", "."];
        if git(&add).is_err() {
            // The index only saves time, so replace a damaged one.
            let _ = fs::remove_file(&index);
            git(&["read-tree", &base])?;
            git(&add)?;
        }
        let tree = git(&["write-tree"]).and_then(oid)?;
        if store.changes(&base, &tree)?.is_empty() {
            return Ok(None);
        }
        let result = store.commit(self.turn, &self.name, &tree, Some(&base))?;
        store.set_kept(self.turn, &self.name, true)?;
        Ok(Some((base, result)))
    }

    /// Removes the copy, but not its saved changes.
    fn discard(&self, store: &Store) {
        let dir = self.dir();
        // Added when a file tool looked for a turn in the copy.
        let mut live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
        live.get_or_insert_default().remove(&dir);
        drop(live);
        // Renamed first: if it were half deleted after a crash, the missing files would
        // look like changes.
        let trash = dir.with_extension("trash");
        let _ = fs::rename(&dir, &trash);
        let _ = fs::remove_dir_all(&trash);
        let _ = fs::remove_dir_all(dir.with_extension("new"));
        let _ = fs::remove_file(self.index());
        let base = turn_ref(self.turn, &self.base_name());
        let _ = store.git(&["update-ref", "-d", &base]);
    }

    /// Drops the saved changes, because they are merged.
    fn forget(&self, store: &Store) {
        let _ = store.git(&["update-ref", "-d", &self.changes_ref()]);
        let _ = store.set_kept(self.turn, &self.name, false);
    }
}

impl Drop for WorkCopy {
    fn drop(&mut self) {
        if !self.done {
            let mut copy = Self {
                workspace: self.workspace.clone(),
                turn: self.turn,
                name: self.name.clone(),
                done: true,
            };
            // If this fails, or the process ends first, the next turn does it.
            SAVING.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || {
                let _ = copy.keep_changes();
                SAVING.fetch_sub(1, Ordering::SeqCst);
            });
        }
    }
}

/// Saves and removes the copies of runs that are over, which a crash left behind.
pub(super) fn recover(store: &Store) {
    let copies = store.workspace.join(HISTORY_DIR).join(COPIES);
    let Ok(entries) = fs::read_dir(copies) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some((turn, name)) = file_name.to_str().and_then(|name| name.split_once('-')) else {
            continue;
        };
        let Ok(turn) = turn.parse() else { continue };
        if store.is_live(turn) {
            continue;
        }
        let (name, extension) = name.split_once('.').unwrap_or((name, ""));
        let copy = WorkCopy {
            workspace: store.workspace.clone(),
            turn,
            name: name.to_string(),
            done: true,
        };
        // Without an extension it is a complete copy. All others are leftovers.
        let is_leftover = !extension.is_empty() && !copy.dir().exists();
        if is_leftover || (extension.is_empty() && copy.save(store).is_ok()) {
            copy.discard(store);
        }
    }
}

impl Store {
    /// Keeps the turn from being forgotten while it has changes that aren't merged.
    fn set_kept(&self, turn: u64, name: &str, kept: bool) -> Result<(), String> {
        let mut record = self.load(turn);
        if record.unavailable.is_some() {
            return Ok(());
        }
        let changed = match kept {
            true => record.kept.insert(name.to_string()),
            false => record.kept.remove(name),
        };
        match changed {
            true => self.save(turn, &record),
            false => Ok(()),
        }
    }

    /// Decides what a change means for the workspace. `None` if there is nothing to do,
    /// and an error if it is a conflict.
    fn plan(&self, path: &Path, change: &Change) -> Result<Option<Step>, String> {
        let base = self.saved_node(&change.old_mode, &change.old_oid)?;
        let theirs = self.saved_node(&change.new_mode, &change.new_oid)?;
        let ours = self.node(path)?;
        let after = if ours == theirs {
            return Ok(None);
        } else if ours == base {
            theirs
        } else {
            match (&base, &ours, &theirs) {
                (Node::Absent, ..) => {
                    return Err(
                        "the workspace has another file of that name, which was not in the \
                         subagent's copy (git ignores it, or it is new or in a nested repository)"
                            .into(),
                    )
                }
                (_, Node::Absent, _) => {
                    return Err("it was deleted in the workspace meanwhile".into())
                }
                (_, _, Node::Absent) => {
                    return Err("it is deleted here, but changed in the workspace meanwhile".into())
                }
                _ => self
                    .merge_files(&base, &ours, &theirs)?
                    .ok_or("it was changed in the workspace meanwhile, in the same place")?,
            }
        };
        Ok(Some(Step {
            path: path.to_path_buf(),
            before: ours,
            after,
        }))
    }

    /// Merges two changes of a text file, or returns `None` if they overlap.
    fn merge_files(&self, base: &Node, ours: &Node, theirs: &Node) -> Result<Option<Node>, String> {
        let file = |node: &Node| match node {
            Node::File { bytes, exec } => Some((bytes.clone(), *exec)),
            _ => None,
        };
        let (Some(base), Some(ours), Some(theirs)) = (file(base), file(ours), file(theirs)) else {
            return Ok(None);
        };
        let exec = if ours.1 == base.1 { theirs.1 } else { ours.1 };
        let bytes = if theirs.0 == base.0 || theirs.0 == ours.0 {
            ours.0
        } else if ours.0 == base.0 {
            theirs.0
        } else {
            let sides = [
                ("merge-ours", ours),
                ("merge-base", base),
                ("merge-theirs", theirs),
            ];
            let mut args = vec!["merge-file".to_string(), "-p".into(), "-q".into()];
            for (name, (bytes, _)) in sides {
                let file = self.git_dir.join(name);
                let _ = fs::remove_file(&file);
                fs::write(&file, bytes).map_err(|e| format!("it could not be merged: {e}"))?;
                args.push(file.to_str().ok_or("its path is not valid UTF-8")?.into());
            }
            let result = self.run(
                &args.iter().map(String::as_str).collect::<Vec<_>>(),
                None,
                &[],
            );
            for file in &args[3..] {
                let _ = fs::remove_file(file);
            }
            // The exit code is the number of conflicts, or an error, as for binary files.
            match result? {
                (0, merged, _) => merged,
                _ => return Ok(None),
            }
        };
        Ok(Some(Node::File { bytes, exec }))
    }

    /// The state of a path in the workspace. An error if a merge must not touch it.
    fn node(&self, path: &Path) -> Result<Node, String> {
        if !self.parents_are_dirs(path) {
            return Err("in the workspace, its directory is a file or a link".into());
        }
        let full = self.workspace.join(path);
        let failed = |e: std::io::Error| format!("the workspace's file can't be read: {e}");
        let meta = match fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(Node::Absent)
            }
            Err(e) => return Err(failed(e)),
        };
        if meta.is_symlink() {
            let target = fs::read_link(&full).map_err(failed)?;
            Ok(Node::Link(target.into_os_string().into_encoded_bytes()))
        } else if meta.is_file() {
            Ok(Node::File {
                bytes: fs::read(&full).map_err(failed)?,
                exec: is_exec(&meta),
            })
        } else {
            Err("the workspace has something else than a file there".into())
        }
    }

    fn saved_node(&self, mode: &str, oid: &str) -> Result<Node, String> {
        let bytes = || self.git(&["cat-file", "blob", oid]);
        match mode {
            NO_MODE => Ok(Node::Absent),
            LINK_MODE => bytes().map(Node::Link),
            "100644" | "100755" => Ok(Node::File {
                bytes: bytes()?,
                exec: mode == "100755",
            }),
            _ => Err("it is not a regular file".into()),
        }
    }

    /// Changes one file, unless it isn't as it was when the merge was planned.
    fn apply(&self, turn: u64, step: &Step) -> Result<(), String> {
        let target = self.workspace.join(&step.path);
        let failed = |e: std::io::Error| match e.kind() {
            ErrorKind::AlreadyExists => "the workspace got a file there just now".to_string(),
            _ => format!("it could not be written: {e}"),
        };
        let parent = target.parent().ok_or("it has no directory")?;
        if step.after != Node::Absent {
            fs::create_dir_all(parent).map_err(failed)?;
        }
        // For a link this would save what it leads to. The snapshot has the link itself.
        if !matches!(step.before, Node::Link(_)) {
            record_write_in(self, turn, &target)
                .map_err(|e| format!("its state before the merge could not be saved: {e}"))?;
        }
        let unchanged = || match self.node(&step.path)? == step.before {
            true => Ok(()),
            false => Err("it was changed in the workspace just now".to_string()),
        };

        if step.after == Node::Absent {
            unchanged()?;
            fs::remove_file(&target).map_err(failed)?;
            for dir in step.path.ancestors().skip(1) {
                // Fails, as it should, if the directory still holds something.
                if dir.as_os_str().is_empty() || fs::remove_dir(self.workspace.join(dir)).is_err() {
                    break;
                }
            }
            return Ok(());
        }
        if step.before == Node::Absent {
            // Neither of these replaces a file that has appeared meanwhile.
            return match &step.after {
                Node::Link(to) => make_link(to, &target),
                Node::File { bytes, exec } => write_new(&target, bytes, *exec),
                Node::Absent => Ok(()),
            }
            .map_err(failed);
        }
        let temporary = parent.join(format!(".codey-{}", uuid::Uuid::new_v4().simple()));
        let written = match &step.after {
            Node::Link(to) => make_link(to, &temporary),
            Node::File { bytes, exec } => write_new(&temporary, bytes, *exec).inspect(|()| {
                if let Some(old) = self.metadata(&step.path).filter(Metadata::is_file) {
                    let mode = if *exec { "100755" } else { "100644" };
                    keep_permissions(&temporary, mode, old.permissions());
                }
            }),
            Node::Absent => Ok(()),
        };
        written
            .map_err(failed)
            .and_then(|()| unchanged())
            .and_then(|()| fs::rename(&temporary, &target).map_err(failed))
            .inspect_err(|_| {
                let _ = fs::remove_file(&temporary);
            })
    }
}

/// Creates a file. Removes it again if it can't be written completely.
fn write_new(path: &Path, bytes: &[u8], exec: bool) -> std::io::Result<()> {
    let mut file = File::options().write(true).create_new(true).open(path)?;
    let written = file.write_all(bytes);
    if written.is_err() {
        let _ = fs::remove_file(path);
    } else if exec {
        let permissions = file.metadata()?.permissions();
        keep_permissions(path, "100755", permissions);
    }
    written
}

#[cfg(unix)]
fn make_link(target: &[u8], path: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(path_from(target), path)
}

#[cfg(not(unix))]
fn make_link(_: &[u8], _: &Path) -> std::io::Result<()> {
    Err(ErrorKind::Unsupported.into())
}

/// Whether git calls the file executable.
#[cfg(unix)]
fn is_exec(meta: &Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn is_exec(_: &Metadata) -> bool {
    false
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::tests::Dir;
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::Arc;

    /// Merges a copy during a turn that nobody cancelled.
    fn merge(copy: WorkCopy) -> Merged {
        let alive = Arc::new(());
        copy.merge(&Arc::downgrade(&alive)).unwrap()
    }

    fn paths(conflicts: &[(String, String)]) -> Vec<&str> {
        conflicts.iter().map(|(path, _)| path.as_str()).collect()
    }

    /// What git finds in the shadow repository.
    fn shadow(dir: &Dir, args: &[&str]) -> Result<String, String> {
        let store = Store::open(&dir.0).unwrap();
        let out = store.git(args)?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    fn copies(dir: &Dir) -> usize {
        let copies = dir.0.join(HISTORY_DIR).join(COPIES);
        fs::read_dir(copies).unwrap().count()
    }

    #[test]
    fn a_copy_has_the_current_state_without_ignored_files() {
        let dir = Dir::new();
        dir.write(".gitignore", "*.log\n.env\n");
        dir.write("src/a.rs", "old");
        dir.write("run.sh", "#!");
        dir.mode("run.sh", 0o755);
        dir.write("x.log", "log");
        dir.write(".env", "SECRET");
        dir.write("crlf", "a\r\n");
        symlink("src/a.rs", dir.0.join("link")).unwrap();
        let _turn = begin(&dir.0, "t").unwrap();
        // Edited earlier in the turn.
        dir.write("src/a.rs", "new");
        dir.write("src/b.rs", "b");
        let copy = WorkCopy::create(&dir.0, "coder-1").unwrap();
        let at = |path: &str| fs::read_to_string(copy.dir().join(path));
        assert_eq!(at("src/a.rs").unwrap(), "new");
        assert_eq!(at("src/b.rs").unwrap(), "b");
        assert_eq!(at("link").unwrap(), "new");
        assert_eq!(at("crlf").unwrap(), "a\r\n");
        assert!(is_exec(&fs::metadata(copy.dir().join("run.sh")).unwrap()));
        assert!(at("x.log").is_err() && at(".env").is_err());
        assert!(at(".codey").is_err() && at(".git").is_err());

        assert!(!copy.keep().unwrap(), "nothing was changed");
        assert_eq!(copies(&dir), 0);
        assert!(!shadow(&dir, &["for-each-ref"]).unwrap().contains("coder-1"));
    }

    #[test]
    fn all_kinds_of_changes_are_merged_and_undone() {
        let dir = Dir::new();
        let binary: Vec<u8> = (0..=255).cycle().take(5_000).collect();
        dir.write("edit", "one\ntwo\nthree\nfour\nfive\n");
        dir.write("both", "one\ntwo\nthree\nfour\nfive\n");
        dir.write("gone/deep/file", "gone");
        dir.write("binary", &binary);
        dir.write("mode", "m");
        dir.write("private", "p");
        dir.mode("private", 0o600);
        dir.write("becomes-link", "text");
        symlink("edit", dir.0.join("link")).unwrap();
        dir.write(".gitignore", "*.out\n");
        let before = dir.state("");

        let turn = begin(&dir.0, "t").unwrap();
        let copy = WorkCopy::create(&dir.0, "coder-1").unwrap();
        let there = Dir(copy.dir());
        there.write("edit", "one\ntwo\nthree\nfour\nFIVE\n");
        there.write("both", "ONE\ntwo\nthree\nfour\nfive\n");
        fs::remove_dir_all(there.0.join("gone")).unwrap();
        there.write("binary", [&binary[..], &[0, 1]].concat());
        there.mode("mode", 0o755);
        there.write("private", "P");
        fs::remove_file(there.0.join("becomes-link")).unwrap();
        symlink("mode", there.0.join("becomes-link")).unwrap();
        fs::remove_file(there.0.join("link")).unwrap();
        there.write("link", "now a file");
        there.write("new/dir/tool", "#!");
        there.mode("new/dir/tool", 0o755);
        // Ignored, but the subagent made it, so it is part of the result.
        there.write("made.out", "out");
        let expected: Vec<(PathBuf, (u32, Vec<u8>))> = there.state("").into_iter().collect();
        std::mem::forget(there);

        // Meanwhile, in another place of the same file.
        dir.write("both", "one\ntwo\nthree\nfour\nFIVE\n");
        let merged = merge(copy);
        assert_eq!(merged.conflicts, []);
        assert_eq!(merged.merged.len(), 10, "{:?}", merged.merged);
        let both = dir.read("both").unwrap();
        assert_eq!(both, "ONE\ntwo\nthree\nfour\nFIVE\n");
        let state = dir.state("");
        assert_eq!(state.len(), expected.len());
        for (path, (mode, content)) in &expected {
            let name = path.components().skip_while(|c| c.as_os_str() != COPIES);
            let name: PathBuf = name.skip(2).collect();
            if name == Path::new("both") {
                continue;
            }
            // Git doesn't know permissions other than the exec bit.
            let mode = if name == Path::new("private") {
                &0o100600
            } else {
                mode
            };
            if !name.as_os_str().is_empty() {
                assert_eq!(
                    state[&dir.0.join(&name)],
                    (*mode, content.clone()),
                    "{name:?}"
                );
            }
        }
        turn.finish().unwrap();

        let diff = diff(&dir.0).unwrap();
        for name in [
            "edit",
            "gone/deep/file",
            "binary",
            "new/dir/tool",
            "made.out",
        ] {
            assert!(diff.contains(name), "{name}\n{diff}");
        }
        dir.undo();
        assert_eq!(dir.state(""), before);
        assert_eq!(copies(&dir), 0);
        assert!(!shadow(&dir, &["for-each-ref"]).unwrap().contains("coder-1"));
    }

    #[test]
    fn conflicts_leave_the_workspace_alone_and_can_be_recovered() {
        let dir = Dir::new();
        dir.write(".gitignore", ".env\nbuild/\n");
        dir.write(".env", "SECRET=1");
        dir.write("build/out", "built");
        for name in [
            "same", "deleted", "changed", "stays", "nested", "typed", "bin",
        ] {
            dir.write(name, format!("{name}\n"));
        }
        dir.write("bin", [0, 1, 2]);
        dir.write("dir/file", "f");
        dir.write("ok", "ok\n");
        let turn = begin(&dir.0, "t").unwrap();
        let copy = WorkCopy::create(&dir.0, "coder-1").unwrap();
        let there = Dir(copy.dir());
        there.write(".env", "FAKE=1");
        there.write("build/out", "fake");
        there.write("build/other", "new");
        there.write("same", "theirs\n");
        there.write("deleted", "theirs\n");
        fs::remove_file(there.0.join("changed")).unwrap();
        fs::remove_file(there.0.join("stays")).unwrap();
        there.write("new", "theirs\n");
        there.write("newdir", "theirs\n");
        there.write("dir/file", "theirs");
        there.write("typed", "theirs");
        there.write("bin", [0, 1, 3]);
        there.write("ok", "OK\n");
        there.write("equal", "equal");
        std::mem::forget(there);

        dir.write("same", "ours\n");
        fs::remove_file(dir.0.join("deleted")).unwrap();
        dir.write("changed", "ours\n");
        dir.write("new", "ours\n");
        dir.write("newdir/file", "ours");
        let outside = Dir::new();
        outside.write("file", "outside");
        fs::remove_dir_all(dir.0.join("dir")).unwrap();
        symlink(&outside.0, dir.0.join("dir")).unwrap();
        fs::remove_file(dir.0.join("typed")).unwrap();
        symlink("same", dir.0.join("typed")).unwrap();
        dir.write("bin", [0, 1, 4]);
        dir.write("equal", "equal");
        let mut before = dir.state("");

        let name = copy.changes_ref();
        let merged = merge(copy);
        assert_eq!(merged.merged, ["build/other", "equal", "ok"]);
        assert_eq!(
            paths(&merged.conflicts),
            [
                ".env",
                "bin",
                "build/out",
                "changed",
                "deleted",
                "dir/file",
                "new",
                "newdir",
                "same",
                "stays",
                "typed"
            ],
        );
        assert!(merged.conflicts[0].1.contains("git ignores it"));
        assert_eq!(dir.read("ok").unwrap(), "OK\n");
        let mut after = dir.state("");
        for path in ["ok", "build/other"] {
            before.remove(&dir.0.join(path));
            after.remove(&dir.0.join(path));
        }
        assert_eq!(after, before);
        assert_eq!(outside.read("file").unwrap(), "outside");

        // All of it can be recovered, also after other turns.
        turn.finish().unwrap();
        for i in 0..3 {
            dir.turn("more", || dir.write("more", i.to_string()));
        }
        assert_eq!(copies(&dir), 0);
        for (path, content) in [(".env", "FAKE=1"), ("same", "theirs\n"), ("ok", "OK\n")] {
            let saved = shadow(&dir, &["show", &format!("{name}:{path}")]).unwrap();
            assert_eq!(saved, content);
        }
        let patch = shadow(&dir, &["show", &name]).unwrap();
        assert!(
            patch.contains("+theirs") && patch.contains("-stays"),
            "{patch}"
        );
    }

    #[test]
    fn a_turn_that_only_kept_changes_is_not_forgotten_too_soon() {
        let dir = Dir::new();
        dir.write("a", "a");
        let turn = begin(&dir.0, "t").unwrap();
        let copy = WorkCopy::create(&dir.0, "coder-1").unwrap();
        let name = copy.changes_ref();
        fs::write(copy.dir().join("a"), "b").unwrap();
        assert!(copy.keep().unwrap());
        assert_eq!(dir.read("a").unwrap(), "a", "it is not merged");
        turn.finish().unwrap();
        for i in 0..MAX_TURNS + 1 {
            let saved = shadow(&dir, &["show", &format!("{name}:a")]);
            // It goes when the turn does.
            assert_eq!(saved.is_ok(), i < MAX_TURNS, "after {i} turns");
            dir.turn("more", || dir.write("more", i.to_string()));
        }
    }

    #[test]
    fn a_merge_after_the_end_of_the_run_changes_nothing() {
        for turn_is_over in [true, false] {
            let dir = Dir::new();
            dir.write("a", "a");
            let turn = begin(&dir.0, "t").unwrap();
            let copy = WorkCopy::create(&dir.0, "coder-1").unwrap();
            let name = copy.changes_ref();
            fs::write(copy.dir().join("a"), "b").unwrap();
            let alive = Arc::new(());
            let watch = Arc::downgrade(&alive);
            let _turn = if turn_is_over {
                turn.finish().unwrap();
                None
            } else {
                drop(alive);
                Some(turn)
            };
            assert!(copy.merge(&watch).unwrap_err().contains("cancelled"));
            assert_eq!(dir.read("a").unwrap(), "a");
            let saved = shadow(&dir, &["show", &format!("{name}:a")]);
            assert_eq!(saved.unwrap(), "b");
        }
    }

    #[tokio::test]
    async fn a_dropped_copy_is_saved_and_removed() {
        let dir = Dir::new();
        dir.write("a", "a");
        let _turn = begin(&dir.0, "t").unwrap();
        let copy = WorkCopy::create(&dir.0, "coder-1").unwrap();
        let name = copy.changes_ref();
        fs::write(copy.dir().join("a"), "b").unwrap();
        drop(copy);
        wait_for_dropped().await;
        assert_eq!(copies(&dir), 0);
        let saved = shadow(&dir, &["show", &format!("{name}:a")]);
        assert_eq!(saved.unwrap(), "b");
        assert_eq!(dir.read("a").unwrap(), "a");
    }

    #[test]
    fn what_a_crash_left_is_saved_by_the_next_turn() {
        let dir = Dir::new();
        dir.write("a", "a");
        dir.write("b", "b");
        let turn = begin(&dir.0, "t").unwrap();
        let crash = |mut copy: WorkCopy| {
            copy.done = true;
            (copy.changes_ref(), copy.dir())
        };
        let copy = WorkCopy::create(&dir.0, "coder-1").unwrap();
        fs::write(copy.dir().join("a"), "changed").unwrap();
        // The index only saves time.
        fs::write(copy.index(), "damaged").unwrap();
        let (changed, _) = crash(copy);
        let (unchanged, _) = crash(WorkCopy::create(&dir.0, "coder-2").unwrap());
        // Crashed while it was copied, and while it was removed: the missing file must
        // not look deleted.
        let (unfinished, path) = crash(WorkCopy::create(&dir.0, "coder-3").unwrap());
        fs::remove_file(path.join("a")).unwrap();
        fs::rename(&path, path.with_extension("new")).unwrap();
        let (removed, path) = crash(WorkCopy::create(&dir.0, "coder-4").unwrap());
        fs::remove_file(path.join("a")).unwrap();
        fs::rename(&path, path.with_extension("trash")).unwrap();

        // Not while the run may still be alive, as in another process.
        recover(&Store::open(&dir.0).unwrap());
        assert_eq!(copies(&dir), 8);
        dir.crash(turn);
        dir.turn("next", || ());
        assert_eq!(copies(&dir), 0);
        let refs = shadow(&dir, &["for-each-ref", "--format=%(refname)"]).unwrap();
        assert!(refs.lines().any(|line| line == changed), "{refs}");
        for name in [unchanged, unfinished, removed] {
            assert!(!refs.contains(&name), "{name}\n{refs}");
        }
        assert!(!refs.contains("-base"), "{refs}");
        let saved = shadow(&dir, &["show", &format!("{changed}:a")]);
        assert_eq!(saved.unwrap(), "changed");
        assert_eq!(dir.read("a").unwrap(), "a");
    }

    #[test]
    fn copies_stay_out_of_sight() {
        let dir = Dir::new();
        dir.user_git("", &["init", "-q"]);
        dir.write("a", "needle");
        dir.user_git("", &["add", "a"]);
        dir.user_git("", &["commit", "-q", "-m", "one"]);
        let status = || dir.user_git("", &["status", "--porcelain", "-uall"]);
        let turn = begin(&dir.0, "t").unwrap();
        let copy = WorkCopy::create(&dir.0, "coder-1").unwrap();
        fs::write(copy.dir().join("new"), "needle").unwrap();
        assert_eq!(status(), "");
        turn.finish().unwrap();
        assert!(diff(&dir.0).unwrap().contains("changed no files"));
        assert!(copy.keep().unwrap());
        assert_eq!(status(), "");
        assert_eq!(dir.user_git("", &["for-each-ref"]).lines().count(), 1);
    }

    #[test]
    fn a_workspace_inside_a_repository_can_be_copied() {
        let dir = Dir::new();
        dir.user_git("", &["init", "-q"]);
        dir.write(".gitignore", "*.log\n");
        dir.write("ws/a", "a");
        dir.write("ws/x.log", "log");
        dir.write("other", "other");
        let ws = dir.0.join("ws");
        let turn = begin(&ws, "t").unwrap();
        let copy = WorkCopy::create(&ws, "coder-1").unwrap();
        let mut names: Vec<_> = fs::read_dir(copy.dir()).unwrap().flatten().collect();
        assert_eq!(names.pop().unwrap().file_name(), "a");
        assert!(names.is_empty());
        fs::write(copy.dir().join("a"), "b").unwrap();
        fs::write(copy.dir().join("x.log"), "fake").unwrap();
        fs::write(copy.dir().join("y.log"), "new").unwrap();
        let merged = merge(copy);
        assert_eq!(merged.merged, ["a", "y.log"]);
        assert_eq!(paths(&merged.conflicts), ["x.log"]);
        turn.finish().unwrap();
        assert_eq!(dir.read("ws/a").unwrap(), "b");
        assert_eq!(dir.read("ws/x.log").unwrap(), "log");
        undo(&ws, false).unwrap();
        assert_eq!(dir.read("ws/a").unwrap(), "a");
        assert_eq!(dir.read("ws/y.log"), None);
    }

    #[test]
    fn a_file_that_changes_during_the_merge_is_not_overwritten() {
        let dir = Dir::new();
        dir.write("a", "old");
        let _turn = begin(&dir.0, "t").unwrap();
        let turn = with_live(&dir.0, |live| live.open).unwrap();
        let store = Store::open(&dir.0).unwrap();
        let file = |text: &str| Node::File {
            bytes: text.into(),
            exec: false,
        };
        for (path, before, after) in [
            ("a", file("planned"), file("theirs")),
            ("a", file("planned"), Node::Absent),
            ("a", file("planned"), Node::Link(b"x".into())),
            ("a", Node::Absent, file("theirs")),
            ("a", Node::Absent, Node::Link(b"x".into())),
        ] {
            let path = path.into();
            let step = Step {
                path,
                before,
                after,
            };
            assert!(store.apply(turn, &step).is_err());
            assert_eq!(dir.read("a").unwrap(), "old");
        }
        assert_eq!(dir.state("").len(), 2, "no temporary files are left");
    }

    #[test]
    fn without_a_checkpoint_there_is_no_copy() {
        let dir = Dir::new();
        dir.write("a", "a");
        let error = WorkCopy::create(&dir.0, "coder-1").unwrap_err();
        assert!(error.contains("no checkpoint"), "{error}");
        assert!(!dir.0.join(".codey").exists());
        assert!(WorkCopy::create(&dirs::home_dir().unwrap(), "coder-1").is_err());
    }
}
