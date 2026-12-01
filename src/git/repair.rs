//! Finishing a checkout that never completed.
//!
//! A first checkout fails or is cut short most often while Git LFS downloads the art: g4v closed during a long clone,
//! a dropped connection, a sign-in that expired. Git then leaves the repository at the right commit with a file list
//! that doesn't describe the files. Either the index was never written (every file looks deleted, the files that did
//! arrive look new) or LFS files are empty, still placeholders, or recorded with sizes they don't have (thousands of
//! files look edited). `git submodule update` sees the right commit and does nothing, so nothing ever repairs it, and
//! the apparent edits make the workspace look like someone's work in progress.
//!
//! [`Repo::find_unfinished_checkout`] looks for those traces, and [`Repo::finish_checkout`] removes them. Neither
//! ever changes a file someone may have edited: a missing index is rebuilt from `HEAD` without touching any file
//! (Git then compares every file's content), files are only downloaded again where what's on disk can't be anyone's
//! work (an empty or placeholder LFS file, or one that's missing while the file list itself was missing), and files
//! that merely look edited are re-checked by Git through the LFS filter, so real edits stay edits.

use super::{GitResult, Repo};
use std::path::Path;

/// Git's empty tree.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8a69de6e2c3db04";
/// An index this small can hold only a handful of entries; only then is it worth asking whether it holds none.
const SMALL_INDEX: u64 = 64 * 1024;
/// LFS placeholder (pointer) files are a few lines; anything longer is content.
const MAX_POINTER: u64 = 1024;
const POINTER_PREFIX: &[u8] = b"version https://git-lfs.github.com/spec/";

/// The traces of an unfinished checkout in one repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Unfinished {
    /// `HEAD` has files but the index lists none: the checkout never wrote it.
    pub index_missing: bool,
    /// LFS files whose content never arrived (empty or a placeholder on disk), to download again.
    pub download: Vec<String>,
    /// LFS files that look edited but may only have stale sizes in the index, for Git to compare again.
    pub recheck: Vec<String>,
}

impl Unfinished {
    pub fn is_empty(&self) -> bool {
        !self.index_missing && self.download.is_empty() && self.recheck.is_empty()
    }

    /// Will finishing write files (as opposed to only correcting the file list)?
    pub fn writes_files(&self) -> bool {
        self.index_missing || !self.download.is_empty()
    }
}

/// What [`Repo::finish_checkout`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Finished {
    pub rebuilt_index: bool,
    pub downloaded: usize,
    /// Files that only looked edited and turned out not to be.
    pub cleared: usize,
}

/// Is this an LFS placeholder rather than the file's content?
pub fn is_lfs_pointer(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() <= MAX_POINTER => std::fs::read(path).is_ok_and(|b| b.starts_with(POINTER_PREFIX)),
        _ => false,
    }
}

/// An ordinary changed entry from `git status --porcelain=v2 -z`: (XY, submodule field, path).
fn ordinary_entries(raw: &[u8]) -> Vec<(String, String, String)> {
    raw.split(|b| *b == 0)
        .filter_map(|rec| {
            let line = String::from_utf8_lossy(rec);
            let rest = line.strip_prefix("1 ")?;
            let parts: Vec<&str> = rest.splitn(8, ' ').collect();
            (parts.len() == 8).then(|| (parts[0].to_string(), parts[1].to_string(), parts[7].to_string()))
        })
        .collect()
}

impl Repo {
    /// Does `HEAD` name a commit with files while the index lists none?
    fn index_is_missing(&self) -> GitResult<bool> {
        let Ok(tree) = self.git().args(["rev-parse", "--verify", "--quiet", "HEAD^{tree}"]).quiet().run() else {
            return Ok(false); // no commit yet
        };
        if tree.text().trim() == EMPTY_TREE {
            return Ok(false);
        }
        match std::fs::metadata(self.git_dir().join("index")) {
            Err(_) => Ok(true),
            Ok(m) if m.len() <= SMALL_INDEX => Ok(self.git().args(["ls-files", "-z"]).stdout_limit(64).quiet().run()?.stdout.is_empty()),
            Ok(_) => Ok(false),
        }
    }

    /// Looks for the traces of a checkout that never completed (see the module documentation). Only reads.
    pub fn find_unfinished_checkout(&self) -> GitResult<Unfinished> {
        if self.index_is_missing()? {
            // Until the index is rebuilt every file looks deleted; what else is left is worked out after that.
            return Ok(Unfinished { index_missing: true, ..Default::default() });
        }
        self.scan_lfs_residue(false)
    }

    /// LFS files that look changed though nobody changed them. `missing_too`: also those not on disk at all, which is
    /// only safe to assume when the index itself was missing (otherwise a missing file may be a deliberate deletion).
    fn scan_lfs_residue(&self, missing_too: bool) -> GitResult<Unfinished> {
        let mut found = Unfinished::default();
        if !self.uses_lfs() {
            return Ok(found);
        }
        // Without --no-optional-locks: Git may save what it re-checks, so files that are fine stop costing time.
        let out = self.git().args(["status", "--porcelain=v2", "-z", "--untracked-files=no", "--ignore-submodules=all"]).quiet().run()?;
        // Only unstaged changes (X is '.'), in ordinary files: the index still says exactly what HEAD says.
        let changed: Vec<(char, String)> = ordinary_entries(&out.stdout)
            .into_iter()
            .filter(|(xy, sub, _)| sub == "N..." && (xy == ".M" || xy == ".D"))
            .map(|(xy, _, path)| (xy.chars().nth(1).unwrap_or('.'), path))
            .collect();
        if changed.is_empty() {
            return Ok(found);
        }
        let paths: Vec<String> = changed.iter().map(|(_, p)| p.clone()).collect();
        let lfs = self.lfs_tracked_paths(&paths)?;
        let mut maybe_same = Vec::new();
        for (y, path) in changed.into_iter().filter(|(_, p)| lfs.contains(p)) {
            let abs = self.abs(&path);
            match y {
                'D' if missing_too => found.download.push(path),
                'M' if std::fs::metadata(&abs).is_ok_and(|m| m.len() == 0) || is_lfs_pointer(&abs) => found.download.push(path),
                'M' => maybe_same.push(path),
                _ => {}
            }
        }
        // Content of another size is a real edit. Re-checking it would only make Git hash it on every status.
        let sizes = self.indexed_lfs_sizes(&maybe_same)?;
        found.recheck = maybe_same
            .into_iter()
            .filter(|p| sizes.get(p).is_some_and(|n| std::fs::metadata(self.abs(p)).is_ok_and(|m| m.len() == *n)))
            .collect();
        Ok(found)
    }

    /// The content size each LFS placeholder in the index records, for the paths whose entry is a placeholder.
    fn indexed_lfs_sizes(&self, paths: &[String]) -> GitResult<std::collections::HashMap<String, u64>> {
        let mut sizes = std::collections::HashMap::new();
        if paths.is_empty() {
            return Ok(sizes);
        }
        let query = |batch: &str, list: &[&String]| {
            let input: String = list.iter().map(|p| format!(":{p}\n")).collect();
            self.git().args(["cat-file", batch]).stdin(input.into_bytes()).quiet().run()
        };
        // Sizes first, so a big file committed without LFS is never read whole.
        let checked = query("--batch-check", &paths.iter().collect::<Vec<_>>())?;
        let small: Vec<&String> = paths
            .iter()
            .zip(checked.text().lines())
            .filter(|(_, l)| l.split(' ').nth(2).and_then(|n| n.parse::<u64>().ok()).is_some_and(|n| n <= MAX_POINTER))
            .map(|(p, _)| p)
            .collect();
        if small.is_empty() {
            return Ok(sizes);
        }
        // "<oid> blob <len>\n<content>\n" per path, in order.
        let out = query("--batch", &small)?.stdout;
        let mut at = 0;
        for p in small {
            let Some(nl) = out[at..].iter().position(|b| *b == b'\n') else { break };
            let header = String::from_utf8_lossy(&out[at..at + nl]).into_owned();
            at += nl + 1;
            let Some(len) = header.split(' ').nth(2).and_then(|n| n.parse::<usize>().ok()) else { continue };
            let body = &out[at..(at + len).min(out.len())];
            at = (at + len + 1).min(out.len());
            if body.starts_with(POINTER_PREFIX) {
                let text = String::from_utf8_lossy(body);
                if let Some(n) = text.lines().find_map(|l| l.strip_prefix("size ")).and_then(|n| n.trim().parse().ok()) {
                    sizes.insert(p.clone(), n);
                }
            }
        }
        Ok(sizes)
    }

    /// Removes the traces [`Repo::find_unfinished_checkout`] found. Downloads can take long; `report` hears about
    /// them as they go.
    pub fn finish_checkout(&self, found: &Unfinished, report: &dyn Fn(String)) -> GitResult<Finished> {
        let mut done = Finished::default();
        let mut todo = found.clone();
        if found.index_missing {
            report(format!("Rebuilding {}'s file list after a download that didn't finish…", self.name()));
            // A mixed reset writes the index from HEAD and leaves every file as it is.
            self.git().args(["reset", "--quiet", "--mixed"]).ok_codes(&[0, 1]).run()?;
            done.rebuilt_index = true;
            todo = self.scan_lfs_residue(true)?;
        }
        if !todo.recheck.is_empty() {
            report(format!("Checking {} file(s) in {} that only look changed…", todo.recheck.len(), self.name()));
            done.cleared = self.recheck_entries(&todo.recheck)?;
        }
        if !todo.download.is_empty() {
            self.download_again(&todo.download, report)?;
            done.downloaded = todo.download.len();
        }
        Ok(done)
    }

    /// Enters each file's index entry again unchanged but without its recorded size and times, which makes Git compare
    /// the file's content (through the LFS filter) the next time it looks. Returns how many turned out unchanged.
    fn recheck_entries(&self, paths: &[String]) -> GitResult<usize> {
        let wanted: std::collections::HashSet<&str> = paths.iter().map(String::as_str).collect();
        let listing = self.git().args(["ls-files", "--stage", "-z"]).quiet().run()?;
        let mut info = Vec::new();
        for rec in listing.stdout.split(|b| *b == 0) {
            // <mode> SP <object> SP <stage> TAB <path>
            let rec = String::from_utf8_lossy(rec);
            let Some((meta, path)) = rec.split_once('\t') else { continue };
            let mut m = meta.split(' ');
            let (Some(mode), Some(oid), Some("0")) = (m.next(), m.next(), m.next()) else { continue };
            if wanted.contains(path) {
                info.extend_from_slice(format!("{mode} {oid}\t{path}").as_bytes());
                info.push(0);
            }
        }
        if info.is_empty() {
            return Ok(0);
        }
        self.git().args(["update-index", "-z", "--index-info"]).stdin(info).run()?;
        // Exit code 1: some files really are changed. They stay listed as changed, as they should.
        self.git().args(["update-index", "-q", "--refresh"]).ok_codes(&[0, 1]).quiet().run()?;
        let still = self.scan_lfs_residue(false)?;
        let left: std::collections::HashSet<&String> = still.recheck.iter().chain(&still.download).collect();
        Ok(paths.iter().filter(|p| !left.contains(p)).count())
    }

    /// Checks files out of the index again, which downloads their LFS content.
    fn download_again(&self, paths: &[String], report: &dyn Fn(String)) -> GitResult<()> {
        let total = paths.len();
        let name = self.name();
        report(format!("Downloading {total} file(s) in {name} that an earlier download didn't finish…"));
        // git-lfs appends one line per file to GIT_LFS_PROGRESS ("download <n>/<total> <bytes>/<bytes> <name>").
        let dir = tempfile::tempdir().map_err(|e| super::ops::user_error("checkout", &e.to_string()))?;
        let progress = dir.path().join("lfs-progress");
        let cmd = self
            .git()
            .args(["checkout", "--pathspec-from-file=-", "--pathspec-file-nul", "--"])
            .stdin_paths(paths)
            .env("GIT_LFS_PROGRESS", &progress);
        std::thread::scope(|s| {
            let job = s.spawn(move || cmd.run());
            let mut last = String::new();
            while !job.is_finished() {
                std::thread::sleep(std::time::Duration::from_millis(500));
                if let Some(line) = std::fs::read_to_string(&progress).ok().and_then(|t| t.lines().last().map(str::to_owned)) {
                    if line != last {
                        if let Some(n) = line.split(' ').nth(1).and_then(|f| f.split('/').next()) {
                            report(format!("Downloading files in {name} that an earlier download didn't finish: {n} of {total}…"));
                        }
                        last = line;
                    }
                }
            }
            job.join().unwrap_or_else(|_| Err(super::ops::user_error("checkout", "the download stopped unexpectedly")))
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_ordinary_entries_with_their_submodule_field() {
        let raw = b"1 .M N... 100644 100644 100644 a a Content/x y.uasset\0\
1 .M SC.. 160000 160000 160000 a b Plugins/Lib\0\
? new.txt\0\
2 R. N... 100644 100644 100644 a a R100 to\0from\0";
        assert_eq!(
            ordinary_entries(raw),
            [
                (".M".to_string(), "N...".to_string(), "Content/x y.uasset".to_string()),
                (".M".to_string(), "SC..".to_string(), "Plugins/Lib".to_string())
            ]
        );
    }

    #[test]
    fn recognizes_lfs_placeholders() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("a.uasset");
        std::fs::write(&p, "version https://git-lfs.github.com/spec/v1\noid sha256:abc\nsize 3\n").unwrap();
        assert!(is_lfs_pointer(&p));
        std::fs::write(&p, b"\x89PNG real content").unwrap();
        assert!(!is_lfs_pointer(&p));
        assert!(!is_lfs_pointer(&tmp.path().join("missing")));
    }
}
