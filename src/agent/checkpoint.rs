//! Per-turn snapshots of the workspace, kept in a separate git repository at
//! `.codey/history/git`, and the `/undo` and `/diff` built on them.
//!
//! A turn has a start and an end commit. Their trees hold paths relative to the
//! workspace. The user's own repository is never written to.
//!
//! The same repository gives subagents their own copies of the workspace; see [`copy`].
//!
//! Everything here blocks on git and the file system, except [`begin_turn`],
//! [`end_turn`] and [`before_write`], which move that work to a blocking thread.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, Metadata, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::{AgentEvent, EventSink};

pub mod copy;

pub(super) const HISTORY_DIR: &str = ".codey/history";
const MAX_TURNS: usize = if cfg!(test) { 5 } else { 50 };
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
const LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_NAMES: usize = 10;
const NO_MODE: &str = "000000";
const GITLINK_MODE: &str = "160000";

/// Rewritten before every use, so nothing else can add settings to it.
const GIT_CONFIG: &str = "\
[core]
\trepositoryformatversion = 0
\tbare = false
\tfilemode = true
\tsymlinks = true
\tautocrlf = false
\tsafecrlf = false
\tfsmonitor = false
\tuntrackedCache = false
\tquotePath = false
\tprotectNTFS = false
\tprotectHFS = false
\tlogAllRefUpdates = false
\thooksPath = /dev/null
\texcludesFile = /dev/null
\tattributesFile = /dev/null
[user]
\tname = Codey
\temail = codey@localhost
[commit]
\tgpgSign = false
[gc]
\tpruneExpire = 1.day.ago
";

/// Outranks every `.gitattributes`, so file bytes are stored as they are.
const GIT_ATTRIBUTES: &str = "* -text !eol -ident -filter !working-tree-encoding !diff\n";

#[derive(Debug, Default, Serialize, Deserialize)]
struct Record {
    /// First line of the user's message.
    label: String,
    /// Nanoseconds since the Unix epoch, taken before the start snapshot.
    started: u64,
    start: Option<String>,
    /// `None` while the turn runs, and after a run that never got to finish.
    /// Equal to `start` when no snapshotted file changed.
    end: Option<String>,
    /// Why there is no snapshot of this turn.
    unavailable: Option<String>,
    /// Paths that existed at the start but aren't in its snapshot, such as
    /// ignored files. Directories end in `/`.
    unknown: BTreeSet<String>,
    empty_dirs: BTreeSet<String>,
    nested_repos: BTreeSet<String>,
    /// Files written by the file tools whose earlier state is known.
    recorded: BTreeSet<String>,
    /// Paths the turn changed, or may have, that undo won't touch.
    left: BTreeSet<String>,
    /// Undone, or reported as impossible to undo.
    done: bool,
    /// Subagents of the turn whose changes were kept instead of merged.
    #[serde(default)]
    kept: BTreeSet<String>,
}

struct Change {
    old_mode: String,
    old_oid: String,
    new_mode: String,
    new_oid: String,
}

type Changes = BTreeMap<PathBuf, Change>;

/// What this process knows about a workspace.
#[derive(Default)]
struct Live {
    open: Option<u64>,
    /// Writes the hook couldn't record.
    missed: BTreeSet<String>,
    /// Set when the last turn has no snapshot and that couldn't be saved either.
    failed: Option<String>,
}

static LIVE: Mutex<Option<HashMap<PathBuf, Live>>> = Mutex::new(None);

fn with_live<T>(workspace: &Path, f: impl FnOnce(&mut Live) -> T) -> T {
    let mut live: MutexGuard<_> = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
    f(live
        .get_or_insert_default()
        .entry(workspace.to_path_buf())
        .or_default())
}

/// A turn in progress. Dropping it, as cancelling a run does, takes the end
/// snapshot on another thread.
pub struct Turn {
    workspace: PathBuf,
    id: u64,
    /// Locked while the turn runs, so other processes can tell it from a dead one.
    lock: Option<File>,
}

impl Turn {
    /// Takes the end snapshot.
    pub fn finish(mut self) -> Result<(), String> {
        let result = close_turn(&self.workspace, self.id);
        self.release();
        result
    }

    fn release(&mut self) -> bool {
        with_live(&self.workspace, |live| {
            if live.open == Some(self.id) {
                live.open = None;
            }
        });
        // Unlock rather than just close: a child process being spawned right now
        // may hold a copy of the handle for a moment.
        self.lock.take().map(|lock| lock.unlock()).is_some()
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if self.release() {
            let (workspace, id) = (self.workspace.clone(), self.id);
            // If this fails, the snapshot is taken when it is first needed.
            std::thread::spawn(move || close_turn(&workspace, id));
        }
    }
}

/// Starts a turn, or tells the user that it can't be undone.
pub async fn begin_turn(workspace: &Path, label: &str, events: &EventSink) -> Option<Turn> {
    let (workspace, label) = (workspace.to_path_buf(), label.to_string());
    match blocking(move || begin(&workspace, &label)).await {
        Ok(turn) => Some(turn),
        Err(reason) => {
            let _ = events.send(AgentEvent::Notice(format!(
                "This turn can't be undone: {reason}."
            )));
            None
        }
    }
}

pub async fn end_turn(turn: Option<Turn>, events: &EventSink) {
    let Some(turn) = turn else { return };
    if let Err(reason) = blocking(move || turn.finish()).await {
        let _ = events.send(AgentEvent::Notice(format!(
            "The checkpoint at the end of this turn failed, so /undo may not work: {reason}."
        )));
    }
}

/// Call before a file tool writes to `target`, with its parent directory in place.
/// Saves what the start snapshot lacks. Does nothing when no turn is open.
pub async fn before_write(workspace: &Path, target: &Path) {
    let Ok(workspace) = workspace.canonicalize() else {
        return;
    };
    let Some(id) = with_live(&workspace, |live| live.open) else {
        return;
    };
    let target = target.to_path_buf();
    let _ = blocking(move || {
        record_write(&workspace, id, &target).inspect_err(|_| {
            with_live(&workspace, |live| live.missed.insert(printable(&target)));
        })
    })
    .await;
}

pub(super) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(format!("checkpoint task failed: {e}")))
}

/// Takes the start snapshot of a new turn. `label` is the user's message.
pub fn begin(workspace: &Path, label: &str) -> Result<Turn, String> {
    let workspace = supported(workspace)?;
    let mut line = label.trim().lines().next().unwrap_or("").to_string();
    if line.chars().count() > 60 {
        line = line.chars().take(60).chain(['…']).collect();
    }
    let result = begin_labelled(&workspace, &line);
    with_live(&workspace, |live| {
        live.failed = None;
        live.missed.clear();
        match &result {
            Ok(turn) => live.open = Some(turn.id),
            Err((reason, saved)) => {
                live.open = None;
                live.failed = (!saved).then(|| reason.clone());
            }
        }
    });
    result.map_err(|(reason, _)| reason)
}

/// On failure, also returns whether the history says that this turn has no snapshot.
fn begin_labelled(workspace: &Path, label: &str) -> Result<Turn, (String, bool)> {
    let store = Store::open(workspace).map_err(|e| (e, false))?;
    let ids = store.ids();
    let id = ids.last().map_or(1, |last| last + 1);
    let mut record = Record {
        label: label.to_string(),
        started: now(),
        ..Record::default()
    };

    // Before anything is pruned: the copies may hold what a crash left unsaved.
    copy::recover(&store);

    let attempt = (|| -> Result<File, String> {
        for &old in &ids {
            let mut old_record = store.load(old);
            if old_record.is_open() && !store.is_live(old) {
                if let Err(reason) = store.close(old, &mut old_record) {
                    old_record.start = None;
                    old_record.unavailable = Some(reason);
                    store.save(old, &old_record)?;
                }
            }
        }
        record.nested_repos = store.update_index()?;
        (record.unknown, record.empty_dirs) = store.unseen()?;
        store.index_from_shared()?;
        let tree = store.write_tree()?;
        record.start = Some(store.commit(id, "start", &tree, None)?);
        let lock = File::create(store.turn_file(id, "live")).map_err(|e| e.to_string())?;
        lock.try_lock().map_err(|e| e.to_string())?;
        store.save(id, &record)?;
        Ok(lock)
    })();

    match attempt {
        Ok(lock) => {
            store.prune();
            Ok(Turn {
                workspace: workspace.to_path_buf(),
                id,
                lock: Some(lock),
            })
        }
        Err(reason) => {
            record.start = None;
            record.unavailable = Some(reason.clone());
            let saved = store.save(id, &record).is_ok();
            Err((reason, saved))
        }
    }
}

fn close_turn(workspace: &Path, id: u64) -> Result<(), String> {
    if !workspace.join(HISTORY_DIR).is_dir() {
        let reason = "its history was deleted".to_string();
        with_live(workspace, |live| live.failed = Some(reason.clone()));
        return Err(reason);
    }
    let store = Store::open(workspace)?;
    if !store.turn_file(id, "json").exists() {
        return Err("its history was deleted".into());
    }
    let mut record = store.load(id);
    if record.is_open() {
        store.close(id, &mut record)?;
    }
    Ok(())
}

fn record_write(workspace: &Path, id: u64, target: &Path) -> Result<(), String> {
    record_write_in(&Store::open(workspace)?, id, target)
}

fn record_write_in(store: &Store, id: u64, target: &Path) -> Result<(), String> {
    let workspace = &store.workspace;
    let mut record = store.load(id);
    let Some(start) = record.start.clone().filter(|_| record.is_open()) else {
        return Err("the turn has no start snapshot".into());
    };

    let real = real_path(target).ok_or("the path can't be resolved")?;
    let relative = real
        .strip_prefix(workspace)
        .ok()
        .filter(|p| !p.starts_with(HISTORY_DIR) && !in_git_dir(p));
    let Some(relative) = relative else {
        record.left.insert(printable(&real));
        return store.save(id, &record);
    };
    let key = key(relative);
    if record.recorded.contains(&key) {
        return Ok(());
    }

    if covers(&record.unknown, relative) {
        match fs::symlink_metadata(&real) {
            // Changed or deleted earlier in this turn, so its first state is gone.
            Ok(meta) if modified(&meta) >= record.started => {
                record.left.insert(key);
                return store.save(id, &record);
            }
            Err(_) if record.unknown.contains(&key) => {
                record.left.insert(key);
                return store.save(id, &record);
            }
            Ok(_) => {
                store.index_from_tree(&start)?;
                store.track([relative])?;
                let tree = store.write_tree()?;
                record.start = Some(store.commit(id, "start", &tree, None)?);
            }
            Err(_) => {}
        }
    }
    record.recorded.insert(key);
    store.save(id, &record)
}

/// The result of a successful [`undo`].
#[derive(Debug)]
pub struct Undone {
    /// The start of the user's message for the turn that was undone.
    pub label: String,
    pub message: String,
}

/// Reverts the files changed by the latest turn that isn't undone yet. If some of
/// them changed again afterwards, it refuses unless `force` is set. Nothing was
/// reverted, or not everything, when this returns an error.
pub fn undo(workspace: &Path, force: bool) -> Result<Undone, String> {
    let workspace = &supported(workspace)?;
    let again = "Run /undo again to undo the turn before it.";
    if let Some(reason) = with_live(workspace, |live| live.failed.take()) {
        return Err(format!(
            "The last turn can't be undone: {reason}. {again} Nothing was changed."
        ));
    }
    if !workspace.join(HISTORY_DIR).is_dir() {
        return Err("Nothing to undo.".into());
    }
    let store = Store::open(workspace)?;
    store.refuse_if_live()?;

    for id in store.ids().into_iter().rev() {
        let mut record = store.load(id);
        if record.done {
            continue;
        }
        if record.is_open() {
            store.close(id, &mut record)?;
        }
        let problem = match (&record.unavailable, &record.start, &record.end) {
            (None, Some(start), Some(end)) if start != end => {
                let (start, end) = (start.clone(), end.clone());
                return store.undo_turn(id, record, &start, &end, force);
            }
            (Some(reason), ..) => format!("can't be undone: {reason}."),
            _ if record.left.is_empty() => continue,
            _ => format!("changed nothing that can be undone.{}", limits(&record)),
        };
        record.done = true;
        store.save(id, &record)?;
        return Err(format!(
            "The turn \"{}\" {problem}\n{again} Nothing was changed.",
            record.label
        ));
    }
    Err("Nothing to undo.".into())
}

/// Describes what the latest turn that isn't undone changed: the files with their
/// line counts, then the whole patch.
pub fn diff(workspace: &Path) -> Result<String, String> {
    let workspace = &supported(workspace)?;
    if let Some(reason) = with_live(workspace, |live| live.failed.clone()) {
        return Err(format!("There is no diff for the last turn: {reason}."));
    }
    if !workspace.join(HISTORY_DIR).is_dir() {
        return Err("No turns recorded here.".into());
    }
    let store = Store::open(workspace)?;
    store.refuse_if_live()?;

    for id in store.ids().into_iter().rev() {
        let mut record = store.load(id);
        if record.done {
            continue;
        }
        if record.is_open() {
            store.close(id, &mut record)?;
        }
        let label = &record.label;
        let (start, end) = match (&record.unavailable, &record.start, &record.end) {
            (None, Some(start), Some(end)) => (start, end),
            (reason, ..) => {
                let reason = reason.as_deref().unwrap_or("it has no snapshot");
                return Err(format!("There is no diff for \"{label}\": {reason}."));
            }
        };
        if start == end {
            return Ok(format!(
                "The turn \"{label}\" changed no files.{}",
                limits(&record)
            ));
        }
        let show = |format: &[&str]| {
            let mut args = vec!["diff-tree", "-r", "-M", "--no-ext-diff", "--no-textconv"];
            args.extend(format);
            args.extend([start.as_str(), end.as_str()]);
            store
                .git(&args)
                .map(|out| String::from_utf8_lossy(&out).into_owned())
        };
        let mut out = format!("Changes from \"{label}\":\n");
        for line in show(&["--numstat"])?.lines() {
            let mut fields = line.splitn(3, '\t');
            let mut next = || fields.next().unwrap_or("");
            let (added, removed, name) = (next(), next(), next());
            if added == "-" {
                out.push_str(&format!("  binary  {name}\n"));
            } else {
                out.push_str(&format!("  +{added} -{removed}  {name}\n"));
            }
        }
        out.push_str(limits(&record).trim_start());
        out.push('\n');
        out.push_str(&show(&["-p"])?);
        return Ok(out);
    }
    Err("No turns recorded here, or all of them are undone.".into())
}

impl Record {
    fn is_open(&self) -> bool {
        self.start.is_some() && self.end.is_none()
    }
}

/// The shadow repository, locked against other threads and processes.
struct Store {
    workspace: PathBuf,
    /// The git work tree: the workspace, or the repository around it, so that
    /// `.gitignore` files above the workspace count too.
    root: PathBuf,
    /// The workspace's path inside `root`, empty or ending in `/`.
    prefix: String,
    git_dir: PathBuf,
    lock: File,
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

impl Store {
    /// `workspace` must be canonical.
    fn open(workspace: &Path) -> Result<Self, String> {
        let history = workspace.join(HISTORY_DIR);
        let git_dir = history.join("git");
        let failed = |e: std::io::Error| format!("could not prepare {HISTORY_DIR}: {e}");
        for dir in [
            history.clone(),
            history.join("turns"),
            git_dir.clone(),
            git_dir.join("objects"),
            git_dir.join("refs"),
            git_dir.join("info"),
            history.join(copy::COPIES),
        ] {
            fs::create_dir_all(&dir).map_err(failed)?;
            // A link could lead to the user's repository or another workspace.
            if dir.canonicalize().map_err(failed)? != dir {
                return Err(format!("{HISTORY_DIR} contains a symbolic link"));
            }
        }
        write_file(&history.join(".gitignore"), "*\n").map_err(failed)?;
        // It holds copies of private files.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&history, fs::Permissions::from_mode(0o700)).map_err(failed)?;
        }

        let lock = File::create(history.join("lock")).map_err(failed)?;
        let deadline = Instant::now() + LOCK_TIMEOUT;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err("another checkpoint is still being saved".into())
                }
                Err(TryLockError::Error(e)) => return Err(failed(e)),
            }
        }

        write_file(&git_dir.join("HEAD"), "ref: refs/heads/main\n").map_err(failed)?;
        write_file(&git_dir.join("config"), GIT_CONFIG).map_err(failed)?;
        write_file(&git_dir.join("info/attributes"), GIT_ATTRIBUTES).map_err(failed)?;
        write_file(
            &git_dir.join("info/exclude"),
            &format!("**/{HISTORY_DIR}/\n"),
        )
        .map_err(failed)?;
        // Git would take its settings from the directory this file names.
        let _ = fs::remove_file(git_dir.join("commondir"));
        // Left behind when git was killed. We hold the lock, so nobody uses them.
        for name in ["index.lock", "scratch.lock"] {
            let _ = fs::remove_file(git_dir.join(name));
        }

        let mut store = Self {
            workspace: workspace.to_path_buf(),
            root: workspace.to_path_buf(),
            prefix: String::new(),
            git_dir,
            lock,
        };
        let outer = workspace
            .ancestors()
            .find(|dir| fs::symlink_metadata(dir.join(".git")).is_ok());
        if let Some(root) = outer.filter(|root| *root != workspace) {
            store.root = root.to_path_buf();
            let (ignored, ..) = store.run(&["check-ignore", "-q", "--no-index", "."], None, &[])?;
            if ignored == 0 {
                store.root = workspace.to_path_buf();
            } else {
                let inner = workspace.strip_prefix(root).ok().and_then(Path::to_str);
                store.prefix = format!("{}/", inner.ok_or("its path is not valid UTF-8")?);
            }
        }
        Ok(store)
    }

    /// Runs git and returns its exit code, output and errors.
    fn run(
        &self,
        args: &[&str],
        index: Option<&Path>,
        input: &[u8],
    ) -> Result<(i32, Vec<u8>, String), String> {
        self.run_in(&self.root, &self.workspace, args, index, input)
    }

    /// The same for another work tree and current directory.
    fn run_in(
        &self,
        work_tree: &Path,
        current_dir: &Path,
        args: &[&str],
        index: Option<&Path>,
        input: &[u8],
    ) -> Result<(i32, Vec<u8>, String), String> {
        let mut command = Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name.as_encoded_bytes().starts_with(b"GIT_") {
                command.env_remove(name);
            }
        }
        command
            .arg("--git-dir")
            .arg(&self.git_dir)
            .arg("--work-tree")
            .arg(work_tree)
            .args(args)
            .current_dir(current_dir)
            // Keep the user's and the system's settings out, in old versions of git too.
            .env("HOME", &self.git_dir)
            .env("XDG_CONFIG_HOME", &self.git_dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(index) = index {
            command.env("GIT_INDEX_FILE", index);
        }
        let mut child = command.spawn().map_err(|e| match e.kind() {
            ErrorKind::NotFound => "git was not found".to_string(),
            _ => format!("could not run git: {e}"),
        })?;

        let (stdin, stdout, stderr) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let status = std::thread::scope(|scope| {
            scope.spawn(move || stdin.map(|mut pipe| pipe.write_all(input)));
            let stdout = scope.spawn(move || read_all(stdout));
            let stderr = scope.spawn(move || read_all(stderr));
            let deadline = Instant::now() + GIT_TIMEOUT;
            let mut pause = Duration::from_micros(500);
            let status = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Ok(status),
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(pause);
                        pause = (pause * 2).min(Duration::from_millis(20));
                    }
                    Ok(None) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(format!(
                            "git took longer than {} seconds",
                            GIT_TIMEOUT.as_secs()
                        ));
                    }
                    Err(e) => break Err(format!("could not run git: {e}")),
                }
            };
            let stdout = stdout.join().unwrap_or_default();
            let stderr = stderr.join().unwrap_or_default();
            status.map(|status| (status, stdout, stderr))
        });
        let (status, stdout, stderr) = status?;
        let stderr = String::from_utf8_lossy(&stderr).into_owned();
        Ok((status.code().unwrap_or(-1), stdout, stderr))
    }

    /// Runs git on the shared index and requires success.
    fn git(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        check(args, self.run(args, None, &[])?)
    }

    /// Runs git on the scratch index and requires success.
    fn scratch(&self, args: &[&str], input: &[u8]) -> Result<Vec<u8>, String> {
        check(args, self.run(args, Some(&self.scratch_index()), input)?)
    }

    fn scratch_index(&self) -> PathBuf {
        self.git_dir.join("scratch")
    }

    /// Brings the shared index in line with every file that isn't ignored, and
    /// returns the nested repositories, which it leaves out. The index stays
    /// between turns so that git only reads files that changed.
    fn update_index(&self) -> Result<BTreeSet<String>, String> {
        let add = ["add", "-A", "--ignore-errors", "."];
        // Exit code 1 means that some files couldn't be read. `unseen` finds those.
        let mut result = self.run(&add, None, &[])?;
        if !matches!(result.0, 0 | 1) {
            // The index is only a cache, so replace a damaged one.
            let _ = fs::remove_file(self.git_dir.join("index"));
            result = self.run(&add, None, &[])?;
        }
        if result.0 != 1 {
            check(&add, result)?;
        }

        let mut remove = self.git(&["ls-files", "-z", "-c", "-i", "--exclude-standard"])?;
        let mut nested = BTreeSet::new();
        for entry in split_nul(&self.git(&["ls-files", "-z", "-s"])?) {
            if entry.starts_with(GITLINK_MODE.as_bytes()) {
                let path = entry.splitn(2, |b| *b == b'\t').nth(1).unwrap_or_default();
                nested.insert(String::from_utf8_lossy(path).into_owned() + "/");
                remove.extend_from_slice(path);
                remove.push(0);
            }
        }
        if !remove.is_empty() {
            let args = ["update-index", "--force-remove", "-z", "--stdin"];
            check(&args, self.run(&args, None, &remove)?)?;
        }
        Ok(nested)
    }

    /// Paths missing from the shared index: first ignored files, nested
    /// repositories and anything unreadable, then empty directories.
    fn unseen(&self) -> Result<(BTreeSet<String>, BTreeSet<String>), String> {
        let args = [
            "status",
            "--porcelain",
            "-z",
            "--no-renames",
            "--untracked-files=all",
            "--ignored=matching",
            ".",
        ];
        let (code, stdout, stderr) = self.run(&args, None, &[])?;
        let unreadable: Vec<Vec<u8>> = stderr
            .lines()
            .filter_map(|line| {
                line.split_once("could not open directory '")?
                    .1
                    .rsplit_once('\'')
            })
            .map(|(path, _)| path.as_bytes().to_vec())
            .collect();
        let stdout = check(&args, (code, stdout, stderr))?;
        let entries = split_nul(&stdout)
            .filter(|entry| entry.len() > 3 && entry[1] != b' ')
            .map(|entry| &entry[3..]);

        // `status` prints paths relative to the root of the work tree.
        let unknown = entries
            .chain(unreadable.iter().map(Vec::as_slice))
            .filter_map(|path| path.strip_prefix(self.prefix.as_bytes()))
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .filter(|path| !Path::new(path).starts_with(HISTORY_DIR))
            .collect();

        let args = ["ls-files", "-z", "-o", "--exclude-standard", "--directory"];
        let empty = split_nul(&self.git(&args)?)
            .filter(|path| path.ends_with(b"/"))
            .filter(|path| holds_only_dirs(&self.workspace.join(path_from(path))))
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect();
        Ok((unknown, empty))
    }

    fn index_from_shared(&self) -> Result<(), String> {
        let shared = self.git_dir.join("index");
        if !shared.exists() {
            // Nothing was ever added.
            let _ = fs::remove_file(self.scratch_index());
            return Ok(());
        }
        let copy = || {
            fs::copy(&shared, self.scratch_index())?;
            // Git compares this time with file times to spot entries it can't trust.
            let time = fs::metadata(&shared)?.modified()?;
            File::options()
                .write(true)
                .open(self.scratch_index())?
                .set_modified(time)
        };
        copy().map_err(|e| format!("could not copy the index: {e}"))
    }

    fn index_from_tree(&self, tree: &str) -> Result<(), String> {
        let _ = fs::remove_file(self.scratch_index());
        let prefix = format!("--prefix={}", self.prefix);
        let mut args = vec!["read-tree"];
        if !self.prefix.is_empty() {
            args.push(&prefix);
        }
        args.push(tree);
        self.scratch(&args, &[]).map(drop)
    }

    /// Makes the scratch index match the disk for these paths, ignored or not.
    fn track<'a>(&self, paths: impl IntoIterator<Item = &'a Path>) -> Result<(), String> {
        let (mut present, mut absent) = (Vec::new(), Vec::new());
        for path in paths {
            let on_disk = self
                .metadata(path)
                .is_some_and(|meta| meta.is_file() || meta.is_symlink());
            let list = if on_disk { &mut present } else { &mut absent };
            list.extend_from_slice(path.as_os_str().as_encoded_bytes());
            list.push(0);
        }
        if !absent.is_empty() {
            let args = ["update-index", "--force-remove", "-z", "--stdin"];
            self.scratch(&args, &absent)?;
        }
        if !present.is_empty() {
            let args = ["update-index", "--add", "--replace", "-z", "--stdin"];
            self.scratch(&args, &present)?;
        }
        Ok(())
    }

    /// Writes the workspace's part of the scratch index as a tree.
    fn write_tree(&self) -> Result<String, String> {
        if self.prefix.is_empty() {
            return self.scratch(&["write-tree"], &[]).and_then(oid);
        }
        if self.scratch(&["ls-files", "-z"], &[])?.is_empty() {
            let args = ["hash-object", "-t", "tree", "-w", "--stdin"];
            return self.scratch(&args, &[]).and_then(oid);
        }
        let prefix = format!("--prefix={}", self.prefix);
        self.scratch(&["write-tree", &prefix], &[]).and_then(oid)
    }

    /// Commits a tree and keeps it alive under a ref for as long as the turn exists.
    fn commit(
        &self,
        id: u64,
        name: &str,
        tree: &str,
        parent: Option<&str>,
    ) -> Result<String, String> {
        let message = format!("turn {id} {name}");
        let mut args = vec!["commit-tree", "-m", &message];
        if let Some(parent) = parent {
            args.extend(["-p", parent]);
        }
        args.push(tree);
        let commit = self.git(&args).and_then(oid)?;
        self.git(&["update-ref", &turn_ref(id, name), &commit])?;
        Ok(commit)
    }

    /// Paths that differ between two trees or commits.
    fn changes(&self, old: &str, new: &str) -> Result<Changes, String> {
        let out = self.git(&["diff-tree", "-r", "-z", "--raw", "--no-renames", old, new])?;
        let mut fields = split_nul(&out);
        let mut changes = Changes::new();
        while let (Some(info), Some(path)) = (fields.next(), fields.next()) {
            let info = String::from_utf8_lossy(info);
            let info: Vec<&str> = info.trim_start_matches(':').split(' ').collect();
            let [old_mode, new_mode, old_oid, new_oid, ..] = info[..] else {
                return Err("unexpected output from git diff-tree".into());
            };
            changes.insert(
                path_from(path),
                Change {
                    old_mode: old_mode.into(),
                    old_oid: old_oid.into(),
                    new_mode: new_mode.into(),
                    new_oid: new_oid.into(),
                },
            );
        }
        Ok(changes)
    }

    /// Takes a turn's end snapshot. It leaves out, and lists in `left`, every
    /// change that can't be told from something that was there before the turn.
    fn close(&self, id: u64, record: &mut Record) -> Result<(), String> {
        let start = record.start.clone().ok_or("the turn has no start")?;
        self.update_index()?;
        let (unseen_now, _) = self.unseen()?;
        self.index_from_shared()?;

        // Files that the turn made ignored, or moved into a nested repository,
        // look deleted. Take their state from the disk.
        let mut follow: BTreeSet<PathBuf> = record.recorded.iter().map(PathBuf::from).collect();
        let changes = self.changes(&start, &self.write_tree()?)?;
        follow.extend(changes.into_keys());
        self.track(follow.iter().map(PathBuf::as_path))?;

        let mut unclear = Vec::new();
        for (path, change) in self.changes(&start, &self.write_tree()?)? {
            let key = key(&path);
            if covers(&record.unknown, &path) && !record.recorded.contains(&key) {
                unclear.extend(format!("{} {}\t", change.old_mode, change.old_oid).bytes());
                unclear.extend_from_slice(self.prefix.as_bytes());
                unclear.extend_from_slice(path.as_os_str().as_encoded_bytes());
                unclear.push(0);
                record.left.insert(key);
            }
        }
        if !unclear.is_empty() {
            self.scratch(&["update-index", "-z", "--index-info"], &unclear)?;
        }

        for name in &record.unknown {
            let changed = || match fs::symlink_metadata(self.workspace.join(name)) {
                Ok(meta) => modified(&meta) >= record.started,
                Err(_) => true,
            };
            if !name.ends_with('/') && !record.recorded.contains(name) && changed() {
                record.left.insert(name.clone());
            }
        }
        for name in unseen_now {
            let path = Path::new(&name);
            if !covers(&record.unknown, path) && !follow.contains(path) {
                record.left.insert(name);
            }
        }
        record.left.extend(with_live(&self.workspace, |live| {
            std::mem::take(&mut live.missed)
        }));

        let tree = self.write_tree()?;
        record.end = Some(if self.changes(&start, &tree)?.is_empty() {
            start
        } else {
            self.commit(id, "end", &tree, Some(&start))?
        });
        self.save(id, record)
    }

    fn undo_turn(
        &self,
        id: u64,
        mut record: Record,
        start: &str,
        end: &str,
        force: bool,
    ) -> Result<Undone, String> {
        let turn = self.changes(start, end)?;
        self.update_index()?;
        self.index_from_shared()?;
        self.track(turn.keys().map(PathBuf::as_path))?;
        let current = self.write_tree()?;

        // Files already back in their old state need nothing.
        let mut pending = self.changes(start, &current)?;
        pending.retain(|path, _| turn.contains_key(path));
        let changed_since = self.changes(end, &current)?;
        let conflicts: Vec<&PathBuf> = pending
            .keys()
            .filter(|path| changed_since.contains_key(*path))
            .collect();
        if !conflicts.is_empty() && !force {
            return Err(format!(
                "Not undone: {} changed after the turn \"{}\" ended. \
                 Use /undo force to revert anyway.",
                names(conflicts.iter().map(|p| printable(p))),
                record.label
            ));
        }

        let previous = self.git(&["rev-parse", "-q", "--verify", &turn_ref(id, "backup")]);
        let previous = previous.and_then(oid).ok();
        let backup = self.commit(id, "backup", &current, previous.as_deref())?;

        self.restore(start, &pending, &record)?;

        self.index_from_shared()?;
        self.track(pending.keys().map(PathBuf::as_path))?;
        let mut wrong = self.changes(start, &self.write_tree()?)?;
        wrong.retain(|path, _| pending.contains_key(path));
        let saved = format!(
            "The files as they were before this undo are in commit {} of {HISTORY_DIR}/git.",
            &backup[..12]
        );
        if !wrong.is_empty() {
            return Err(format!(
                "Could not restore {}. Something may be in the way, or not writable. \
                 The turn's other files are restored. Run /undo again after fixing it.\n{saved}",
                names(wrong.keys().map(|p| printable(p)))
            ));
        }

        record.done = true;
        self.save(id, &record)?;

        let mut message = format!("Undid the turn \"{}\".", record.label);
        let (deleted, restored): (Vec<_>, Vec<_>) = pending
            .iter()
            .partition(|(_, change)| change.old_mode == NO_MODE);
        for (verb, group) in [("Restored", restored), ("Deleted", deleted)] {
            if !group.is_empty() {
                let list = names(group.iter().map(|(path, _)| printable(path)));
                message.push_str(&format!("\n{verb} {list}."));
            }
        }
        if pending.is_empty() {
            message.push_str("\nIts files were already back as they were.");
        }
        message.push_str(&limits(&record));
        if !conflicts.is_empty() {
            message.push_str(&format!("\n{saved}"));
        }
        Ok(Undone {
            label: record.label,
            message,
        })
    }

    /// Puts files back as they are in `start`. Leaves a file alone if a directory
    /// or link is in its way; the caller checks the result.
    fn restore(&self, start: &str, pending: &Changes, record: &Record) -> Result<(), String> {
        let (delete, write): (Vec<_>, Vec<_>) = pending
            .iter()
            .partition(|(_, change)| change.old_mode == NO_MODE);
        let needed: HashSet<&Path> = write
            .iter()
            .flat_map(|(path, _)| path.ancestors().skip(1))
            .collect();

        for (path, _) in &delete {
            if self.metadata(path).is_some_and(|meta| !meta.is_dir()) {
                let _ = fs::remove_file(self.workspace.join(path));
            }
        }
        for (path, _) in &delete {
            for dir in path.ancestors().skip(1) {
                let keep = dir.as_os_str().is_empty()
                    || needed.contains(dir)
                    || covers(&record.empty_dirs, dir)
                    || covers(&record.unknown, dir)
                    || !self.metadata(dir).is_some_and(|meta| meta.is_dir());
                // Fails, as it should, if the directory still holds something.
                if keep || fs::remove_dir(self.workspace.join(dir)).is_err() {
                    break;
                }
            }
        }

        let mut list = Vec::new();
        let mut permissions = Vec::new();
        for (path, change) in &write {
            let current = self.metadata(path);
            if !self.parents_are_dirs(path) || current.as_ref().is_some_and(Metadata::is_dir) {
                continue;
            }
            list.extend_from_slice(path.as_os_str().as_encoded_bytes());
            list.push(0);
            if let Some(meta) = current.filter(Metadata::is_file) {
                permissions.push((path, change.old_mode.as_str(), meta.permissions()));
            }
        }
        if list.is_empty() {
            return Ok(());
        }
        self.index_from_tree(start)?;
        // Goes on after a file it can't write, so its exit code says too little.
        self.run(
            &["checkout-index", "-f", "-q", "-z", "--stdin"],
            Some(&self.scratch_index()),
            &list,
        )?;
        for (path, mode, old) in permissions {
            keep_permissions(&self.workspace.join(path), mode, old);
        }
        Ok(())
    }

    /// The file at this path, unless the path leaves the workspace or goes
    /// through a link.
    fn metadata(&self, path: &Path) -> Option<Metadata> {
        if !self.parents_are_dirs(path) {
            return None;
        }
        fs::symlink_metadata(self.workspace.join(path)).ok()
    }

    /// Whether every parent of this path is a real directory or doesn't exist.
    fn parents_are_dirs(&self, path: &Path) -> bool {
        path.components().all(|c| matches!(c, Component::Normal(_)))
            && path.ancestors().skip(1).all(|dir| {
                fs::symlink_metadata(self.workspace.join(dir)).map_or_else(
                    |e| e.kind() == ErrorKind::NotFound || e.kind() == ErrorKind::NotADirectory,
                    |meta| meta.is_dir(),
                )
            })
    }

    fn turn_file(&self, id: u64, extension: &str) -> PathBuf {
        self.workspace
            .join(HISTORY_DIR)
            .join(format!("turns/{id:08}.{extension}"))
    }

    /// Turn numbers, oldest first.
    fn ids(&self) -> Vec<u64> {
        let Ok(entries) = fs::read_dir(self.workspace.join(HISTORY_DIR).join("turns")) else {
            return Vec::new();
        };
        let mut ids: Vec<u64> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                name.to_str()?.strip_suffix(".json")?.parse().ok()
            })
            .collect();
        ids.sort_unstable();
        ids
    }

    /// A record that can't be read becomes a turn that can't be undone.
    fn load(&self, id: u64) -> Record {
        let is_oid = |oid: &String| oid.len() >= 40 && oid.bytes().all(|b| b.is_ascii_hexdigit());
        fs::read(self.turn_file(id, "json"))
            .ok()
            .and_then(|json| serde_json::from_slice::<Record>(&json).ok())
            .filter(|r| r.start.iter().chain(&r.end).all(is_oid))
            .unwrap_or_else(|| Record {
                label: format!("number {id}"),
                unavailable: Some("its record is damaged".into()),
                ..Record::default()
            })
    }

    fn save(&self, id: u64, record: &Record) -> Result<(), String> {
        serde_json::to_string(record)
            .map_err(|e| e.to_string())
            .and_then(|json| {
                write_file(&self.turn_file(id, "json"), &json).map_err(|e| e.to_string())
            })
            .map_err(|e| format!("could not save the turn: {e}"))
    }

    /// Whether a run, in this process or another, is still working on the turn.
    fn is_live(&self, id: u64) -> bool {
        File::open(self.turn_file(id, "live")).is_ok_and(|file| match file.try_lock() {
            Err(TryLockError::WouldBlock) => true,
            _ => {
                let _ = file.unlock();
                false
            }
        })
    }

    fn refuse_if_live(&self) -> Result<(), String> {
        if self.ids().into_iter().any(|id| self.is_live(id)) {
            return Err("A run is still active in this workspace. Try again when it ends.".into());
        }
        Ok(())
    }

    /// Forgets turns that changed nothing and turns beyond the limit, but never
    /// the latest. Git deletes what nothing refers to any more, a day later.
    fn prune(&self) {
        let mut ids = self.ids();
        ids.pop();
        let mut kept = 1;
        for id in ids.into_iter().rev() {
            if self.is_live(id) {
                continue;
            }
            let record = self.load(id);
            let empty = record.end.is_some() && record.end == record.start;
            let useless = empty && record.kept.is_empty();
            if kept < MAX_TURNS && !(useless && (record.left.is_empty() || record.done)) {
                kept += 1;
                continue;
            }
            let refs = self.git(&["for-each-ref", "--format=%(refname)", &turn_ref(id, "")]);
            for name in String::from_utf8_lossy(&refs.unwrap_or_default()).lines() {
                let _ = self.git(&["update-ref", "-d", name]);
            }
            let _ = fs::remove_file(self.turn_file(id, "live"));
            let _ = fs::remove_file(self.turn_file(id, "json"));
        }
        // Does nothing until enough objects pile up, then works in the background.
        let _ = self.git(&["gc", "--auto", "--quiet"]);
    }
}

/// Canonicalizes the workspace and rejects places too big to snapshot.
fn supported(workspace: &Path) -> Result<PathBuf, String> {
    let workspace = workspace
        .canonicalize()
        .map_err(|e| format!("could not open the workspace: {e}"))?;
    let home = dirs::home_dir().and_then(|home| home.canonicalize().ok());
    if workspace.parent().is_none() || home.is_some_and(|home| home.starts_with(&workspace)) {
        return Err("checkpoints are off in the home directory and above it".into());
    }
    Ok(workspace)
}

/// What an undo of this turn doesn't cover, as extra lines for a message.
fn limits(record: &Record) -> String {
    let mut out = String::new();
    if !record.left.is_empty() {
        out.push_str(&format!(
            "\nNot covered, so check yourself (ignored, outside the workspace, or possibly \
             older than the turn): {}.",
            names(record.left.iter().map(|name| printable(Path::new(name))))
        ));
    }
    if !record.nested_repos.is_empty() {
        out.push_str(&format!(
            "\nChanges inside nested git repositories are not tracked: {}.",
            names(record.nested_repos.iter().map(|n| printable(Path::new(n))))
        ));
    }
    out
}

fn names(all: impl ExactSizeIterator<Item = String>) -> String {
    let more = all.len().saturating_sub(MAX_NAMES);
    let mut out = all.take(MAX_NAMES).collect::<Vec<_>>().join(", ");
    if more > 0 {
        out.push_str(&format!(" and {more} more"));
    }
    out
}

/// A path for messages, with control characters escaped.
fn printable(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| match c.is_control() {
            true => c.escape_default().to_string(),
            false => c.to_string(),
        })
        .collect()
}

fn key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Whether the set has this path or a directory (ending in `/`) that holds it.
fn covers(set: &BTreeSet<String>, path: &Path) -> bool {
    set.contains(&key(path))
        || path
            .ancestors()
            .any(|dir| set.contains(&format!("{}/", dir.to_string_lossy())))
}

fn in_git_dir(path: &Path) -> bool {
    path.components()
        .any(|c| c.as_os_str().eq_ignore_ascii_case(".git"))
}

/// Where a write to `path` lands, following links even if the last one dangles.
fn real_path(path: &Path) -> Option<PathBuf> {
    let mut path = path.to_path_buf();
    for _ in 0..40 {
        let full = path.parent()?.canonicalize().ok()?.join(path.file_name()?);
        match fs::read_link(&full) {
            Ok(target) => path = full.parent()?.join(target),
            Err(_) => return Some(full),
        }
    }
    None
}

fn holds_only_dirs(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|entries| {
        entries.into_iter().all(|entry| {
            entry.is_ok_and(|entry| {
                entry.file_type().is_ok_and(|kind| kind.is_dir()) && holds_only_dirs(&entry.path())
            })
        })
    })
}

/// Git creates files with default permissions. Put back the ones the file had,
/// apart from the exec bits, which come from the snapshot.
#[cfg(unix)]
fn keep_permissions(path: &Path, git_mode: &str, old: fs::Permissions) {
    use std::os::unix::fs::PermissionsExt;
    let mode = match git_mode {
        "100755" => old.mode() | ((old.mode() & 0o444) >> 2),
        "100644" => old.mode() & !0o111,
        _ => return,
    };
    // `set_permissions` follows links. Only touch what git just wrote.
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()) {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
}

#[cfg(not(unix))]
fn keep_permissions(_: &Path, _: &str, _: fs::Permissions) {}

#[cfg(unix)]
fn path_from(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(bytes.to_vec()).into()
}

#[cfg(not(unix))]
fn path_from(bytes: &[u8]) -> PathBuf {
    OsString::from(String::from_utf8_lossy(bytes).into_owned()).into()
}

fn nanos(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

fn now() -> u64 {
    nanos(SystemTime::now())
}

fn modified(meta: &Metadata) -> u64 {
    meta.modified().map_or(u64::MAX, nanos)
}

fn turn_ref(id: u64, name: &str) -> String {
    format!("refs/codey/{id:08}/{name}")
}

fn split_nul(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes.split(|b| *b == 0).filter(|part| !part.is_empty())
}

fn read_all(pipe: Option<impl Read>) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(mut pipe) = pipe {
        let _ = pipe.read_to_end(&mut out);
    }
    out
}

fn oid(output: Vec<u8>) -> Result<String, String> {
    let oid = String::from_utf8_lossy(&output).trim().to_string();
    if oid.len() < 40 {
        return Err("git returned no object id".into());
    }
    Ok(oid)
}

fn check(args: &[&str], (code, stdout, stderr): (i32, Vec<u8>, String)) -> Result<Vec<u8>, String> {
    if code == 0 {
        return Ok(stdout);
    }
    let reason = stderr
        .lines()
        .find(|line| line.starts_with("fatal:") || line.starts_with("error:"))
        .unwrap_or("no reason given");
    Err(format!("git {} failed ({reason})", args[0]))
}

/// Replaces a file in one step, so that readers and crashes never see half of it,
/// and a link in its place isn't followed.
fn write_file(path: &Path, content: &str) -> std::io::Result<()> {
    let is_link = fs::symlink_metadata(path).is_ok_and(|meta| meta.is_symlink());
    if !is_link && fs::read(path).is_ok_and(|old| old == content.as_bytes()) {
        return Ok(());
    }
    let temporary = path.with_extension(format!("tmp{}", uuid::Uuid::new_v4().simple()));
    fs::write(&temporary, content)?;
    fs::rename(&temporary, path).inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })
}

#[cfg(all(test, unix))]
pub(super) mod tests {
    use super::*;
    use crate::tools::{Tool, ToolContext, WriteFileTool};
    use std::os::unix::fs::{symlink, PermissionsExt};

    /// A temporary workspace, deleted when dropped.
    pub struct Dir(pub PathBuf);

    impl Dir {
        pub fn new() -> Self {
            let name = format!("codey-checkpoint-{}", uuid::Uuid::new_v4());
            let path = std::env::temp_dir().join(name).join("ws");
            fs::create_dir_all(&path).unwrap();
            if std::env::var_os("CODEY_TEST_HOSTILE").is_some() {
                // Also cover a workspace somewhere inside a repository.
                fs::create_dir(path.parent().unwrap().join(".git")).unwrap();
            }
            Self(path.canonicalize().unwrap())
        }

        pub fn write(&self, path: &str, content: impl AsRef<[u8]>) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        pub fn read(&self, path: &str) -> Option<String> {
            fs::read_to_string(self.0.join(path)).ok()
        }

        pub fn mode(&self, path: &str, mode: u32) {
            fs::set_permissions(self.0.join(path), fs::Permissions::from_mode(mode)).unwrap();
        }

        /// Runs the user's git, as opposed to ours, in a subdirectory.
        pub fn user_git(&self, dir: &str, args: &[&str]) -> String {
            let mut command = Command::new("git");
            for (name, _) in std::env::vars_os() {
                if name.as_encoded_bytes().starts_with(b"GIT_") {
                    command.env_remove(name);
                }
            }
            let out = command
                .args(["-c", "user.name=u", "-c", "user.email=u@example.com"])
                .args(["-c", "commit.gpgSign=false", "-c", "core.fsmonitor=false"])
                .args(["-c", "core.hooksPath=/dev/null"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("XDG_CONFIG_HOME", "/dev/null")
                .env("GIT_OPTIONAL_LOCKS", "0")
                .current_dir(self.0.join(dir))
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?} {out:?}");
            String::from_utf8(out.stdout).unwrap()
        }

        /// Every file, link and directory below `dir` apart from our history:
        /// its mode, and its content or link target.
        pub fn state(&self, dir: &str) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
            walkdir::WalkDir::new(self.0.join(dir))
                .into_iter()
                .filter_entry(|e| !e.path().ends_with(".codey"))
                .map(|entry| {
                    let entry = entry.unwrap();
                    let path = entry.path();
                    let content = if entry.file_type().is_symlink() {
                        let target = fs::read_link(path).unwrap();
                        target.into_os_string().into_encoded_bytes()
                    } else {
                        fs::read(path).unwrap_or_default()
                    };
                    let mode = fs::symlink_metadata(path).unwrap().permissions().mode();
                    (path.to_path_buf(), (mode, content))
                })
                .collect()
        }

        /// Runs a whole turn. The closure stands in for shell commands.
        pub fn turn(&self, label: &str, work: impl FnOnce()) {
            let turn = begin(&self.0, label).unwrap();
            work();
            turn.finish().unwrap();
        }

        pub async fn write_file(&self, path: &str, content: &str) {
            let args = serde_json::json!({"path": path, "content": content});
            let ctx = ToolContext::new(&self.0);
            WriteFileTool.execute(&args, &ctx).await.unwrap();
        }

        pub fn undo(&self) -> String {
            undo(&self.0, false).unwrap().message
        }

        pub fn undo_error(&self) -> String {
            undo(&self.0, false).unwrap_err()
        }

        /// Leaves a turn as a crash would: no end snapshot, and its lock gone.
        pub fn crash(&self, mut turn: Turn) {
            assert!(turn.release());
            std::mem::forget(turn);
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            // A dropped turn's thread may still be writing.
            let base = self.0.parent().unwrap();
            for _ in 0..50 {
                let _ = fs::remove_dir_all(base);
                std::thread::sleep(Duration::from_millis(10));
                if !base.exists() {
                    break;
                }
            }
        }
    }

    #[test]
    fn undo_restores_bytes_modes_and_links_exactly() {
        let dir = Dir::new();
        dir.write(
            ".gitattributes",
            "* text eol=lf ident filter=lfs working-tree-encoding=UTF-16\n[attr]odd text\n",
        );
        dir.write("crlf.txt", "a\r\nb\r\n$Id$\r\n");
        dir.write("mixed.txt", "a\r\nb\n");
        dir.write("binary", [0u8, 255, 13, 10, 0, 1]);
        dir.write("empty", "");
        dir.write("run.sh", "#!/bin/sh\n");
        dir.mode("run.sh", 0o755);
        dir.write("private", "secret");
        dir.mode("private", 0o600);
        dir.write("gone/deep/file", "still here\n");
        dir.write("odd \"name\"\n\tü", "odd");
        dir.write(":(top)*", "looks like a pathspec");
        dir.write("git~1", "short name");
        dir.write("becomes-dir", "file");
        dir.write("becomes-file/x", "x");
        symlink("crlf.txt", dir.0.join("link")).unwrap();
        symlink("nowhere", dir.0.join("dangling")).unwrap();
        let before = dir.state("");

        dir.turn("change everything", || {
            for name in ["crlf.txt", "mixed.txt", "binary", "empty", "private"] {
                dir.write(name, "changed\n");
            }
            dir.write("odd \"name\"\n\tü", "changed");
            dir.write(":(top)*", "changed");
            fs::remove_file(dir.0.join("git~1")).unwrap();
            dir.mode("run.sh", 0o644);
            dir.mode("empty", 0o755);
            fs::remove_dir_all(dir.0.join("gone")).unwrap();
            fs::remove_file(dir.0.join("link")).unwrap();
            symlink("binary", dir.0.join("link")).unwrap();
            fs::remove_file(dir.0.join("dangling")).unwrap();
            dir.write("dangling", "a file now");
            fs::remove_file(dir.0.join("becomes-dir")).unwrap();
            dir.write("becomes-dir/x/y", "y");
            fs::remove_dir_all(dir.0.join("becomes-file")).unwrap();
            dir.write("becomes-file", "file");
            dir.write("new/deep/file", "new");
            dir.write(".gitattributes", "");
        });
        assert_ne!(before, dir.state(""));
        let history = fs::metadata(dir.0.join(HISTORY_DIR)).unwrap();
        assert_eq!(history.permissions().mode() & 0o777, 0o700);

        let message = dir.undo();
        assert_eq!(before, dir.state(""), "{message}");
        assert!(message.contains("change everything"), "{message}");
        assert_eq!(dir.undo_error(), "Nothing to undo.");
    }

    #[test]
    fn the_users_repository_is_untouched_and_does_not_see_the_history() {
        let dir = Dir::new();
        dir.user_git("", &["init", "-q"]);
        dir.write(".gitignore", "target/\n");
        dir.write("tracked", "1");
        dir.write("staged", "1");
        dir.user_git("", &["add", "."]);
        dir.user_git("", &["commit", "-qm", "first"]);
        dir.write("staged", "2");
        dir.user_git("", &["add", "staged"]);
        dir.write("untracked", "1");
        dir.write("target/big", "1");
        let git_before = dir.state(".git");
        let status_before = dir.user_git("", &["status", "--porcelain", "-uall"]);

        dir.turn("edit", || {
            dir.write("tracked", "2");
            dir.write("staged", "3");
        });
        diff(&dir.0).unwrap();
        assert_eq!(git_before, dir.state(".git"));
        dir.undo();

        assert_eq!(git_before, dir.state(".git"));
        let status = dir.user_git("", &["status", "--porcelain", "-uall"]);
        assert_eq!(status_before, status);
        assert!(!status.contains(".codey"), "{status}");
        assert_eq!(dir.read(".gitignore").unwrap(), "target/\n");
    }

    /// Runs other tests here again, in a process where everything about git that
    /// a user can set is hostile.
    #[test]
    fn the_users_git_settings_do_not_matter() {
        if std::env::var_os("CODEY_TEST_HOSTILE").is_some() {
            return;
        }
        let dir = Dir::new();
        let config = "\
[core]
autocrlf = true
safecrlf = true
fsmonitor = false-command-that-fails
hooksPath = HOOKS
excludesFile = IGNORE
attributesFile = ATTRIBUTES
fileMode = false
symlinks = false
quotePath = true
[commit]
gpgSign = true
[user]
useConfigOnly = true
[init]
templateDir = HOOKS
defaultObjectFormat = sha256
[diff]
external = false
noprefix = true
[color]
ui = always
[status]
showUntrackedFiles = no
relativePaths = false
";
        let home = dir.0.join("home");
        dir.write("home/hooks/reference-transaction", "#!/bin/sh\nexit 1\n");
        dir.mode("home/hooks/reference-transaction", 0o755);
        dir.write("home/ignore", "*\n");
        dir.write("home/.config/git/ignore", "*\n");
        dir.write("home/.config/git/attributes", "* text eol=crlf\n");
        dir.write("home/attributes", "* text eol=crlf\n");
        let config = config
            .replace("HOOKS", &home.join("hooks").to_string_lossy())
            .replace("IGNORE", &home.join("ignore").to_string_lossy())
            .replace("ATTRIBUTES", &home.join("attributes").to_string_lossy());
        dir.write("home/.gitconfig", &config);

        let out = Command::new(std::env::current_exe().unwrap())
            .args(["agent::checkpoint::tests::", "--test-threads=4"])
            .env("CODEY_TEST_HOSTILE", "1")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
            .env("GIT_DIR", home.join("no-such-dir"))
            .env("GIT_WORK_TREE", "/")
            .env("GIT_INDEX_FILE", home.join("index"))
            .env("GIT_OBJECT_DIRECTORY", home.join("objects"))
            .env("GIT_EXTERNAL_DIFF", "false")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "core.bare")
            .env("GIT_CONFIG_VALUE_0", "true")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{text}");
        assert!(!text.contains(" 0 passed"), "{text}");
        assert!(!home.join("index").exists());
        assert!(!home.join("objects").exists());
    }

    #[test]
    fn undo_leaves_files_the_turn_did_not_change() {
        let dir = Dir::new();
        dir.write("a", "1");
        dir.write("mine", "1");
        dir.turn("edit a", || dir.write("a", "2"));
        dir.write("mine", "2");
        dir.write("later", "new");

        dir.undo();
        assert_eq!(dir.read("a").unwrap(), "1");
        assert_eq!(dir.read("mine").unwrap(), "2");
        assert_eq!(dir.read("later").unwrap(), "new");
    }

    #[test]
    fn undo_refuses_when_a_file_changed_again_unless_forced() {
        let dir = Dir::new();
        dir.write("a", "1");
        dir.write("b", "1");
        dir.turn("edit both", || {
            dir.write("a", "2");
            dir.write("b", "2");
            dir.write("c", "2");
        });
        dir.write("a", "precious");
        dir.write("c", "also precious");
        let before = dir.state("");

        let error = dir.undo_error();
        assert!(error.contains("a, c changed after"), "{error}");
        assert!(error.contains("/undo force"), "{error}");
        assert_eq!(before, dir.state(""), "a refusal must change nothing");

        let message = undo(&dir.0, true).unwrap().message;
        assert_eq!(dir.read("a").unwrap(), "1");
        assert_eq!(dir.read("b").unwrap(), "1");
        assert_eq!(dir.read("c"), None);

        // What was overwritten and deleted is in the commit that the message names.
        let commit = message.split("in commit ").nth(1).unwrap();
        let commit = commit.split(' ').next().unwrap();
        let store = Store::open(&dir.0).unwrap();
        for (name, content) in [("a", "precious"), ("c", "also precious")] {
            let saved = store.git(&["show", &format!("{commit}:{name}")]).unwrap();
            assert_eq!(saved, content.as_bytes());
        }
    }

    #[test]
    fn a_file_already_put_back_by_hand_is_no_conflict() {
        let dir = Dir::new();
        dir.write("a", "1");
        dir.turn("edit", || {
            dir.write("a", "2");
            dir.write("new", "2");
        });
        dir.write("a", "1");
        dir.undo();
        assert_eq!(dir.read("a").unwrap(), "1");
        assert_eq!(dir.read("new"), None);
    }

    #[test]
    fn repeated_undo_walks_back_and_skips_turns_without_changes() {
        let dir = Dir::new();
        dir.write("a", "0");
        dir.turn("one", || dir.write("a", "1"));
        dir.turn("a question", || {});
        dir.turn("two", || dir.write("a", "2"));
        dir.turn("another question", || {});
        let shown = diff(&dir.0).unwrap();
        assert!(shown.contains("another question"), "{shown}");
        assert!(shown.contains("changed no files"), "{shown}");

        assert!(dir.undo().contains("two"));
        assert_eq!(dir.read("a").unwrap(), "1");
        // A turn after an undo goes on top of what is left.
        dir.turn("three", || dir.write("a", "3"));
        assert!(dir.undo().contains("three"));
        assert_eq!(dir.read("a").unwrap(), "1");
        assert!(dir.undo().contains("one"));
        assert_eq!(dir.read("a").unwrap(), "0");
        assert_eq!(dir.undo_error(), "Nothing to undo.");
    }

    #[test]
    fn a_file_the_turn_stops_ignoring_survives_undo() {
        let dir = Dir::new();
        dir.write(".gitignore", ".env\nbuild/\n");
        dir.write(".env", "KEY=1");
        dir.write("build/out", "old");
        dir.turn("stop ignoring", || {
            dir.write(".gitignore", "");
            dir.write("new", "new");
            dir.write("build/new", "can't tell");
        });

        let shown = diff(&dir.0).unwrap();
        assert!(
            !shown.contains("KEY=1"),
            "not a change by the turn: {shown}"
        );
        let message = dir.undo();
        assert_eq!(dir.read(".env").unwrap(), "KEY=1");
        assert_eq!(dir.read("build/out").unwrap(), "old");
        assert_eq!(dir.read("build/new").unwrap(), "can't tell");
        assert_eq!(dir.read("new"), None);
        assert_eq!(dir.read(".gitignore").unwrap(), ".env\nbuild/\n");
        for name in [".env", "build/out", "build/new"] {
            assert!(message.contains(name), "{message}");
        }
    }

    #[test]
    fn a_file_the_turn_starts_ignoring_is_restored() {
        let dir = Dir::new();
        dir.write("notes", "1");
        dir.write("data/kept", "1");
        dir.write("data/deleted", "1");
        dir.write("data/same", "1");
        let before = dir.state("");
        dir.turn("ignore it", || {
            dir.write(".gitignore", "notes\ndata/\n.gitignore\n");
            dir.write("notes", "2");
            dir.write("data/kept", "2");
            fs::remove_file(dir.0.join("data/deleted")).unwrap();
        });
        // The next turn no longer has these files in its start snapshot.
        dir.turn("next", || dir.write("other", "x"));

        dir.undo();
        let message = dir.undo();
        assert_eq!(
            dir.read(".gitignore").unwrap(),
            "notes\ndata/\n.gitignore\n"
        );
        assert!(message.contains(".gitignore"), "{message}");
        fs::remove_file(dir.0.join(".gitignore")).unwrap();
        assert_eq!(before, dir.state(""), "{message}");
    }

    #[tokio::test]
    async fn file_tools_make_ignored_files_undoable() {
        let dir = Dir::new();
        dir.write(".gitignore", ".env\n.env.new\nout/\n");
        dir.write(".env", "KEY=1");
        dir.mode(".env", 0o600);
        dir.write("out/old", "1");
        symlink("out/target", dir.0.join("link")).unwrap();
        let before = dir.state("");

        let turn = begin(&dir.0, "edit ignored files").unwrap();
        for content in ["KEY=2", "KEY=3"] {
            dir.write_file(".env", content).await;
            dir.write_file(".env.new", content).await;
            dir.write_file("out/old", content).await;
            dir.write_file("out/new", content).await;
            dir.write_file("link", content).await;
        }
        assert_eq!(dir.read("out/target").unwrap(), "KEY=3");
        turn.finish().unwrap();

        let message = dir.undo();
        assert_eq!(before, dir.state(""), "{message}");
        assert!(!message.contains("Not covered"), "{message}");
    }

    #[tokio::test]
    async fn an_ignored_file_edited_and_then_no_longer_ignored_is_restored() {
        let dir = Dir::new();
        dir.write(".gitignore", ".env\n");
        dir.write(".env", "KEY=1");
        let turn = begin(&dir.0, "both").unwrap();
        dir.write_file(".env", "KEY=2").await;
        dir.write_file(".gitignore", "").await;
        turn.finish().unwrap();
        dir.undo();
        assert_eq!(dir.read(".env").unwrap(), "KEY=1");
    }

    #[tokio::test]
    async fn what_undo_cannot_restore_is_named() {
        let dir = Dir::new();
        let outside = dir.0.parent().unwrap().join("outside");
        dir.write(".gitignore", "*.log\ncache/\n");
        dir.write("shell.log", "1");
        dir.write("both.log", "1");
        dir.write("same.log", "1");
        dir.write("a", "1");

        let turn = begin(&dir.0, "beyond reach").unwrap();
        dir.write("a", "2");
        dir.write("shell.log", "2");
        dir.write("cache/x", "2");
        // The hook comes too late for this one's first state.
        dir.write("both.log", "2");
        dir.write_file("both.log", "3").await;
        dir.write_file(outside.to_str().unwrap(), "x").await;
        dir.write_file(".git/config", "x").await;
        turn.finish().unwrap();

        let message = dir.undo();
        assert_eq!(dir.read("a").unwrap(), "1");
        assert_eq!(dir.read("both.log").unwrap(), "3");
        assert!(outside.exists());
        let named = [
            "shell.log",
            "both.log",
            "cache/",
            outside.to_str().unwrap(),
            ".git/config",
        ];
        for name in named {
            assert!(message.contains(name), "{name}: {message}");
        }
        assert!(!message.contains("same.log"), "{message}");

        // With nothing else to undo, it stops there instead of going further back.
        dir.turn("older", || dir.write("a", "2"));
        dir.turn("only a log", || dir.write("shell.log", "3"));
        let error = dir.undo_error();
        assert!(
            error.contains("only a log") && error.contains("shell.log"),
            "{error}"
        );
        assert_eq!(dir.read("a").unwrap(), "2");
        assert!(dir.undo().contains("older"));
    }

    #[tokio::test]
    async fn the_hook_does_nothing_without_a_turn() {
        let dir = Dir::new();
        dir.write_file("a", "1").await;
        assert!(!dir.0.join(".codey").exists());
        dir.turn("done", || {});
        dir.write_file("a", "2").await;
        assert_eq!(dir.undo_error(), "Nothing to undo.");
    }

    #[tokio::test]
    async fn a_turn_without_an_end_snapshot_can_be_undone() {
        let dir = Dir::new();
        dir.write(".gitignore", ".env\n");
        dir.write(".env", "KEY=1");
        dir.write("a", "0");
        let turn = begin(&dir.0, "crashed").unwrap();
        dir.write("a", "1");
        dir.write_file(".env", "KEY=2").await;
        dir.crash(turn);
        assert!(diff(&dir.0).unwrap().contains("KEY=2"));
        assert!(dir.undo().contains("crashed"));
        assert_eq!(dir.read("a").unwrap(), "0");
        assert_eq!(dir.read(".env").unwrap(), "KEY=1");

        // The next turn's start serves as the missing end.
        let turn = begin(&dir.0, "crashed again").unwrap();
        dir.write("a", "1");
        dir.crash(turn);
        dir.turn("next", || dir.write("a", "2"));
        assert!(dir.undo().contains("next"));
        assert_eq!(dir.read("a").unwrap(), "1");
        assert!(dir.undo().contains("crashed again"));
        assert_eq!(dir.read("a").unwrap(), "0");
    }

    #[tokio::test]
    async fn a_cancelled_run_can_be_undone_at_once() {
        let dir = Dir::new();
        dir.write("a", "0");
        let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (started, running) = tokio::sync::oneshot::channel();
        let workspace = dir.0.clone();
        let task = tokio::spawn(async move {
            let turn = begin_turn(&workspace, "cancelled", &events).await;
            fs::write(workspace.join("a"), "1").unwrap();
            started.send(()).unwrap();
            std::future::pending::<()>().await;
            end_turn(turn, &events).await;
        });
        running.await.unwrap();
        task.abort();
        let _ = task.await;
        assert!(dir.undo().contains("cancelled"));
        assert_eq!(dir.read("a").unwrap(), "0");
    }

    #[test]
    fn a_dropped_turn_ends_without_waiting_for_the_next_command() {
        let dir = Dir::new();
        dir.write("a", "0");
        let turn = begin(&dir.0, "dropped").unwrap();
        dir.write("a", "1");
        drop(turn);
        let deadline = Instant::now() + Duration::from_secs(20);
        while Store::open(&dir.0).unwrap().load(1).end.is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        // So the user's own edits afterwards aren't taken for the turn's.
        dir.write("a", "mine");
        assert!(dir.undo_error().contains("changed after"));
    }

    #[test]
    fn a_turn_without_a_snapshot_is_not_mistaken_for_the_one_before() {
        let dir = Dir::new();
        dir.write("a", "0");
        dir.turn("good", || dir.write("a", "1"));

        // Git can't start: its object store is damaged.
        let objects = dir.0.join(".codey/history/git/objects");
        let aside = dir.0.join(".codey/history/git/aside");
        dir.write("a", "never stored before");
        fs::rename(&objects, &aside).unwrap();
        fs::create_dir(&objects).unwrap();
        fs::set_permissions(&objects, fs::Permissions::from_mode(0o555)).unwrap();
        let failed = begin(&dir.0, "bad").map(drop);
        fs::remove_dir_all(&objects).unwrap();
        fs::rename(&aside, &objects).unwrap();
        dir.write("a", "1");
        failed.unwrap_err();

        assert!(diff(&dir.0).unwrap_err().contains("bad"));
        let error = dir.undo_error();
        assert!(error.contains("\"bad\" can't be undone"), "{error}");
        assert_eq!(dir.read("a").unwrap(), "1");
        assert!(dir.undo().contains("good"));
        assert_eq!(dir.read("a").unwrap(), "0");
    }

    #[test]
    fn a_failure_that_cannot_be_saved_is_remembered() {
        let dir = Dir::new();
        dir.write("a", "0");
        dir.turn("good", || dir.write("a", "1"));
        let history = dir.0.join(HISTORY_DIR);
        let elsewhere = dir.0.join("elsewhere");
        fs::rename(&history, &elsewhere).unwrap();
        // A link could lead into the user's repository, so it isn't followed.
        symlink(&elsewhere, &history).unwrap();
        let error = begin(&dir.0, "bad").map(drop).unwrap_err();
        assert!(error.contains("symbolic link"), "{error}");
        fs::remove_file(&history).unwrap();
        fs::rename(&elsewhere, &history).unwrap();

        assert!(dir.undo_error().contains("The last turn can't be undone"));
        assert_eq!(dir.read("a").unwrap(), "1");
        assert!(dir.undo().contains("good"));
    }

    #[test]
    fn deleting_the_history_during_a_turn_is_reported() {
        let dir = Dir::new();
        let turn = begin(&dir.0, "clean").unwrap();
        fs::remove_dir_all(dir.0.join(".codey")).unwrap();
        assert!(turn.finish().unwrap_err().contains("deleted"));
        assert!(dir.undo_error().contains("can't be undone"));
    }

    #[test]
    fn a_damaged_index_or_record_does_not_break_later_turns() {
        let dir = Dir::new();
        dir.write("a", "0");
        dir.turn("one", || dir.write("a", "1"));
        dir.write(".codey/history/git/index", "garbage");
        dir.write(".codey/history/git/index.lock", "");
        dir.turn("two", || dir.write("a", "2"));
        dir.write(".codey/history/turns/00000001.json", "garbage");
        dir.undo();
        assert_eq!(dir.read("a").unwrap(), "1");
        assert!(dir.undo_error().contains("damaged"));
    }

    #[test]
    fn home_and_everything_above_it_are_off_limits() {
        let home = dirs::home_dir().unwrap();
        for dir in [home.as_path(), Path::new("/"), home.parent().unwrap()] {
            let error = begin(dir, "x").map(drop).unwrap_err();
            assert!(error.contains("home directory"), "{error}");
            assert!(undo(dir, true).is_err());
        }
    }

    #[test]
    fn nested_repositories_are_left_alone_and_named() {
        let dir = Dir::new();
        for name in ["with-commit", "without-commit", "loses-git"] {
            dir.write(&format!("{name}/f"), "1");
            dir.user_git(name, &["init", "-q"]);
            if name != "without-commit" {
                dir.user_git(name, &["add", "."]);
                dir.user_git(name, &["commit", "-qm", "x"]);
            }
        }
        dir.write("becomes-repo/f", "1");
        dir.write("a", "1");
        dir.turn("nested", || {
            dir.write("a", "2");
            dir.write("with-commit/f", "2");
            dir.write("without-commit/f", "2");
            fs::remove_dir_all(dir.0.join("loses-git/.git")).unwrap();
            dir.user_git("becomes-repo", &["init", "-q"]);
            dir.user_git("becomes-repo", &["add", "."]);
            dir.user_git("becomes-repo", &["commit", "-qm", "x"]);
            dir.write("becomes-repo/f", "2");
        });
        let message = dir.undo();
        assert_eq!(dir.read("a").unwrap(), "1");
        assert_eq!(dir.read("with-commit/f").unwrap(), "2");
        assert_eq!(dir.read("without-commit/f").unwrap(), "2");
        assert_eq!(dir.read("loses-git/f").unwrap(), "1");
        assert_eq!(dir.read("becomes-repo/f").unwrap(), "1");
        for name in ["with-commit/", "loses-git/f"] {
            assert!(message.contains(name), "{message}");
        }
    }

    #[test]
    fn files_unreadable_at_the_start_are_never_deleted() {
        let dir = Dir::new();
        dir.write("locked", "1");
        dir.write("dir/locked", "1");
        dir.write("a", "1");
        dir.mode("locked", 0);
        dir.mode("dir", 0);
        if fs::read(dir.0.join("locked")).is_ok() {
            dir.mode("dir", 0o755);
            return; // Root can read everything.
        }
        dir.turn("unlock", || {
            dir.mode("locked", 0o644);
            dir.mode("dir", 0o755);
            dir.write("a", "2");
        });
        let message = dir.undo();
        assert_eq!(dir.read("a").unwrap(), "1");
        assert_eq!(dir.read("locked").unwrap(), "1");
        assert_eq!(dir.read("dir/locked").unwrap(), "1");
        assert!(message.contains("dir/locked"), "{message}");
    }

    #[test]
    fn empty_directories_survive_and_new_ones_go() {
        let dir = Dir::new();
        fs::create_dir_all(dir.0.join("empty/inner")).unwrap();
        dir.write("a/b", "1");
        let before = dir.state("");
        dir.turn("fill", || {
            dir.write("empty/inner/x", "x");
            dir.write("fresh/dir/x", "x");
            dir.write("a/c/x", "x");
        });
        dir.undo();
        assert_eq!(before, dir.state(""));
    }

    #[test]
    fn undo_does_not_reach_through_links_or_replace_directories() {
        let dir = Dir::new();
        let outside = dir.0.parent().unwrap().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("new"), "outside").unwrap();
        fs::write(outside.join("old"), "outside").unwrap();
        dir.write("d/old", "1");
        dir.write("file", "1");
        dir.write(".gitignore", "precious\nd\n");
        dir.turn("edit", || {
            dir.write(".gitignore", "precious\n");
            dir.write("file", "2");
        });
        dir.turn("edit d", || {
            dir.write("d/old", "2");
            dir.write("d/new", "2");
        });
        fs::remove_dir_all(dir.0.join("d")).unwrap();
        symlink(&outside, dir.0.join("d")).unwrap();
        let error = undo(&dir.0, true).unwrap_err();
        assert!(error.contains("Could not restore d/old"), "{error}");
        assert_eq!(fs::read(outside.join("new")).unwrap(), b"outside");
        assert_eq!(fs::read(outside.join("old")).unwrap(), b"outside");

        // Once the link is gone, the same undo can be finished.
        fs::remove_file(dir.0.join("d")).unwrap();
        undo(&dir.0, true).unwrap();
        assert_eq!(dir.read("d/old").unwrap(), "1");

        fs::remove_file(dir.0.join("file")).unwrap();
        dir.write("file/precious", "mine");
        let error = undo(&dir.0, true).unwrap_err();
        assert!(error.contains("Could not restore file"), "{error}");
        assert_eq!(dir.read("file/precious").unwrap(), "mine");
    }

    #[test]
    fn a_workspace_inside_a_repository_uses_the_ignore_files_above_it() {
        let dir = Dir::new();
        dir.user_git("", &["init", "-q"]);
        dir.write(".gitignore", "node_modules/\n/pkg/skip\n");
        dir.write("other/file", "1");
        let pkg = Dir(dir.0.join("pkg"));
        pkg.write("a", "1");
        pkg.write("skip", "1");
        pkg.write("node_modules/x", "1");
        let turn = begin(&pkg.0, "edit").unwrap();
        pkg.write("a", "2");
        pkg.write("b/c", "2");
        dir.write("other/file", "2");
        turn.finish().unwrap();

        let record = Store::open(&pkg.0).unwrap().load(1);
        assert_eq!(
            record.unknown,
            ["node_modules/", "skip"].map(String::from).into()
        );
        let shown = diff(&pkg.0).unwrap();
        assert!(shown.contains("+1 -1  a\n"), "{shown}");
        assert!(!shown.contains("other/file"), "{shown}");
        pkg.undo();
        assert_eq!(pkg.read("a").unwrap(), "1");
        assert!(!pkg.0.join("b").exists());
        assert_eq!(dir.read("other/file").unwrap(), "2");

        // An outer repository that ignores the whole workspace has no say.
        dir.write(".gitignore", "*\n");
        pkg.turn("again", || pkg.write("a", "3"));
        pkg.undo();
        assert_eq!(pkg.read("a").unwrap(), "1");
        std::mem::forget(pkg);
    }

    #[test]
    fn an_empty_workspace_works() {
        let dir = Dir::new();
        dir.turn("first file", || dir.write("a", "1"));
        dir.undo();
        assert_eq!(dir.read("a"), None);
        dir.user_git("..", &["init", "-q"]);
        dir.turn("first file again", || dir.write("a", "1"));
        dir.undo();
        assert_eq!(dir.read("a"), None);
    }

    #[test]
    fn diff_lists_counts_and_then_the_patch() {
        let dir = Dir::new();
        dir.write("a.txt", "one\ntwo\n");
        dir.write("b.bin", [0u8, 1]);
        dir.write("moved", "1\n2\n3\n4\n5\n");
        dir.turn("edit", || {
            dir.write("a.txt", "one\n2\nthree\n");
            dir.write("b.bin", [0u8, 2]);
            fs::rename(dir.0.join("moved"), dir.0.join("renamed")).unwrap();
        });
        let shown = diff(&dir.0).unwrap();
        assert!(shown.contains("  +2 -1  a.txt\n"), "{shown}");
        assert!(shown.contains("  binary  b.bin\n"), "{shown}");
        assert!(shown.contains("  +0 -0  moved => renamed\n"), "{shown}");
        assert!(shown.contains("-two\n+2\n+three\n"), "{shown}");
        assert!(shown.find("binary").unwrap() < shown.find("diff --git").unwrap());

        dir.undo();
        assert!(diff(&dir.0).unwrap_err().contains("undone"));
    }

    #[test]
    fn old_turns_are_forgotten() {
        let dir = Dir::new();
        for n in 0..MAX_TURNS + 3 {
            dir.turn("edit", || dir.write("a", n.to_string()));
            dir.turn("question", || {});
        }
        let store = Store::open(&dir.0).unwrap();
        assert_eq!(store.ids().len(), MAX_TURNS);
        let refs = store.git(&["for-each-ref"]).unwrap();
        let refs = String::from_utf8(refs).unwrap();
        // A start and an end for each, but no end for the last question.
        assert_eq!(refs.lines().count(), 2 * MAX_TURNS - 1, "{refs}");
        drop(store);
        for _ in 1..MAX_TURNS {
            dir.undo();
        }
        assert_eq!(dir.read("a").unwrap(), "3");
        assert_eq!(dir.undo_error(), "Nothing to undo.");
    }

    #[test]
    fn a_turn_running_elsewhere_blocks_undo_and_diff() {
        let dir = Dir::new();
        dir.write("a", "1");
        dir.turn("done", || dir.write("a", "2"));
        let turn = begin(&dir.0, "running").unwrap();
        assert!(dir.undo_error().contains("still active"));
        assert!(diff(&dir.0).unwrap_err().contains("still active"));
        // Another turn must not end this one.
        dir.turn("overlapping", || {});
        assert!(Store::open(&dir.0).unwrap().load(2).end.is_none());
        turn.finish().unwrap();
        dir.undo();
    }

    #[test]
    fn overlapping_turns_do_not_corrupt_the_history() {
        let dir = Dir::new();
        std::thread::scope(|scope| {
            for n in 0..4 {
                let dir = &dir;
                scope.spawn(move || {
                    for round in 0..3 {
                        dir.turn("race", || {
                            dir.write(&format!("file{n}"), format!("{n} {round}"))
                        });
                    }
                });
            }
        });
        let store = Store::open(&dir.0).unwrap();
        store.git(&["fsck", "--strict"]).unwrap();
        for id in store.ids() {
            let record = store.load(id);
            assert!(record.unavailable.is_none() && record.end.is_some());
        }
    }
}
