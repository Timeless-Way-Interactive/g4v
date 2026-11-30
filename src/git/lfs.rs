//! Git LFS: exclusive file locks ("check out" in Perforce terms) and tracking.

use super::{GitError, GitResult, Repo};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lock {
    pub id: String,
    pub path: String,
    pub owner: String,
    pub locked_at: String,
    /// Held by the current user.
    pub ours: bool,
}

#[derive(Deserialize)]
struct RawOwner {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct RawLock {
    #[serde(default)]
    id: String,
    path: String,
    #[serde(default)]
    owner: Option<RawOwner>,
    #[serde(default)]
    locked_at: String,
}

#[derive(Deserialize)]
struct Verified {
    #[serde(default)]
    ours: Vec<RawLock>,
    #[serde(default)]
    theirs: Vec<RawLock>,
}

fn convert(r: RawLock, ours: bool) -> Lock {
    Lock { id: r.id, path: r.path, owner: r.owner.map(|o| o.name).unwrap_or_default(), locked_at: r.locked_at, ours }
}

/// Parses `git lfs locks --verify --json`.
pub fn parse_verified_locks(json: &str) -> Option<Vec<Lock>> {
    let v: Verified = serde_json::from_str(json).ok()?;
    let mut out: Vec<Lock> = v.ours.into_iter().map(|r| convert(r, true)).collect();
    out.extend(v.theirs.into_iter().map(|r| convert(r, false)));
    Some(out)
}

/// Parses `git lfs locks --json` (no ownership info; compared by name).
pub fn parse_plain_locks(json: &str, me: Option<&str>) -> Option<Vec<Lock>> {
    let v: Vec<RawLock> = serde_json::from_str(json).ok()?;
    Some(
        v.into_iter()
            .map(|r| {
                let ours = me.is_some_and(|m| r.owner.as_ref().is_some_and(|o| o.name.eq_ignore_ascii_case(m)));
                convert(r, ours)
            })
            .collect(),
    )
}

/// Parses `git check-attr -z` output into path -> value.
pub fn parse_check_attr(bytes: &[u8]) -> HashMap<String, String> {
    let parts = super::split_nul_keep_empty(bytes);
    let mut out = HashMap::new();
    for chunk in parts.chunks(3) {
        if chunk.len() == 3 {
            out.insert(chunk[0].clone(), chunk[2].clone());
        }
    }
    out
}

/// How many lock requests run at the same time. Each lock or unlock is a round trip to the server, so checking out a
/// folder of a few hundred files one by one would take minutes.
const LOCK_PARALLELISM: usize = 8;

/// Runs `op` for every path on `threads` threads. Returns (succeeded, failures), both in the order of `paths`.
fn for_each_path<E: ToString>(
    paths: &[String],
    threads: usize,
    op: impl Fn(&str) -> Result<(), E> + Sync,
) -> (Vec<String>, Vec<(String, String)>) {
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Result<(), String>>>> = Mutex::new(vec![None; paths.len()]);
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1).min(paths.len()) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                let Some(p) = paths.get(i) else { break };
                let r = op(p).map_err(|e| e.to_string());
                if let Ok(mut all) = results.lock() {
                    all[i] = Some(r);
                }
            });
        }
    });
    let results = results.into_inner().unwrap_or_else(|e| e.into_inner());
    let mut ok = Vec::new();
    let mut failed = Vec::new();
    for (p, r) in paths.iter().zip(results) {
        match r {
            Some(Ok(())) => ok.push(p.clone()),
            Some(Err(e)) => failed.push((p.clone(), e)),
            None => failed.push((p.clone(), "the request did not finish".to_string())),
        }
    }
    (ok, failed)
}

/// Makes a working-tree file writable for its owner, or read-only. Missing files are left alone.
fn set_writable(path: &std::path::Path, writable: bool) {
    let Ok(meta) = std::fs::metadata(path) else { return };
    let mut perms = meta.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = perms.mode();
        perms.set_mode(if writable { mode | 0o200 } else { mode & !0o222 });
    }
    #[cfg(not(unix))]
    perms.set_readonly(!writable);
    let _ = std::fs::set_permissions(path, perms);
}

impl Repo {
    /// Whether this repository is configured for Git LFS at all.
    pub fn uses_lfs(&self) -> bool {
        let attrs = std::fs::read_to_string(self.root().join(".gitattributes")).unwrap_or_default();
        attrs.contains("filter=lfs") || attrs.contains("lockable")
    }

    /// Whether `git lfs` is installed.
    pub fn lfs_installed(&self) -> bool {
        self.git().args(["lfs", "version"]).quiet().run().is_ok()
    }

    /// Lists all locks on the server.
    pub fn lfs_locks(&self) -> GitResult<Vec<Lock>> {
        // With `--json`, git-lfs prints an empty list and reports success even when the server could not be reached
        // or refused the request. An empty answer is therefore never taken at face value: it is confirmed with the
        // plain-text form of the same command, which does report errors. Otherwise "offline" would look exactly like
        // "nobody has anything checked out", and the guard against submitting files locked by someone else would
        // silently switch off.
        //
        // `--verify` tells us which locks are ours; not every server supports it.
        if let Ok(out) = self.git().args(["lfs", "locks", "--verify", "--json"]).quiet().run() {
            if let Some(v) = parse_verified_locks(&out.text()) {
                if !v.is_empty() || self.git().args(["lfs", "locks", "--verify"]).quiet().run().is_ok() {
                    return Ok(v);
                }
            }
        }
        let out = self.git().args(["lfs", "locks", "--json"]).quiet().run()?;
        let me = self.config_get("user.name");
        let locks = parse_plain_locks(&out.text(), me.as_deref()).ok_or_else(|| GitError {
            command: "git lfs locks --json".into(),
            code: None,
            stderr: "Could not read lock list from the server".into(),
            stdout: out.text(),
        })?;
        if locks.is_empty() {
            self.git().args(["lfs", "locks"]).quiet().run()?;
        }
        Ok(locks)
    }

    /// Locks files. Returns (locked, failures).
    ///
    /// Goes through the LFS locking API in parallel when it can (see [`lfs_api`] for why parallel `git lfs lock`
    /// processes are unsafe), otherwise through `git lfs lock` one file at a time.
    pub fn lfs_lock(&self, paths: &[String]) -> (Vec<String>, Vec<(String, String)>) {
        if paths.is_empty() {
            return (vec![], vec![]);
        }
        if let Some(api) = self.lfs_api() {
            let started = std::time::Instant::now();
            match api.verify_locks() {
                Ok((ours, theirs)) => {
                    let (ok, failed) = for_each_path(paths, LOCK_PARALLELISM, |p| {
                        if ours.iter().any(|l| l.path == p) {
                            return Ok(());
                        }
                        if let Some(l) = theirs.iter().find(|l| l.path == p) {
                            return Err(format!("Already locked by {}", l.owner_name()));
                        }
                        api.lock(p).map(|_| ())
                    });
                    for p in &ok {
                        set_writable(&self.abs(p), true);
                    }
                    self.after_api_batch("lock", paths.len(), &failed, started);
                    return (ok, failed);
                }
                Err(e) => self.log_api_fallback("lock", &e),
            }
        }
        for_each_path(paths, 1, |p| self.git().args(["lfs", "lock", "--json", "--"]).arg(p).run().map(|_| ()))
    }

    /// Unlocks files. `force` breaks someone else's lock (admin).
    ///
    /// Like [`Repo::lfs_lock`], this prefers the LFS locking API. Unlike `git lfs unlock`, it releases a lock even
    /// when the file still has local changes: g4v already warns about that before releasing.
    pub fn lfs_unlock(&self, paths: &[String], force: bool) -> (Vec<String>, Vec<(String, String)>) {
        if paths.is_empty() {
            return (vec![], vec![]);
        }
        if let Some(api) = self.lfs_api() {
            let started = std::time::Instant::now();
            match api.verify_locks() {
                Ok((ours, theirs)) => {
                    let (ok, failed) = for_each_path(paths, LOCK_PARALLELISM, |p| {
                        if let Some(l) = ours.iter().find(|l| l.path == p) {
                            return api.unlock(&l.id, force);
                        }
                        match theirs.iter().find(|l| l.path == p) {
                            Some(l) if force => api.unlock(&l.id, true),
                            Some(l) => Err(format!("Locked by {}, not you", l.owner_name())),
                            // Nobody holds it any more: the file is already released.
                            None => Ok(()),
                        }
                    });
                    self.make_released_read_only(&ok);
                    self.after_api_batch("unlock", paths.len(), &failed, started);
                    return (ok, failed);
                }
                Err(e) => self.log_api_fallback("unlock", &e),
            }
        }
        for_each_path(paths, 1, |p| {
            let mut cmd = self.git().args(["lfs", "unlock", "--json"]);
            if force {
                cmd = cmd.arg("--force");
            }
            cmd.arg("--").arg(p).run().map(|_| ())
        })
    }

    /// A client for the LFS locking API, set up the way git-lfs would talk to the server. `None` when the endpoint is
    /// not plain HTTP(S) (SSH) or no credentials are available; callers then use the git-lfs CLI.
    fn lfs_api(&self) -> Option<super::lfs_api::LfsApi> {
        let env = self.git().args(["lfs", "env"]).quiet().run().ok()?;
        let endpoint = super::lfs_api::parse_endpoint(&env.text())?;
        let auth = if endpoint.basic_auth {
            let out = self.git().args(["credential", "fill"]).stdin(format!("url={}\n\n", endpoint.url).into_bytes()).quiet().run().ok()?;
            let text = out.text();
            let field = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)).map(str::to_string);
            Some(super::lfs_api::basic_auth_header(&field("username=").unwrap_or_default(), &field("password=")?))
        } else {
            None
        };
        let git_ref = self.git().args(["symbolic-ref", "--quiet", "HEAD"]).quiet().run().ok().map(|o| o.text().trim().to_string());
        Some(super::lfs_api::LfsApi::new(&endpoint.url, auth, git_ref.filter(|r| !r.is_empty())))
    }

    /// git-lfs makes lockable files read-only while you don't hold their lock; do the same for released files.
    fn make_released_read_only(&self, paths: &[String]) {
        if paths.is_empty() || self.config_get("lfs.setlockablereadonly").is_some_and(|v| v.eq_ignore_ascii_case("false")) {
            return;
        }
        if let Ok(lockable) = self.lockable_paths(paths) {
            for p in paths.iter().filter(|p| lockable.contains(*p)) {
                set_writable(&self.abs(p), false);
            }
        }
    }

    /// Logs an API batch for the Log tab, then refreshes git-lfs's lock cache (one process, so no write race). The
    /// cache decides which files git-lfs leaves writable after a checkout or pull.
    fn after_api_batch(&self, verb: &str, total: usize, failed: &[(String, String)], started: std::time::Instant) {
        let output = failed.iter().take(20).map(|(p, e)| format!("{p}: {e}")).collect::<Vec<_>>().join("\n");
        self.log.push(super::CmdLogEntry {
            time: chrono::Local::now(),
            repo: self.name(),
            command: format!("LFS locking API: {verb} {total} file(s), {} failed", failed.len()),
            ok: failed.is_empty(),
            millis: started.elapsed().as_millis(),
            output,
        });
        let _ = self.git().args(["lfs", "locks", "--verify", "--json"]).quiet().run();
    }

    fn log_api_fallback(&self, verb: &str, error: &str) {
        self.log.push(super::CmdLogEntry {
            time: chrono::Local::now(),
            repo: self.name(),
            command: format!("LFS locking API: {verb} (falling back to git lfs {verb}, one file at a time)"),
            ok: false,
            millis: 0,
            output: error.to_string(),
        });
    }

    fn check_attr(&self, attr: &str, paths: &[String]) -> GitResult<HashMap<String, String>> {
        if paths.is_empty() {
            return Ok(HashMap::new());
        }
        let out = self.git().args(["check-attr", "-z", "--stdin", attr]).stdin_paths(paths).quiet().run()?;
        Ok(parse_check_attr(&out.stdout))
    }

    /// Paths marked `lockable` in .gitattributes.
    pub fn lockable_paths(&self, paths: &[String]) -> GitResult<HashSet<String>> {
        Ok(self.check_attr("lockable", paths)?.into_iter().filter(|(_, v)| v == "set" || v == "true").map(|(k, _)| k).collect())
    }

    /// Paths stored through Git LFS.
    pub fn lfs_tracked_paths(&self, paths: &[String]) -> GitResult<HashSet<String>> {
        Ok(self.check_attr("filter", paths)?.into_iter().filter(|(_, v)| v == "lfs").map(|(k, _)| k).collect())
    }

    /// `git lfs track <pattern>` (optionally lockable). Edits .gitattributes.
    pub fn lfs_track(&self, pattern: &str, lockable: bool) -> GitResult<()> {
        let mut cmd = self.git().args(["lfs", "track"]);
        if lockable {
            cmd = cmd.arg("--lockable");
        }
        cmd.arg(pattern).run()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_verified() {
        let j = r#"{"ours":[{"id":"1","path":"a.psd","owner":{"name":"me"},"locked_at":"2024"}],"theirs":[{"id":"2","path":"b.psd","owner":{"name":"bob"},"locked_at":"2024"}]}"#;
        let v = parse_verified_locks(j).unwrap();
        assert_eq!(v.len(), 2);
        assert!(v[0].ours);
        assert!(!v[1].ours);
        assert_eq!(v[1].owner, "bob");
    }

    #[test]
    fn batches_keep_order_and_report_each_failure() {
        let paths: Vec<String> = (0..100).map(|i| format!("f{i}.psd")).collect();
        let (ok, failed) = for_each_path(&paths, LOCK_PARALLELISM, |p| {
            if p.ends_with("7.psd") {
                Err(GitError { command: "lock".into(), code: Some(1), stderr: format!("{p} is locked"), stdout: String::new() })
            } else {
                Ok(())
            }
        });
        assert_eq!(ok.len(), 90);
        assert_eq!(failed.len(), 10);
        assert_eq!(ok[0], "f0.psd");
        assert_eq!(failed[0], ("f7.psd".to_string(), "f7.psd is locked".to_string()));
        assert_eq!(for_each_path::<String>(&[], 8, |_| Ok(())), (vec![], vec![]));
    }

    #[test]
    fn parses_plain() {
        let j = r#"[{"id":"1","path":"a.psd","owner":{"name":"Me"},"locked_at":"x"}]"#;
        let v = parse_plain_locks(j, Some("me")).unwrap();
        assert!(v[0].ours);
    }

    #[test]
    fn parses_check_attr() {
        let raw = b"a.psd\0lockable\0set\0b.txt\0lockable\0unspecified\0";
        let m = parse_check_attr(raw);
        assert_eq!(m.get("a.psd").map(String::as_str), Some("set"));
        assert_eq!(m.get("b.txt").map(String::as_str), Some("unspecified"));
    }
}
