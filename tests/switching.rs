//! Branch switching in a project with submodules: the parent's `submodule.recurse=true` (as the Dungeon Breaker
//! setup scripts configure) must never block a switch or touch work inside a submodule, and every way a switch can
//! go wrong must leave the workspace exactly as it was.

use g4v::git::switch::{SwitchOptions, SwitchTo};
use g4v::git::{CmdLog, Repo};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

static ENV: Once = Once::new();

fn isolate() {
    ENV.call_once(|| {
        let dir = std::env::temp_dir().join(format!("g4v-switch-home-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("gitconfig");
        std::fs::write(
            &cfg,
            "[user]\n\tname = Tester\n\temail = tester@example.com\n[init]\n\tdefaultBranch = main\n[core]\n\tautocrlf = false\n[commit]\n\tgpgsign = false\n[protocol \"file\"]\n\tallow = always\n",
        )
        .unwrap();
        // SAFETY: set once, before any test spawns git, and never modified afterwards.
        unsafe {
            std::env::set_var("GIT_CONFIG_GLOBAL", &cfg);
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        }
    });
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").current_dir(dir).args(args).output().expect("git runs");
    assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Project {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    repo: Repo,
    /// Submodule commits: `pin_main` is recorded on `main`, `pin_dev` on `dev`.
    pin_main: String,
    pin_dev: String,
}

impl Project {
    fn sub(&self) -> PathBuf {
        self.root.join("Game")
    }
    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.root.join(rel)).unwrap()
    }
    fn write(&self, rel: &str, content: &str) {
        let p = self.root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        make_writable(&p);
        std::fs::write(p, content).unwrap();
    }
    fn branch(&self) -> String {
        git(&self.root, &["symbolic-ref", "--short", "HEAD"])
    }
    fn sub_head(&self) -> String {
        git(&self.sub(), &["rev-parse", "HEAD"])
    }
    fn child(&self) -> Repo {
        Repo::open(&self.sub(), CmdLog::default()).unwrap()
    }
}

fn make_writable(p: &Path) {
    if let Ok(m) = std::fs::metadata(p) {
        let mut perm = m.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        std::fs::set_permissions(p, perm).unwrap();
    }
}

/// A parent project with one submodule `Game` (published on its own server) and two branches that pin it
/// differently. `Game/Peasant.uasset` differs between the pins; `Game/Other.uasset` doesn't.
fn project() -> Project {
    isolate();
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let server = t.join("game.git");
    git(t, &["init", "--bare", "-b", "main", server.to_str().unwrap()]);
    let seed = t.join("seed");
    git(t, &["clone", server.to_str().unwrap(), seed.to_str().unwrap()]);
    std::fs::write(seed.join("Peasant.uasset"), "peasant v1\n").unwrap();
    std::fs::write(seed.join("Other.uasset"), "other\n").unwrap();
    git(&seed, &["add", "-A"]);
    git(&seed, &["commit", "-m", "v1"]);
    let pin_main = git(&seed, &["rev-parse", "HEAD"]);
    std::fs::write(seed.join("Peasant.uasset"), "peasant v2\n").unwrap();
    git(&seed, &["commit", "-am", "v2"]);
    let pin_dev = git(&seed, &["rev-parse", "HEAD"]);
    git(&seed, &["push", "origin", "main"]);

    let root = t.join("project");
    git(t, &["init", "-b", "main", root.to_str().unwrap()]);
    std::fs::write(root.join("README.md"), "project\n").unwrap();
    git(&root, &["submodule", "add", "-q", server.to_str().unwrap(), "Game"]);
    git(&root.join("Game"), &["checkout", "-q", &pin_main]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-m", "pin v1"]);
    git(&root, &["switch", "-q", "-c", "dev"]);
    git(&root.join("Game"), &["checkout", "-q", &pin_dev]);
    git(&root, &["commit", "-am", "pin v2"]);
    git(&root, &["switch", "-q", "main"]);
    git(&root, &["submodule", "update", "-q"]);
    // What Setup.sh / Setup.ps1 configure for every workspace.
    git(&root, &["config", "submodule.recurse", "true"]);
    let repo = Repo::open(&root, CmdLog::default()).unwrap();
    Project { _tmp: tmp, root, repo, pin_main, pin_dev }
}

/// Simulates `git lfs post-checkout` making a lockable file read-only: content unchanged, but its ctime moves after
/// the submodule's index was written, so the index entry is stat-stale.
fn make_stat_stale(p: &Project, rel: &str) {
    // Git may compare ctime at one-second granularity.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let path = p.root.join(rel);
    let mut perm = std::fs::metadata(&path).unwrap().permissions();
    perm.set_readonly(true);
    std::fs::set_permissions(&path, perm).unwrap();
}

// Unix only: there, making a file read-only moves its ctime, which is what leaves the index stat-stale. On Windows it
// doesn't, so plain git switches fine and this test's premise doesn't hold.
#[cfg(unix)]
#[test]
fn stat_stale_submodule_index_does_not_block_a_switch() {
    let p = project();
    make_stat_stale(&p, "Game/Peasant.uasset");
    // Plain git with the project's config fails exactly as the artists saw it.
    let plain = Command::new("git").current_dir(&p.root).args(["switch", "dev"]).output().unwrap();
    assert!(!plain.status.success());
    assert!(String::from_utf8_lossy(&plain.stderr).contains("not uptodate"), "{}", String::from_utf8_lossy(&plain.stderr));

    p.repo.switch_branch("dev").unwrap();
    assert_eq!(p.branch(), "dev");
    assert_eq!(p.sub_head(), p.pin_dev);
    assert_eq!(p.read("Game/Peasant.uasset"), "peasant v2\n");

    make_stat_stale(&p, "Game/Peasant.uasset");
    p.repo.switch_branch("main").unwrap();
    assert_eq!(p.sub_head(), p.pin_main);
}

#[test]
fn reverting_a_submodule_pin_never_overwrites_work_inside_it() {
    let p = project();
    git(&p.sub(), &["checkout", "-q", &p.pin_dev]);
    p.write("Game/Peasant.uasset", "ARTIST WORK\n");
    let files: Vec<_> = p.repo.status().unwrap().files.into_iter().filter(|f| f.submodule).collect();
    assert_eq!(files.len(), 1, "the pin change shows up in the parent");
    // Git refuses to move a submodule over uncommitted edits; whatever happens, the edit survives.
    let _ = p.repo.revert_files(&files);
    assert_eq!(p.read("Game/Peasant.uasset"), "ARTIST WORK\n");
}

#[test]
fn plan_finds_uncommitted_work_inside_moving_submodules() {
    let p = project();
    p.write("Game/Other.uasset", "edited\n");
    let plan = p.repo.plan_switch(&SwitchTo::Branch("dev".into())).unwrap();
    assert_eq!(plan.local_files, 0);
    assert_eq!(plan.dirty_modules.len(), 1);
    assert_eq!(plan.dirty_modules[0].path, "Game");
    assert_eq!(plan.dirty_modules[0].files, ["Other.uasset"]);
    assert!(plan.needs_choice());
    // A branch that pins the same submodule commit doesn't move it, so there is nothing to ask.
    git(&p.root, &["branch", "same"]);
    assert!(!p.repo.plan_switch(&SwitchTo::Branch("same".into())).unwrap().needs_choice());
}

#[test]
fn shelving_keeps_submodule_work_with_its_branch_and_restores_it_on_return() {
    let p = project();
    p.write("README.md", "parent edit\n");
    p.write("Game/Peasant.uasset", "ARTIST WORK\n");
    let out = p.repo.switch_safely(&SwitchTo::Branch("dev".into()), SwitchOptions { shelve: true, ..Default::default() }).unwrap();
    assert_eq!(out.shelved, ["", "Game"]);
    assert_eq!(p.branch(), "dev");
    assert_eq!(p.sub_head(), p.pin_dev);
    assert_eq!(p.read("Game/Peasant.uasset"), "peasant v2\n");
    assert_eq!(p.read("README.md"), "project\n");
    assert!(p.repo.module_wip_shelves("dev").unwrap().is_empty());

    p.repo.switch_branch("main").unwrap();
    let wip = p.repo.module_wip_shelves("main").unwrap();
    assert_eq!(wip.len(), 1);
    assert_eq!(wip[0].path, "Game");
    let child = p.child();
    child.unshelve(&wip[0].shelf, None).unwrap();
    assert_eq!(p.read("Game/Peasant.uasset"), "ARTIST WORK\n");
}

#[test]
fn bringing_clashing_submodule_work_along_puts_everything_back() {
    let p = project();
    p.write("Game/Peasant.uasset", "ARTIST WORK\n");
    let err = p.repo.switch_branch("dev").unwrap_err();
    assert!(err.stderr.contains("put everything back"), "{}", err.stderr);
    assert_eq!(p.branch(), "main");
    assert_eq!(p.sub_head(), p.pin_main);
    assert_eq!(p.read("Game/Peasant.uasset"), "ARTIST WORK\n");
}

#[test]
fn non_clashing_submodule_work_comes_along() {
    let p = project();
    p.write("Game/Other.uasset", "edited\n");
    p.repo.switch_branch("dev").unwrap();
    assert_eq!(p.sub_head(), p.pin_dev);
    assert_eq!(p.read("Game/Other.uasset"), "edited\n");
}

#[test]
fn unpublished_submodule_commits_are_never_stranded() {
    let p = project();
    p.write("Game/Other.uasset", "local only\n");
    git(&p.sub(), &["commit", "-qam", "not pushed"]);
    let local = p.sub_head();

    let plan = p.repo.plan_switch(&SwitchTo::Branch("dev".into())).unwrap();
    assert_eq!(plan.unpublished, ["Game"]);
    let err = p.repo.switch_branch("dev").unwrap_err();
    assert!(err.stderr.contains("only on this computer"), "{}", err.stderr);
    assert_eq!(p.branch(), "main");
    assert_eq!(p.sub_head(), local);

    let out =
        p.repo.switch_safely(&SwitchTo::Branch("dev".into()), SwitchOptions { leave_unpublished: true, ..Default::default() }).unwrap();
    assert_eq!(out.left_alone, ["Game"]);
    assert_eq!(p.branch(), "dev");
    assert_eq!(p.sub_head(), local);
}

#[test]
fn a_failed_submodule_update_rolls_back_the_branch_and_the_shelved_work() {
    let p = project();
    // `broken` pins a commit that exists nowhere, so updating the submodule must fail after the parent moved.
    let plain = ["-c", "submodule.recurse=false"];
    git(&p.root, &[&plain[..], &["switch", "-q", "-c", "broken"]].concat());
    git(&p.root, &["update-index", "--cacheinfo", "160000,1111111111111111111111111111111111111111,Game"]);
    git(&p.root, &[&plain[..], &["commit", "-qm", "bad pin"]].concat());
    git(&p.root, &[&plain[..], &["switch", "-q", "main"]].concat());

    p.write("README.md", "parent edit\n");
    p.write("Game/Peasant.uasset", "ARTIST WORK\n");
    let err = p.repo.switch_safely(&SwitchTo::Branch("broken".into()), SwitchOptions { shelve: true, ..Default::default() }).unwrap_err();
    assert!(err.stderr.contains("put everything back"), "{}", err.stderr);
    assert_eq!(p.branch(), "main");
    assert_eq!(p.sub_head(), p.pin_main);
    assert_eq!(p.read("README.md"), "parent edit\n");
    assert_eq!(p.read("Game/Peasant.uasset"), "ARTIST WORK\n");
    assert!(p.repo.list_shelves().unwrap().is_empty(), "rolled-back shelves are removed");
    assert!(p.child().list_shelves().unwrap().is_empty());
}

#[test]
fn switching_to_a_remote_branch_tracks_it() {
    let p = project();
    let server = p.root.parent().unwrap().join("project.git");
    git(p.root.parent().unwrap(), &["init", "--bare", "-b", "main", server.to_str().unwrap()]);
    git(&p.root, &["remote", "add", "origin", server.to_str().unwrap()]);
    git(&p.root, &["push", "-q", "origin", "dev"]);
    git(&p.root, &["branch", "-D", "dev"]);
    make_stat_stale(&p, "Game/Peasant.uasset");
    p.repo.checkout_remote_branch("origin/dev").unwrap();
    assert_eq!(p.branch(), "dev");
    assert_eq!(p.sub_head(), p.pin_dev);
}
