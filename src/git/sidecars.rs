//! macOS "AppleDouble" files on drives that can't hold macOS file metadata.
//!
//! On exFAT and similar drives macOS keeps a file's extended attributes in a second file next to it: `Rock.uasset`
//! gets `._Rock.uasset`. Nobody makes these on purpose and they can't be prevented, but Git lists thousands of them
//! as new files, reports errors for the ones among its own pack files, and Unreal may take `._Plugin.uplugin` for a
//! plugin. On such a drive g4v has Git ignore them (in the clone's own `info/exclude`, which is never submitted) and
//! deletes them.
//!
//! Only files that are nothing but such a container are deleted: named `._*`, with the AppleDouble signature, not
//! tracked by Git, and without a resource fork, the one part that can hold real content.

use super::{GitResult, Repo};
use std::path::{Path, PathBuf};

const PATTERN: &str = "._*";
const MAGIC: [u8; 4] = [0x00, 0x05, 0x16, 0x07];
const RESOURCE_FORK: u32 = 2;
/// The size of the placeholder macOS writes where there is no resource fork.
const EMPTY_FORK: u32 = 286;

/// The format of the drive holding `path`, if it's one where macOS needs these files ("exfat", "msdos", …).
#[cfg(target_os = "macos")]
pub fn unsuitable_drive(path: &Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `c` is NUL terminated and `fs` is a writable statfs, which the call fills in when it returns 0.
    let fs = unsafe {
        if libc::statfs(c.as_ptr(), fs.as_mut_ptr()) != 0 {
            return None;
        }
        fs.assume_init()
    };
    let name: Vec<u8> = fs.f_fstypename.iter().take_while(|b| **b != 0).map(|b| *b as u8).collect();
    let name = String::from_utf8_lossy(&name).to_lowercase();
    (!name.is_empty() && name != "apfs" && name != "hfs").then_some(name)
}

#[cfg(not(target_os = "macos"))]
pub fn unsuitable_drive(_path: &Path) -> Option<String> {
    None
}

/// Is this file only a container for macOS metadata, with nothing in it anyone could miss?
pub fn is_sidecar(path: &Path) -> bool {
    use std::io::Read;
    let named = path.file_name().is_some_and(|n| n.to_string_lossy().starts_with("._"));
    if !named || !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let mut head = Vec::new();
    let Ok(file) = std::fs::File::open(path) else { return false };
    if file.take(1024).read_to_end(&mut head).is_err() || head.len() < 26 || head[..4] != MAGIC {
        return false;
    }
    let u32_at = |at: usize| head.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    // 24 bytes of signature, version and filler, the number of entries, then 12 bytes (id, offset, length) for each.
    let count = u16::from_be_bytes([head[24], head[25]]) as usize;
    (0..count).all(|i| match (u32_at(26 + i * 12), u32_at(34 + i * 12)) {
        (Some(RESOURCE_FORK), Some(len)) => len <= EMPTY_FORK,
        (Some(_), Some(_)) => true,
        _ => false,
    })
}

fn remove_sidecars_in(dir: &Path, recurse: bool) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let mut removed = 0;
    for e in entries.flatten() {
        let path = e.path();
        if recurse && e.file_type().is_ok_and(|t| t.is_dir()) {
            removed += remove_sidecars_in(&path, true);
        } else if is_sidecar(&path) && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// `git_dir` and the ones of every submodule cloned into it, at any depth.
fn git_dirs(git_dir: &Path) -> Vec<PathBuf> {
    fn collect(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if dir.join("HEAD").is_file() && dir.join("objects").is_dir() {
            out.push(dir.to_path_buf());
            collect_children(&dir.join("modules"), depth, out);
        } else {
            // A submodule's name may contain slashes ("Tools/g4v"): a folder on the way to one.
            collect_children(dir, depth, out);
        }
    }
    fn collect_children(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth >= 16 {
            return;
        }
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                collect(&e.path(), depth + 1, out);
            }
        }
    }
    let mut out = Vec::new();
    collect(git_dir, 0, &mut out);
    out
}

/// Adds the pattern to a git folder's `info/exclude`, once.
fn exclude_sidecars(git_dir: &Path) -> std::io::Result<()> {
    let path = git_dir.join("info").join("exclude");
    let mut text = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    if text.split(|b| *b == b'\n').any(|l| l.trim_ascii() == PATTERN.as_bytes()) {
        return Ok(());
    }
    if !text.is_empty() && !text.ends_with(b"\n") {
        text.push(b'\n');
    }
    text.extend_from_slice(b"# Added by g4v: macOS metadata files on a drive that can't store it any other way.\n");
    text.extend_from_slice(format!("{PATTERN}\n").as_bytes());
    std::fs::create_dir_all(git_dir.join("info"))?;
    std::fs::write(path, text)
}

impl Repo {
    /// Has Git ignore these files here and in every submodule, and deletes those among Git's own files. Touches a few
    /// small folders only, so it can run before the first `git status`.
    pub fn tidy_git_folders(&self) -> usize {
        let mut removed = 0;
        for dir in git_dirs(self.git_dir()) {
            // A read-only or damaged folder is reported by the Git commands that need it.
            let _ = exclude_sidecars(&dir);
            // This folder, and the ones leading to it from the project's own git folder.
            for d in dir.ancestors().take_while(|d| d.starts_with(self.git_dir())) {
                removed += remove_sidecars_in(d, false);
            }
            for (sub, recurse) in [("info", false), ("objects", true), ("refs", true), ("logs", true)] {
                removed += remove_sidecars_in(&dir.join(sub), recurse);
            }
        }
        removed
    }

    /// Deletes these files from this repository's own working folder (not its submodules'). Git finds them, so one
    /// that is tracked is never touched.
    pub fn remove_worktree_sidecars(&self) -> GitResult<usize> {
        let out = self.git().args(["ls-files", "-z", "--others", "--ignored", "--exclude", PATTERN]).quiet().run()?;
        let found = super::split_nul(&out.stdout);
        Ok(found.iter().map(|p| self.abs(p)).filter(|p| is_sidecar(p) && std::fs::remove_file(p).is_ok()).count())
    }

    /// This repository and every submodule that's checked out.
    pub fn with_submodules(&self) -> Vec<Repo> {
        let mut all = vec![self.clone()];
        for (flag, _, path) in self.module_states().unwrap_or_default() {
            if flag != '-' {
                all.extend(Repo::open(&self.abs(&path), self.cmd_log().clone()));
            }
        }
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What macOS writes: a Finder info entry holding the attributes and a resource fork of `fork` bytes.
    fn sidecar(fork: u32) -> Vec<u8> {
        let mut b = vec![0, 5, 0x16, 7, 0, 2, 0, 0];
        b.extend_from_slice(b"Mac OS X        ");
        b.extend_from_slice(&2u16.to_be_bytes());
        for n in [9u32, 50, 3760, 2, 3810, fork] {
            b.extend_from_slice(&n.to_be_bytes());
        }
        b.resize(4096, 0);
        b
    }

    #[test]
    fn only_empty_metadata_containers_are_sidecars() {
        let tmp = tempfile::tempdir().unwrap();
        let check = |name: &str, body: &[u8]| {
            let p = tmp.path().join(name);
            std::fs::write(&p, body).unwrap();
            is_sidecar(&p)
        };
        assert!(check("._Rock.uasset", &sidecar(EMPTY_FORK)));
        assert!(check("._NoFork", &sidecar(0)));
        assert!(!check("Rock.uasset", &sidecar(EMPTY_FORK)), "the name doesn't say so");
        assert!(!check("._notes.txt", b"somebody's own file that happens to start with ._"));
        assert!(!check("._font", &sidecar(90_000)), "a resource fork can be real content");
        assert!(!check("._cut", &sidecar(0)[..30]), "entries that can't be read");
        assert!(!check("._empty", b""));
        assert!(!is_sidecar(&tmp.path().join("._missing")));
    }
}
