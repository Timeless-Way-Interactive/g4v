//! Projects on drives where macOS writes a `._name` file next to every file with metadata.

use g4v::git::{CmdLog, Repo};
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "protocol.file.allow=always", "-c", "user.name=T", "-c", "user.email=t@example.com", "-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A project with submodule "Tools/Game", cloned to `at`.
fn project(tmp: &Path, at: &Path) -> Repo {
    let (game, seed) = (tmp.join("game"), tmp.join("seed"));
    for (dir, files) in [(&game, ["Plugins/Fx/Fx.uplugin", "Content/Rock.uasset"]), (&seed, ["README.md", "docs/a.md"])] {
        git(tmp, &["init", "-q", "-b", "main", dir.to_str().unwrap()]);
        for f in files {
            std::fs::create_dir_all(dir.join(f).parent().unwrap()).unwrap();
            std::fs::write(dir.join(f), f).unwrap();
        }
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-qm", "files"]);
    }
    // A pack, not loose objects, as in a real clone.
    git(&game, &["gc", "-q"]);
    git(&seed, &["submodule", "add", "-q", game.to_str().unwrap(), "Tools/Game"]);
    git(&seed, &["commit", "-qm", "pin"]);
    git(tmp, &["clone", "-q", "--recurse-submodules", seed.to_str().unwrap(), at.to_str().unwrap()]);
    Repo::open(at, CmdLog::default()).unwrap()
}

fn sidecar() -> Vec<u8> {
    let mut b = vec![0, 5, 0x16, 7, 0, 2, 0, 0];
    b.extend_from_slice(b"Mac OS X        ");
    b.extend_from_slice(&2u16.to_be_bytes());
    for n in [9u32, 50, 3760, 2, 3810, 286] {
        b.extend_from_slice(&n.to_be_bytes());
    }
    b.resize(4096, 0);
    b
}

fn tidy(repo: &Repo) -> usize {
    repo.tidy_git_folders() + repo.with_submodules().iter().map(|r| r.remove_worktree_sidecars().unwrap()).sum::<usize>()
}

fn all_sidecars(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            all_sidecars(&p, out);
        } else if e.file_name().to_string_lossy().starts_with("._") {
            out.push(p);
        }
    }
}

#[test]
fn sidecars_are_ignored_and_removed_but_nothing_else_is() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = project(tmp.path(), &tmp.path().join("artist"));
    let game = repo.abs("Tools/Game");
    let packs = repo.git_dir().join("modules/Tools/Game/objects/pack");
    let pack_files: Vec<PathBuf> = std::fs::read_dir(&packs).unwrap().flatten().map(|e| e.path()).collect();
    assert!(!pack_files.is_empty(), "the clone has a pack");
    for p in &pack_files {
        std::fs::write(packs.join(format!("._{}", p.file_name().unwrap().to_string_lossy())), sidecar()).unwrap();
    }
    for p in ["Plugins/Fx/._Fx.uplugin", "Content/._Rock.uasset"] {
        std::fs::write(game.join(p), sidecar()).unwrap();
    }
    std::fs::write(repo.abs("docs/._a.md"), sidecar()).unwrap();
    // Somebody's own file, and one the team tracks (by accident or not).
    std::fs::write(game.join("Content/._mine.txt"), "my notes").unwrap();
    std::fs::write(game.join("Content/._tracked"), sidecar()).unwrap();
    git(&game, &["add", "-f", "Content/._tracked"]);
    git(&game, &["commit", "-qm", "tracked"]);
    std::fs::write(game.join("Content/New.uasset"), "new art").unwrap();
    let bad = Command::new("git").current_dir(&game).args(["cat-file", "-t", &"1".repeat(40)]).output().unwrap();
    assert!(String::from_utf8_lossy(&bad.stderr).contains("non-monotonic index"), "what the artist saw");

    // The quick part alone already keeps them out of the list of changes.
    assert_eq!(repo.tidy_git_folders(), pack_files.len());
    assert_eq!(git(&game, &["status", "--porcelain", "-uall"]), "?? Content/New.uasset");
    assert!(git(repo.root(), &["status", "--porcelain", "-uall", "--ignore-submodules=all"]).is_empty());
    let clean = Command::new("git").current_dir(&game).args(["cat-file", "-t", &"1".repeat(40)]).output().unwrap();
    assert!(!String::from_utf8_lossy(&clean.stderr).contains("non-monotonic"));

    assert_eq!(tidy(&repo), 3);
    let mut left = Vec::new();
    all_sidecars(repo.root(), &mut left);
    left.sort();
    assert_eq!(left, [game.join("Content/._mine.txt"), game.join("Content/._tracked")].map(|p| dunce(&p)));
    git(&game, &["fsck", "--strict"]);

    assert_eq!(tidy(&repo), 0, "nothing left to do");
    let exclude = std::fs::read_to_string(repo.git_dir().join("modules/Tools/Game/info/exclude")).unwrap();
    assert_eq!(exclude.lines().filter(|l| *l == "._*").count(), 1, "added once");
}

/// Paths compared as the directory walk spells them.
fn dunce(p: &Path) -> PathBuf {
    p.components().collect()
}

/// The real thing: an exFAT volume, with macOS writing the files itself.
#[cfg(target_os = "macos")]
#[test]
fn a_project_on_an_exfat_drive_stays_clean() {
    struct Volume(PathBuf);
    impl Drop for Volume {
        fn drop(&mut self) {
            let _ = Command::new("hdiutil").args(["detach", "-force"]).arg(&self.0).output();
        }
    }
    let run = |cmd: &mut Command| {
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{cmd:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(g4v::git::sidecars::unsuitable_drive(tmp.path()), None, "the Mac's own disk needs nothing");
    let (image, mount) = (tmp.path().join("drive.dmg"), tmp.path().join("drive"));
    run(Command::new("hdiutil").args(["create", "-quiet", "-size", "64m", "-fs", "ExFAT", "-volname", "G4VTEST"]).arg(&image));
    run(Command::new("hdiutil").args(["attach", "-quiet", "-nobrowse", "-mountpoint"]).arg(&mount).arg(&image));
    let _volume = Volume(mount.clone());
    assert_eq!(g4v::git::sidecars::unsuitable_drive(&mount).as_deref(), Some("exfat"));

    let repo = project(tmp.path(), &mount.join("My Projects"));
    let game = repo.abs("Tools/Game");
    // The attribute macOS gives files is what makes it write the second file.
    let packs = repo.git_dir().join("modules/Tools/Game/objects/pack");
    let mut files = vec![game.join("Plugins/Fx/Fx.uplugin"), game.join("Content/Rock.uasset"), repo.abs("README.md")];
    files.extend(
        std::fs::read_dir(&packs)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| !p.file_name().unwrap().to_string_lossy().starts_with("._")),
    );
    for f in &files {
        // Pack files are read-only.
        run(Command::new("chmod").arg("u+w").arg(f));
        run(Command::new("xattr").args(["-w", "com.example.test", "1"]).arg(f));
    }
    let mut made = Vec::new();
    all_sidecars(&mount.join("My Projects"), &mut made);
    assert!(made.len() >= files.len(), "macOS wrote its files: {made:?}");

    tidy(&repo);
    let mut left = Vec::new();
    all_sidecars(&mount.join("My Projects"), &mut left);
    // Nothing reads the folders of hooks, nor the ones that only lead to a submodule's git folder.
    let modules = repo.git_dir().join("modules");
    left.retain(|p| {
        !p.components().any(|c| c.as_os_str() == "hooks")
            && ![modules.clone(), modules.join("Tools")].contains(&p.parent().unwrap().to_path_buf())
    });
    assert!(left.is_empty(), "{left:?}");
    assert!(git(&game, &["status", "--porcelain", "-uall"]).is_empty());
    git(&game, &["fsck", "--strict"]);
    assert_eq!(
        std::fs::read_to_string(game.join("Content/Rock.uasset")).unwrap(),
        "Content/Rock.uasset",
        "the files themselves are untouched"
    );
}
