//! Get Latest with binaries, put together.
//!
//! 1. Finish (roll back) any transaction a crash left behind.
//! 2. Fetch, including the notes ref. Decide with [`plan::decide`].
//! 3. Download and verify the build first: a failure here leaves the workspace untouched.
//! 4. Log the rollback point (`.git/g4v/binaries-txn.json`), move the checkout, update submodules.
//! 5. Run `post_sync` if what it depends on changed. 6. Swap the files in. 7. Mark the log complete.
//!
//! Any failure in 4–6 puts the branch, the submodules, the files and the marker back together. The one state that
//! can't always be undone offline is the post-sync command (engine dependencies, typically): if it fails both
//! forwards and back, the log stays in `DepsIncomplete` and Launch is refused until a retry succeeds.
//!
//! The post-sync command's success is recorded against what it depends on (`.git/g4v/binaries-setup.json`: the
//! object IDs of `when_changed` at the commit it ran for). It runs whenever that record doesn't match `HEAD` — on a
//! first install too, where nothing "changed" — and Launch is refused until it has.
//!
//! Everything that changes the workspace holds an exclusive lock (`.git/g4v/binaries.lock`) from recovery to
//! cleanup, so a second g4v window can't roll back an install the first one is still making.

use super::config::BinariesConfig;
use super::install::{self, Manifest, PrepareError, Report, Staged};
use super::notes::{self, NoteState};
use super::paths::resolve_inside;
use super::plan::{self, Candidate, Facts, Movement, Plan};
use super::source::AssetSource;
use crate::git::ops::{PullMode, SyncOutcome};
use crate::git::{CmdLogEntry, Repo};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

/// How far back the first-parent history is searched for a ready build.
const CHAIN_LIMIT: usize = 500;
/// Ready builds tried, newest first, if releases have been pruned.
const MAX_CANDIDATES: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BinSyncOutcome {
    /// Binaries weren't involved; the normal Get Latest ran.
    Normal {
        reason: String,
        sync: SyncOutcome,
    },
    UpToDate {
        waiting: usize,
        kept: Vec<String>,
    },
    /// Moved by `moved` commits (negative: back to the newest build) and/or installed build `key`.
    Synced {
        moved: i64,
        installed: Option<String>,
        waiting: usize,
        kept: Vec<String>,
    },
    /// No commit on the branch has a downloadable build.
    NoBuild {
        building: usize,
    },
    /// Local edits to files that differ at the target; nothing was changed.
    Blocked {
        overlap: Vec<String>,
    },
}

/// What the toolbar and banners show, worked out locally after a fetch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BinStatus {
    /// CI has published build information for this repository.
    pub index: bool,
    /// The newest commit with a ready build.
    pub target: Option<String>,
    /// Newer commits than the target that don't have a build yet.
    pub waiting: usize,
    /// What those newer commits are doing (the newest one's state decides).
    pub newer: Option<plan::Newer>,
    pub building: usize,
    /// Key of the complete installed build.
    pub installed: Option<String>,
    /// HEAD is the target and its build is installed.
    pub up_to_date: bool,
    /// An unfinished or failed transaction, described for the user.
    pub incomplete: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Phase {
    Moving,
    Deps,
    Swapping,
    /// Rolled back, except the post-sync command could not be re-run. Launch is refused until it is.
    DepsIncomplete,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SubState {
    pub path: String,
    pub head: String,
    pub branch: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Txn {
    pub phase: Phase,
    pub target: String,
    pub key: Option<String>,
    pub old_head: String,
    pub submodules: Vec<SubState>,
    pub deps_ran: bool,
}

fn work_dir(repo: &Repo) -> PathBuf {
    repo.meta_dir().join("binaries")
}
fn txn_path(repo: &Repo) -> PathBuf {
    repo.meta_dir().join("binaries-txn.json")
}
fn staging_dir(repo: &Repo) -> PathBuf {
    work_dir(repo).join("staging")
}
fn backup_dir(repo: &Repo) -> PathBuf {
    work_dir(repo).join("backup")
}
fn new_manifest_path(repo: &Repo) -> PathBuf {
    work_dir(repo).join("new-manifest.json")
}

fn check_launcher_transaction(repo: &Repo) -> Result<(), String> {
    let message = "Launch.bat has an interrupted editor installation. Run Launch.bat to finish recovery, then retry.";
    if repo.meta_dir().join("launcher-install").try_exists().map_err(|e| e.to_string())? {
        return Err(message.into());
    }
    // Older launchers stored their backups in the workspace. Never modify those from G4V.
    for entry in std::fs::read_dir(repo.root()).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        if name
            .to_str()
            .and_then(|n| n.strip_prefix(".binwork-"))
            .is_some_and(|key| key.len() == 16 && key.bytes().all(|b| b.is_ascii_hexdigit()))
            && entry.path().join("backup").is_dir()
        {
            return Err(message.into());
        }
    }
    Ok(())
}

pub fn pending_txn(repo: &Repo) -> Option<Txn> {
    std::fs::read(txn_path(repo)).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

fn save_txn(repo: &Repo, t: &Txn) -> Result<(), String> {
    let p = txn_path(repo);
    std::fs::create_dir_all(repo.meta_dir()).map_err(|e| e.to_string())?;
    let mut tmp = tempfile::NamedTempFile::new_in(repo.meta_dir()).map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut tmp, &serde_json::to_vec_pretty(t).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    tmp.as_file().sync_all().map_err(|e| e.to_string())?;
    tmp.persist(&p).map_err(|e| e.to_string())?;
    Ok(())
}

fn clear_txn(repo: &Repo) {
    let _ = std::fs::remove_file(txn_path(repo));
    let _ = std::fs::remove_file(new_manifest_path(repo));
    let _ = std::fs::remove_dir_all(staging_dir(repo));
    let _ = std::fs::remove_dir_all(backup_dir(repo));
}

// ------------------------------------------------------------------ workspace lock

/// Held while a Get Latest, rollback or setup changes this workspace. Released when dropped (and by the OS if g4v
/// dies), so it can never be left behind.
pub struct WorkspaceLock {
    _file: std::fs::File,
}

fn lock_path(repo: &Repo) -> PathBuf {
    repo.meta_dir().join("binaries.lock")
}

const LOCKED: &str = "g4v is already updating this project (in another window or tab). Wait for that to finish, then try again.";

/// On macOS and Linux the lock belongs to the open file, and a process another thread is starting (git, all the time)
/// briefly holds a copy of every open file until it execs. If our lock file was open then, the lock outlives our
/// release by that moment. So where it counts, contention is only believed once it lasts.
const FORK_PATIENCE: std::time::Duration = std::time::Duration::from_millis(if cfg!(unix) { 500 } else { 0 });

/// Takes the workspace lock, or says another g4v is holding it.
pub fn lock_workspace(repo: &Repo) -> Result<WorkspaceLock, String> {
    try_lock_workspace(repo, FORK_PATIENCE)
}

fn try_lock_workspace(repo: &Repo, patience: std::time::Duration) -> Result<WorkspaceLock, String> {
    std::fs::create_dir_all(repo.meta_dir()).map_err(|e| e.to_string())?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path(repo))
        .map_err(|e| format!("{}: {e}", lock_path(repo).display()))?;
    let deadline = std::time::Instant::now() + patience;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(WorkspaceLock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(std::fs::TryLockError::WouldBlock) => return Err(LOCKED.into()),
            Err(std::fs::TryLockError::Error(e)) => return Err(format!("Could not lock the workspace: {e}")),
        }
    }
}

/// Is another process (or another tab) updating this workspace right now? Answers at once, for the UI to poll: it
/// may say yes for the moment a starting process holds a released lock (see [`FORK_PATIENCE`]).
pub fn locked_by_other(repo: &Repo) -> bool {
    matches!(try_lock_workspace(repo, std::time::Duration::ZERO), Err(e) if e == LOCKED)
}

/// [`locked_by_other`], waiting out that moment. For background checks whose answer is acted on.
fn locked_by_other_patiently(repo: &Repo) -> bool {
    matches!(lock_workspace(repo), Err(e) if e == LOCKED)
}

// ------------------------------------------------------------------ setup record

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
struct SetupRecord {
    inputs: String,
}

fn setup_path(repo: &Repo) -> PathBuf {
    repo.meta_dir().join("binaries-setup.json")
}

/// What the post-sync command depends on at `rev`: the command itself (program and arguments) and the paths it
/// watches, then the object IDs of those paths (for a submodule, its pinned commit), or the commit itself when it
/// watches none. A changed command, or a changed list of paths, is a different setup even at the same engine pin.
fn setup_inputs(repo: &Repo, cfg: &BinariesConfig, rev: &str) -> Option<String> {
    let ps = cfg.post_sync.as_ref()?;
    let commit = repo.run(&["rev-parse", &format!("{rev}^{{commit}}")]).ok()?;
    let ids = if ps.when_changed.is_empty() {
        commit
    } else {
        ps.when_changed
            .iter()
            .map(|p| repo.run(&["rev-parse", &format!("{commit}:{p}")]).unwrap_or_else(|_| "-".into()))
            .collect::<Vec<_>>()
            .join(",")
    };
    let command = serde_json::json!({ "run": ps.run, "when_changed": ps.when_changed });
    Some(format!("{command}|{ids}"))
}

fn recorded_setup(repo: &Repo) -> Option<String> {
    std::fs::read(setup_path(repo)).ok().and_then(|b| serde_json::from_slice::<SetupRecord>(&b).ok()).map(|r| r.inputs)
}

fn record_setup(repo: &Repo, cfg: &BinariesConfig, rev: &str) -> Result<(), String> {
    match setup_inputs(repo, cfg, rev) {
        Some(inputs) => install::write_atomic(&setup_path(repo), &serde_json::to_vec(&SetupRecord { inputs }).map_err(|e| e.to_string())?),
        None => Ok(()),
    }
}

fn forget_setup(repo: &Repo) {
    let _ = std::fs::remove_file(setup_path(repo));
}

/// Does `rev` need the post-sync command run (it never succeeded for what `rev` depends on)?
fn setup_needed(repo: &Repo, cfg: &BinariesConfig, rev: &str) -> bool {
    cfg.post_sync.is_some() && setup_inputs(repo, cfg, rev) != recorded_setup(repo)
}

/// Is the post-sync command done for the checked-out commit? (Always, when the project has none.)
pub fn setup_current(repo: &Repo, cfg: &BinariesConfig) -> bool {
    !setup_needed(repo, cfg, "HEAD")
}

/// Runs the post-sync command for `rev` and records its success. The record is dropped first: a run that fails
/// halfway may have left the old setup half-replaced, so nothing may trust it until a run succeeds.
fn run_setup_for(repo: &Repo, cfg: &BinariesConfig, rev: &str, report: Report) -> Result<(), String> {
    forget_setup(repo);
    run_post_sync(repo, cfg, report)?;
    record_setup(repo, cfg, rev)
}

/// "Run setup": the post-sync command for the checked-out commit, on its own.
pub fn run_setup(repo: &Repo, cfg: &BinariesConfig, report: Report) -> Result<(), String> {
    let _lock = lock_workspace(repo)?;
    check_launcher_transaction(repo)?;
    if pending_txn(repo).is_some() {
        return Err("The last Get Latest didn't finish; Get Latest first.".into());
    }
    run_setup_for(repo, cfg, "HEAD", report)
}

pub fn describe_incomplete(t: &Txn) -> String {
    match t.phase {
        Phase::DepsIncomplete => {
            "The last Get Latest was rolled back, but the project's post-sync step (engine dependencies) didn't finish. \
             Get Latest again to retry; the editor can't be launched until it succeeds."
                .into()
        }
        _ => "The last Get Latest didn't finish. Get Latest again: g4v puts the previous version back first.".into(),
    }
}

// ------------------------------------------------------------------ status

/// Local facts for the toolbar, after a fetch (no network).
pub fn status(repo: &Repo, cfg: &BinariesConfig) -> BinStatus {
    let mut s = BinStatus {
        index: notes::exists(repo, &cfg.notes_ref),
        installed: install::installed(repo.root(), cfg).map(|m| m.key),
        incomplete: pending_txn(repo).map(|t| describe_incomplete(&t)),
        ..Default::default()
    };
    if s.incomplete.is_some() {
        s.installed = None;
    }
    if !s.index {
        return s;
    }
    let Ok(chain) = notes::first_parent(repo, "@{upstream}", CHAIN_LIMIT, &cfg.notes_ref) else { return s };
    s.building = plan::building(&chain);
    if let Some((_, c)) = plan::ready(&chain).first() {
        s.waiting = plan::waiting_above(&chain, &c.commit);
        s.newer = plan::newer(&chain, &c.commit);
        let head = repo.run(&["rev-parse", "HEAD"]).unwrap_or_default();
        s.up_to_date = head == c.commit && s.installed.as_deref() == c.note.as_ref().map(|n| n.key.as_str());
        s.target = Some(c.commit.clone());
    }
    s
}

// ------------------------------------------------------------------ helpers

fn is_ancestor(repo: &Repo, a: &str, b: &str) -> bool {
    repo.git().args(["merge-base", "--is-ancestor", a, b]).ok_codes(&[0]).quiet().run().is_ok()
}

fn git_in(repo: &Repo, dir: &Path, args: &[&str]) -> Result<String, String> {
    repo.git().arg("-C").arg(dir).args(args).quiet().run().map(|o| o.text().trim().to_string()).map_err(|e| e.to_string())
}

fn record_submodules(repo: &Repo, keep: &std::collections::HashSet<String>) -> Result<Vec<SubState>, String> {
    let mut v = Vec::new();
    for (flag, _, path) in repo.module_states().map_err(|e| e.to_string())? {
        if flag == '-' || keep.iter().any(|p| p == &path || path.starts_with(&format!("{p}/"))) {
            continue;
        }
        let dir = repo.abs(&path);
        let head = git_in(repo, &dir, &["rev-parse", "HEAD"])?;
        let branch = git_in(repo, &dir, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok().filter(|b| !b.is_empty());
        v.push(SubState { path, head, branch });
    }
    Ok(v)
}

/// Puts submodules back on the branches they were on, where that branch's tip is what's now checked out.
fn reattach(repo: &Repo, subs: &[SubState]) {
    for s in subs {
        let Some(b) = &s.branch else { continue };
        let dir = repo.abs(&s.path);
        let (Ok(head), Ok(tip)) =
            (git_in(repo, &dir, &["rev-parse", "HEAD"]), git_in(repo, &dir, &["rev-parse", &format!("refs/heads/{b}")]))
        else {
            continue;
        };
        if head == tip {
            let _ = git_in(repo, &dir, &["switch", "--no-recurse-submodules", "--quiet", b]);
        }
    }
}

/// Why this is a workspace that builds its own editor, if local edits say so: the first changed file under a
/// `source_paths` entry that a build could depend on.
fn source_edit_reason(repo: &Repo, cfg: &BinariesConfig) -> Result<Option<String>, String> {
    for p in &cfg.source_paths {
        let abs = resolve_inside(repo.root(), p)?;
        if !abs.exists() {
            continue;
        }
        // Run from inside the path, so git answers for whichever repository (superproject or submodule) holds it.
        let dir = if abs.is_dir() { abs.clone() } else { abs.parent().map(Path::to_path_buf).unwrap_or_default() };
        let mut found = Vec::new();
        code_edits(repo, &dir, &abs, 0, &mut found)?;
        if let Some(first) = found.first() {
            let more = if found.len() > 1 { format!(" and {} more", found.len() - 1) } else { String::new() };
            return Ok(Some(format!("you have local changes under {p} ({first}{more})")));
        }
    }
    Ok(None)
}

/// Files a build could depend on that are changed under `spec`, as paths from the superproject's root. Not counted:
/// Git LFS content other than libraries and programs (a plugin's .uasset files, its icons and docs: nobody compiles
/// them, an artist may edit them, and a download that never finished leaves them looking edited) and the folder
/// metadata operating systems write (Finder's .DS_Store). A library in LFS still counts: it may be one built here,
/// in a folder a build would otherwise replace. Inside a nested submodule, the same rules apply to its own files.
fn code_edits(repo: &Repo, dir: &Path, spec: &Path, depth: usize, found: &mut Vec<String>) -> Result<(), String> {
    const MAX_DEPTH: usize = 8;
    const ENOUGH: usize = 50;
    let top = PathBuf::from(git_in(repo, dir, &["rev-parse", "--show-toplevel"])?);
    let owner = Repo::open(&top, repo.cmd_log().clone()).map_err(|e| e.to_string())?;
    let spec = spec.to_string_lossy().into_owned();
    let out = owner
        .git()
        .args(["status", "--porcelain=v2", "-z", "--untracked-files=all", "--ignore-submodules=none", "--", &spec])
        .quiet()
        .run()
        .map_err(|e| e.to_string())?;
    let mut files = Vec::new();
    let mut records = out.stdout.split(|b| *b == 0).filter(|r| !r.is_empty());
    while let Some(rec) = records.next() {
        let line = String::from_utf8_lossy(rec).into_owned();
        let fields: Vec<&str> = line.split(' ').collect();
        let (sub, path) = match fields.first().copied() {
            Some("1") if fields.len() >= 9 => (fields[2], line.splitn(9, ' ').nth(8).unwrap_or_default()),
            Some("2") if fields.len() >= 10 => {
                records.next(); // the original path of a rename
                (fields[2], line.splitn(10, ' ').nth(9).unwrap_or_default())
            }
            Some("u") if fields.len() >= 11 => (fields[2], line.splitn(11, ' ').nth(10).unwrap_or_default()),
            Some("?") => ("N...", line.get(2..).unwrap_or_default()),
            _ => continue,
        };
        if sub.starts_with('S') {
            // A clean nested submodule at another published commit is handled by the pin update, and unpublished
            // commits by sync_modules. Edits inside it count by the same rules as everywhere else.
            if (sub.contains('M') || sub.contains('U')) && depth < MAX_DEPTH {
                let child = owner.abs(path);
                code_edits(repo, &child, &child, depth + 1, found)?;
            }
        } else {
            files.push(path.to_string());
        }
    }
    let lfs = owner.lfs_tracked_paths(&files).map_err(|e| e.to_string())?;
    let name = |p: &str| p.rsplit('/').next().unwrap_or(p).to_ascii_lowercase();
    let junk = |p: &str| {
        let n = name(p);
        n == ".ds_store" || n.starts_with("._") || n == "thumbs.db" || n == "desktop.ini"
    };
    let library = |p: &str| {
        let n = name(p);
        [".dll", ".lib", ".dylib", ".so", ".a", ".pdb", ".exe"].iter().any(|ext| n.ends_with(ext))
    };
    let not_source = |p: &String| junk(p) || (lfs.contains(p) && !library(p));
    let prefix = top.strip_prefix(repo.root()).ok().map(|p| p.to_string_lossy().replace('\\', "/")).filter(|p| !p.is_empty());
    for f in files.into_iter().filter(|f| !not_source(f)) {
        found.push(match &prefix {
            Some(pre) => format!("{pre}/{f}"),
            None => f,
        });
        if found.len() >= ENOUGH {
            break;
        }
    }
    Ok(())
}

/// Finishes any checkout of the superproject or a submodule everyone gets that was cut short (see
/// [`crate::git::repair`]): otherwise its apparent edits hold the workspace back and its art never arrives.
/// `Ok(true)` if anything was finished.
fn finish_unfinished_checkouts(repo: &Repo, cfg: &BinariesConfig, report: Report) -> Result<bool, String> {
    let optional = crate::git::submodules::optional(repo.root());
    let mut repos = vec![repo.clone()];
    for (flag, _, path) in repo.module_states().map_err(|e| e.to_string())? {
        if flag == '-' || optional.iter().any(|o| *o == path || path.starts_with(&format!("{o}/"))) {
            continue;
        }
        repos.push(Repo::open(&repo.abs(&path), repo.cmd_log().clone()).map_err(|e| e.to_string())?);
    }
    let mut any = false;
    for r in repos {
        let found = r.find_unfinished_checkout().map_err(|e| e.to_string())?;
        if found.is_empty() {
            continue;
        }
        if found.writes_files() {
            require_editor_closed(cfg)?;
        }
        r.finish_checkout(&found, report).map_err(|e| format!("Could not finish the earlier download in {}: {e}", r.name()))?;
        any = true;
    }
    Ok(any)
}

pub fn require_editor_closed(cfg: &BinariesConfig) -> Result<(), String> {
    let busy = running(&cfg.block_if_running);
    if busy.is_empty() {
        Ok(())
    } else {
        Err(format!("Close {} first, then Get Latest again.", busy.join(" and ")))
    }
}

/// Names from `wanted` that are running now (case-insensitive).
pub fn running(wanted: &[String]) -> Vec<String> {
    if wanted.is_empty() {
        return Vec::new();
    }
    let list = if cfg!(windows) {
        let mut c = Command::new("tasklist");
        c.args(["/FO", "CSV", "/NH"]);
        hide_window(&mut c);
        c.output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
    } else {
        Command::new("ps").args(["-A", "-o", "comm="]).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
    };
    let names: Vec<String> = list
        .lines()
        .filter_map(|l| {
            let first = if cfg!(windows) { l.split("\",").next()?.trim_matches('"') } else { l.rsplit('/').next()? };
            Some(first.trim().to_lowercase())
        })
        .collect();
    wanted.iter().filter(|w| names.contains(&w.to_lowercase())).cloned().collect()
}

#[cfg(windows)]
fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000);
}
#[cfg(not(windows))]
fn hide_window(_cmd: &mut Command) {}

/// Builds the command for a repository-relative program: `.ps1` through PowerShell on Windows, `.sh` through `sh`.
fn program(repo: &Repo, argv: &[String]) -> Result<Command, String> {
    let (exe, args) = argv.split_first().ok_or("no program given")?;
    let abs = resolve_inside(repo.root(), exe)?;
    if !abs.is_file() {
        return Err(format!("{} does not exist", abs.display()));
    }
    let ext = abs.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let mut c = if cfg!(windows) && ext == "ps1" {
        let mut c = Command::new("powershell.exe");
        c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]).arg(&abs);
        c
    } else if !cfg!(windows) && ext == "sh" {
        let mut c = Command::new("sh");
        c.arg(&abs);
        c
    } else {
        Command::new(&abs)
    };
    for a in args {
        // An argument naming an existing workspace path becomes absolute; anything else is passed as written.
        match resolve_inside(repo.root(), a) {
            Ok(p) if super::paths::is_safe_rel(a) && p.exists() => c.arg(p),
            _ => c.arg(a),
        };
    }
    c.current_dir(repo.root());
    Ok(c)
}

fn run_post_sync(repo: &Repo, cfg: &BinariesConfig, report: Report) -> Result<(), String> {
    let Some(ps) = &cfg.post_sync else { return Ok(()) };
    report(format!("Running {}…", ps.run.join(" ")));
    let started = std::time::Instant::now();
    let mut c = program(repo, &ps.run)?;
    c.stdin(std::process::Stdio::null());
    hide_window(&mut c);
    let out = c.output().map_err(|e| format!("Could not start {}: {e}", ps.run[0]))?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    repo.cmd_log().push(CmdLogEntry {
        time: chrono::Local::now(),
        repo: repo.name(),
        command: ps.run.join(" "),
        ok: out.status.success(),
        millis: started.elapsed().as_millis(),
        output: text.chars().rev().take(8000).collect::<Vec<_>>().into_iter().rev().collect(),
    });
    if !out.status.success() {
        let tail: Vec<&str> = text.lines().rev().take(12).collect();
        return Err(format!(
            "{} failed (exit code {:?}):\n{}",
            ps.run.join(" "),
            out.status.code(),
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        ));
    }
    Ok(())
}

// ------------------------------------------------------------------ rollback

/// Undoes an unfinished transaction: files, then branch and submodules, then (if it ran) the post-sync step.
pub fn rollback(repo: &Repo, cfg: &BinariesConfig, txn: &Txn, report: Report) -> Result<(), String> {
    report("Putting the previous version back…".into());
    if txn.phase != Phase::DepsIncomplete {
        let new_manifest = std::fs::read(new_manifest_path(repo)).ok().and_then(|b| Manifest::parse(&b).ok());
        install::restore(repo.root(), cfg, new_manifest.as_ref(), &staging_dir(repo), &backup_dir(repo))?;
        let head = repo.run(&["rev-parse", "HEAD"]).map_err(|e| e.to_string())?;
        if head != txn.old_head {
            repo.git()
                .args(["reset", "--keep", "--no-recurse-submodules", &txn.old_head])
                .run()
                .map_err(|e| format!("Could not move the branch back to {}: {e}", &txn.old_head[..txn.old_head.len().min(10)]))?;
        }
        // Restore the checkouts that existed before the move, including off-pin heads.
        // Initializing modules here would retry the very clone or LFS download that failed.
        for s in &txn.submodules {
            let dir = resolve_inside(repo.root(), &s.path)?;
            if !dir.join(".git").exists() {
                return Err(format!("Could not restore {} because its checkout is missing.", s.path));
            }
            if git_in(repo, &dir, &["rev-parse", "HEAD"])? != s.head {
                git_in(repo, &dir, &["switch", "--no-recurse-submodules", "--detach", &s.head])
                    .map_err(|e| format!("Could not restore {}: {e}", s.path))?;
            }
        }
        reattach(repo, &txn.submodules);
    }
    if txn.deps_ran || txn.phase == Phase::DepsIncomplete || setup_needed(repo, cfg, "HEAD") {
        if let Err(e) = run_setup_for(repo, cfg, "HEAD", report) {
            let mut t = txn.clone();
            t.phase = Phase::DepsIncomplete;
            save_txn(repo, &t)?;
            return Err(format!("The previous version is back, but its post-sync step failed:\n{e}"));
        }
    }
    clear_txn(repo);
    Ok(())
}

/// Rolls back anything a crash or failure left behind. `Ok(true)` if there was something to undo.
pub fn recover(repo: &Repo, cfg: &BinariesConfig, report: Report) -> Result<bool, String> {
    let _lock = lock_workspace(repo)?;
    recover_locked(repo, cfg, report)
}

fn recover_locked(repo: &Repo, cfg: &BinariesConfig, report: Report) -> Result<bool, String> {
    check_launcher_transaction(repo)?;
    match pending_txn(repo) {
        Some(t) => rollback(repo, cfg, &t, report).map(|_| true),
        None => Ok(false),
    }
}

// ------------------------------------------------------------------ get latest

/// The config a build is checked and installed against: the one in the workspace, with the install folders the
/// target commit's own config adds. A build is made for the commit it's noted on, so a commit that ships files in a
/// new folder (and lists that folder in the same change) must not be refused by a workspace that hasn't pulled the
/// change yet. This grants nothing new: Get Latest is about to check that commit out and run its post_sync step.
/// Only install_roots are taken, and only from a config that passes the same validation as the workspace's.
fn config_for_target(repo: &Repo, cfg: &BinariesConfig, cand: &Candidate) -> BinariesConfig {
    let mut merged = cfg.clone();
    if cand.movement == Movement::Stay {
        return merged;
    }
    // The same file the workspace's config came from (a platform's own file, or the shared one).
    let spec = format!("{}:{}", cand.commit, cfg.path);
    let Ok(out) = repo.git().args(["show", &spec]).quiet().run() else { return merged };
    let Ok(text) = std::str::from_utf8(super::strip_bom(&out.stdout)) else { return merged };
    let Ok(target) = BinariesConfig::parse_at(text, &cfg.path) else { return merged };
    for root in target.install_roots {
        if !merged.install_roots.iter().any(|r| r.eq_ignore_ascii_case(&root)) {
            merged.install_roots.push(root);
        }
    }
    merged
}

pub fn get_latest(
    repo: &Repo,
    cfg: &BinariesConfig,
    src: &dyn AssetSource,
    cache: &Path,
    mode: PullMode,
    dirty: &[String],
    report: Report,
) -> Result<BinSyncOutcome, String> {
    // Held to the end: no other g4v may recover, stage or swap in this workspace meanwhile.
    let _lock = lock_workspace(repo)?;
    recover_locked(repo, cfg, report)?;

    report("Checking the server…".into());
    let remote = repo.fetch().map_err(|e| e.to_string())?;
    if let Some(r) = &remote {
        notes::fetch(repo, r, &cfg.notes_ref).map_err(|e| format!("Could not read build information from the server: {e}"))?;
    }
    let mut st = repo.status().map_err(|e| e.to_string())?;
    if st.branch.head.is_none() {
        return Err("You are not on a branch (detached HEAD). Switch to a branch first.".into());
    }
    if st.has_conflicts() || st.op != crate::git::status::RepoOp::None {
        return Err("Finish resolving the current merge/rebase before getting latest.".into());
    }
    // Before anything is judged by the files' state: a cut-short first checkout makes them look edited.
    if finish_unfinished_checkouts(repo, cfg, report)? {
        st = repo.status().map_err(|e| e.to_string())?;
    }
    let normal = |reason: String| -> Result<BinSyncOutcome, String> {
        let sync = repo.sync(mode, dirty).map_err(|e| e.to_string())?;
        Ok(BinSyncOutcome::Normal { reason, sync })
    };
    if st.branch.upstream.is_none() {
        return normal("this branch isn't on the server".into());
    }
    let head = st.branch.oid.clone().unwrap_or_default();
    let have_index = notes::exists(repo, &cfg.notes_ref);
    let chain = if have_index {
        notes::first_parent(repo, "@{upstream}", CHAIN_LIMIT, &cfg.notes_ref).map_err(|e| e.to_string())?
    } else {
        Vec::new()
    };
    let ready = plan::candidates(&chain, MAX_CANDIDATES);
    let modules = repo.sync_modules(&st).map_err(|e| e.to_string())?;
    let facts = Facts {
        head: head.clone(),
        ahead: st.branch.ahead,
        programmer: modules.local_code.clone().or(source_edit_reason(repo, cfg)?),
        have_index,
        installed_key: install::installed(repo.root(), cfg).map(|m| m.key),
        needs_checkout: modules.needs_checkout,
        head_is_ancestor_of: ready.iter().map(|(_, c)| is_ancestor(repo, &head, &c.commit)).collect(),
        is_ancestor_of_head: ready.iter().map(|(_, c)| is_ancestor(repo, &c.commit, &head)).collect(),
        chain: chain.clone(),
    };
    let candidates = match plan::decide(&facts) {
        Plan::Normal(reason) => return normal(reason),
        Plan::UpToDate => {
            // Up to date can still mean setup never ran here (a fresh clone at the ready commit) or a run failed.
            if setup_needed(repo, cfg, "HEAD") {
                run_setup_for(repo, cfg, "HEAD", report)?;
            }
            return Ok(BinSyncOutcome::UpToDate { waiting: plan::waiting_above(&chain, &head), kept: modules.kept_paths() });
        }
        Plan::NoBuild => return Ok(BinSyncOutcome::NoBuild { building: plan::building(&chain) }),
        Plan::Go(c) => c,
    };

    // Download and verify before touching anything. A pruned or unfinished release falls back to an older build —
    // but only once it's clear the user can see the releases at all, or a missing sign-in looks like a missing build.
    if candidates.iter().any(|c| facts.installed_key.as_deref() != Some(c.note.key.as_str())) {
        src.check_access()?;
    }
    let mut chosen: Option<(Candidate, Option<Staged>)> = None;
    for cand in candidates {
        if facts.installed_key.as_deref() == Some(cand.note.key.as_str()) {
            chosen = Some((cand, None));
            break;
        }
        require_editor_closed(cfg)?;
        let target_cfg = config_for_target(repo, cfg, &cand);
        match install::prepare(&target_cfg, &cand.note, src, cache, &staging_dir(repo), report) {
            Ok(staged) => {
                chosen = Some((cand, Some(staged)));
                break;
            }
            Err(PrepareError::Missing) => continue,
            Err(PrepareError::Failed(e)) => {
                let _ = std::fs::remove_dir_all(staging_dir(repo));
                return Err(e);
            }
        }
    }
    let Some((cand, staged)) = chosen else { return Ok(BinSyncOutcome::NoBuild { building: plan::building(&chain) }) };

    // An artist may keep working while a large editor build downloads. Plan the
    // checkout against the index and child worktrees we are actually about to move.
    let current = repo.status().map_err(|e| e.to_string())?;
    if current.branch != st.branch || current.has_conflicts() || current.op != st.op {
        return Err("The branch changed during Get Latest. Refresh and try again.".into());
    }
    let modules = repo.sync_modules(&current).map_err(|e| e.to_string())?;
    if modules.local_code.is_some() || source_edit_reason(repo, cfg)?.is_some() {
        return Err("Local source work changed during Get Latest. Run it again to sync this checkout.".into());
    }
    let busy = running(&cfg.block_if_running);
    if !busy.is_empty() && (staged.is_some() || modules.required_checkout.is_some()) {
        let _ = std::fs::remove_dir_all(staging_dir(repo));
        return Err(format!("Close {} first, then Get Latest again.", busy.join(" and ")));
    }
    if cand.movement != Movement::Stay {
        let diff =
            repo.git().args(["diff", "--name-only", "-z", "--no-renames", &head, &cand.commit]).quiet().run().map_err(|e| e.to_string())?;
        let changed: std::collections::HashSet<String> = crate::git::split_nul(&diff.stdout).into_iter().collect();
        modules.check_target(repo, &cand.commit).map_err(|e| e.to_string())?;
        let overlap = modules.overlap(&current, dirty, &changed);
        if !overlap.is_empty() {
            let _ = std::fs::remove_dir_all(staging_dir(repo));
            return Ok(BinSyncOutcome::Blocked { overlap });
        }
    }

    let mut txn = Txn {
        phase: Phase::Moving,
        target: cand.commit.clone(),
        key: staged.as_ref().map(|s| s.manifest.key.clone()),
        old_head: head.clone(),
        submodules: record_submodules(repo, &modules.keep)?,
        deps_ran: false,
    };
    save_txn(repo, &txn)?;
    let result = (|| -> Result<(), String> {
        match cand.movement {
            Movement::Stay => {}
            Movement::Forward => {
                report("Updating files…".into());
                repo.git().args(["-c", "submodule.recurse=false", "merge", "--ff-only", &cand.commit]).run().map_err(|e| e.to_string())?;
            }
            Movement::Back => {
                report("Going back to the newest change that has a build…".into());
                repo.git().args(["reset", "--keep", "--no-recurse-submodules", &cand.commit]).run().map_err(|e| e.to_string())?;
            }
        }
        repo.update_submodules_except(&modules.keep).map_err(|e| e.to_string())?;
        reattach(repo, &txn.submodules);
        if setup_needed(repo, cfg, &cand.commit) {
            txn.phase = Phase::Deps;
            txn.deps_ran = true;
            save_txn(repo, &txn)?;
            run_setup_for(repo, cfg, &cand.commit, report)?;
        }
        if let Some(staged) = &staged {
            std::fs::write(new_manifest_path(repo), &staged.manifest_bytes).map_err(|e| e.to_string())?;
            txn.phase = Phase::Swapping;
            save_txn(repo, &txn)?;
            install::swap(repo.root(), &config_for_target(repo, cfg, &cand), staged, &backup_dir(repo), report)?;
        }
        Ok(())
    })();
    if let Err(e) = result {
        return match rollback(repo, cfg, &txn, report) {
            Ok(()) => Err(format!("{e}\n\nThe previous version is back. A newly cloned submodule may still have an incomplete checkout.")),
            Err(r) => Err(format!("{e}\n\nPutting the previous version back also failed:\n{r}")),
        };
    }
    clear_txn(repo);
    install::prune_cache(cache, 3);

    let count = |a: &str, b: &str| -> i64 {
        repo.run(&["rev-list", "--count", &format!("{a}..{b}")]).ok().and_then(|s| s.parse().ok()).unwrap_or(0)
    };
    let moved = match cand.movement {
        Movement::Stay => 0,
        Movement::Forward => count(&head, &cand.commit),
        Movement::Back => -count(&cand.commit, &head),
    };
    Ok(BinSyncOutcome::Synced {
        moved,
        installed: staged.map(|s| s.manifest.key),
        waiting: plan::waiting_above(&chain, &cand.commit),
        kept: modules.kept_paths(),
    })
}

// ------------------------------------------------------------------ launch

/// What fixes a [`LaunchProblem`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchFix {
    /// Get Latest (re)installs the build for this version ("Repair editor" when the install is damaged).
    GetLatest,
    Repair,
    /// Run the project's setup step for this version.
    RunSetup,
    /// Wait, or nothing g4v can do.
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchProblem {
    pub message: String,
    pub fix: LaunchFix,
}

fn problem(message: impl Into<String>, fix: LaunchFix) -> Result<(), LaunchProblem> {
    Err(LaunchProblem { message: message.into(), fix })
}

/// Everything Launch needs to be true, checked off the UI thread (it reads every installed file's size):
/// no unfinished Get Latest, the program present, and — for an editor g4v installed — every file of the build
/// whole, the build the one this version of the project needs, and the setup step done for this version. A
/// programmer's own build (local source edits, or no g4v install) is theirs: only its presence is checked.
pub fn launch_check(repo: &Repo, cfg: &BinariesConfig) -> Result<(), LaunchProblem> {
    if locked_by_other_patiently(repo) {
        return problem(LOCKED, LaunchFix::None);
    }
    check_launch_files(repo, cfg)
}

fn check_launch_files(repo: &Repo, cfg: &BinariesConfig) -> Result<(), LaunchProblem> {
    if let Err(e) = check_launcher_transaction(repo) {
        return problem(e, LaunchFix::None);
    }
    if cfg.launch.is_empty() {
        return problem("this project doesn't say what to launch", LaunchFix::None);
    }
    // Read once: a Get Latest finishing between two reads would otherwise make the second one come back empty.
    if let Some(txn) = pending_txn(repo) {
        return problem(describe_incomplete(&txn), LaunchFix::GetLatest);
    }
    match resolve_inside(repo.root(), &cfg.launch[0]) {
        Ok(p) if p.is_file() => {}
        Ok(_) => return problem("the editor isn't installed yet — Get Latest installs it", LaunchFix::GetLatest),
        Err(e) => return problem(e, LaunchFix::None),
    }
    // Managed: g4v (or Launch.bat) installed this editor, which either record shows. Losing one of the two doesn't
    // turn a damaged install into "someone's own build" that skips every check below.
    let record = |rel: &str| resolve_inside(repo.root(), rel).is_ok_and(|p| p.is_file());
    let managed = record(&cfg.installed_manifest()) || record(&cfg.marker);
    if !managed || source_edit_reason(repo, cfg).ok().flatten().is_some() {
        return Ok(());
    }
    let status = repo.status().map_err(|e| LaunchProblem { message: e.to_string(), fix: LaunchFix::None })?;
    let modules = repo.sync_modules(&status).map_err(|e| LaunchProblem { message: e.to_string(), fix: LaunchFix::None })?;
    if modules.local_code.is_some() {
        return Ok(());
    }
    if let Some(path) = modules.required_checkout {
        return problem(format!("Get Latest to align {path} with the installed editor."), LaunchFix::GetLatest);
    }
    let Some(installed) = install::installed(repo.root(), cfg) else {
        return problem("the installed editor is incomplete or damaged (files are missing or changed)", LaunchFix::Repair);
    };
    if let Some(note) = notes::note_for(repo, &cfg.notes_ref, "HEAD") {
        if note.key != installed.key {
            let why = match note.state {
                NoteState::Ready => "the installed editor was built for a different version of the project",
                _ => "this version of the project has no editor build yet",
            };
            return problem(format!("{why} — Get Latest fixes it"), LaunchFix::GetLatest);
        }
    }
    if !setup_current(repo, cfg) {
        return problem("this version's setup step (engine dependencies) hasn't finished", LaunchFix::RunSetup);
    }
    Ok(())
}

/// Why Launch is unavailable right now, if it is.
pub fn launch_blocker(repo: &Repo, cfg: &BinariesConfig) -> Option<String> {
    launch_check(repo, cfg).err().map(|p| p.message)
}

/// A quit within this time of starting is never someone closing the editor: it didn't come up.
const DIDNT_START: std::time::Duration = std::time::Duration::from_secs(30);
/// After this, an editor that fails was running, and reports its own crash.
const WATCH_FOR: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// An editor g4v just started.
pub struct Launched {
    child: std::process::Child,
    started: std::time::Instant,
    /// Everything the editor prints.
    pub log: PathBuf,
    drive: Option<String>,
}

impl Launched {
    /// Waits for the editor to close (call it on a thread of its own). Says what happened if it failed to start, and
    /// `None` if it ran.
    pub fn wait(mut self) -> Option<String> {
        let status = self.child.wait().ok()?;
        let ran = self.started.elapsed();
        if ran > WATCH_FOR || (status.success() && ran > DIDNT_START) {
            return None;
        }
        let text = std::fs::read(&self.log).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        let mut tail: Vec<&str> = text.lines().rev().filter(|l| !l.trim().is_empty()).take(15).collect();
        tail.reverse();
        let mut msg = format!("The editor closed {} seconds after starting ({status}).", ran.as_secs());
        if let Some(d) = &self.drive {
            msg.push_str(&format!(
                " This project is on a drive formatted as {d}, which Unreal may not work on. If it keeps happening, try it on an APFS drive."
            ));
        }
        if tail.is_empty() {
            msg.push_str("\nIt didn't say why.");
        } else {
            msg.push_str(&format!("\n\nThe last thing it said:\n{}", tail.join("\n")));
        }
        msg.push_str(&format!("\n\nFull log: {}", self.log.display()));
        Some(msg)
    }
}

pub fn launch(repo: &Repo, cfg: &BinariesConfig) -> Result<Launched, String> {
    let _lock = lock_workspace(repo)?;
    check_launch_files(repo, cfg).map_err(|p| format!("Can't launch: {}", p.message))?;
    let mut c = program(repo, &cfg.launch)?;
    let log = repo.meta_dir().join("editor-launch.log");
    let out = std::fs::File::create(&log).map_err(|e| format!("{}: {e}", log.display()))?;
    let err = out.try_clone().map_err(|e| format!("{}: {e}", log.display()))?;
    c.stdin(std::process::Stdio::null()).stdout(out).stderr(err);
    let child = c.spawn().map_err(|e| format!("Could not start {}: {e}", cfg.launch[0]))?;
    Ok(Launched { child, started: std::time::Instant::now(), log, drive: crate::git::sidecars::unsuitable_drive(repo.root()) })
}
