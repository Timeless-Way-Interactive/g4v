//! Cloning hardened against hostile projects, with real Git and a local "server".

use g4v::git::{ops, CmdLog};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

static ENV: Once = Once::new();

fn isolate() {
    ENV.call_once(|| {
        let dir = std::env::temp_dir().join(format!("g4v-clonetest-home-{}", std::process::id()));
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

/// A bare server with one commit made by `build` in a scratch clone.
fn server(tmp: &Path, name: &str, build: impl FnOnce(&Path)) -> PathBuf {
    let bare = tmp.join(format!("{name}.git"));
    git(tmp, &["init", "--bare", "-b", "main", bare.to_str().unwrap()]);
    let work = tmp.join(format!("{name}-seed"));
    git(tmp, &["clone", bare.to_str().unwrap(), work.to_str().unwrap()]);
    std::fs::write(work.join("README.md"), name).unwrap();
    git(&work, &["add", "-A"]);
    // After `add -A`, which would drop the raw index entries the hostile builders stage.
    build(&work);
    git(&work, &["commit", "-m", name]);
    git(&work, &["push", "-u", "origin", "main"]);
    bare
}

/// Adds a submodule entry (index gitlink plus `.gitmodules`) without Git checking the path, as an attacker would.
fn add_raw_submodule(work: &Path, gitmodules: &str, gitlink_path: &str, commit: &str) {
    std::fs::write(work.join(".gitmodules"), gitmodules).unwrap();
    git(work, &["add", ".gitmodules"]);
    git(work, &["update-index", "--add", "--cacheinfo", &format!("160000,{commit},{gitlink_path}")]);
}

fn add_link(work: &Path, path: &str, target: &str) {
    let blob = Command::new("git")
        .current_dir(work)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut c| {
            use std::io::Write;
            c.stdin.take().unwrap().write_all(target.as_bytes())?;
            c.wait_with_output()
        })
        .unwrap();
    let blob = String::from_utf8_lossy(&blob.stdout).trim().to_string();
    git(work, &["update-index", "--add", "--cacheinfo", &format!("120000,{blob},{path}")]);
}

#[test]
fn ordinary_submodules_still_clone() {
    isolate();
    let tmp = tempfile::tempdir().unwrap();
    let lib = server(tmp.path(), "lib", |_| {});
    let lib_url = lib.to_str().unwrap().to_string();
    let main = server(tmp.path(), "main", |w| {
        git(w, &["submodule", "add", &lib_url, "Lib"]);
    });
    let dest = tmp.path().join("clone");
    let warnings = ops::clone(main.to_str().unwrap(), &dest, &CmdLog::default()).unwrap();
    assert_eq!(std::fs::read_to_string(dest.join("Lib/README.md")).unwrap(), "lib");
    assert!(warnings.iter().all(|w| !w.contains("upper/lower")), "{warnings:?}");
}

#[test]
fn carriage_return_submodule_path_is_never_downloaded() {
    // CVE-2025-48384.
    isolate();
    let tmp = tempfile::tempdir().unwrap();
    let lib = server(tmp.path(), "lib", |_| {});
    let lib_head = git(&lib, &["rev-parse", "main"]);
    let lib_url = lib.to_str().unwrap().replace('\\', "/");
    let main = server(tmp.path(), "main", |w| {
        add_raw_submodule(w, &format!("[submodule \"x\"]\n\tpath = \"evil\r\"\n\turl = {lib_url}\n"), "evil", &lib_head);
    });
    let dest = tmp.path().join("clone");
    let err = ops::clone(main.to_str().unwrap(), &dest, &CmdLog::default()).unwrap_err().to_string();
    assert!(err.contains("known attack"), "{err}");
    assert!(!dest.join(".git").join("modules").exists(), "no submodule was downloaded");
    assert!(dest.join("README.md").exists(), "the project itself is there to inspect");
}

#[test]
fn submodule_through_a_link_is_never_downloaded() {
    // CVE-2024-32002.
    isolate();
    let tmp = tempfile::tempdir().unwrap();
    let lib = server(tmp.path(), "lib", |_| {});
    let lib_head = git(&lib, &["rev-parse", "main"]);
    let lib_url = lib.to_str().unwrap().replace('\\', "/");
    let main = server(tmp.path(), "main", |w| {
        add_raw_submodule(w, &format!("[submodule \"x\"]\n\tpath = A/modules/x\n\turl = {lib_url}\n"), "A/modules/x", &lib_head);
        add_link(w, "a", ".git");
    });
    let dest = tmp.path().join("clone");
    // Git may itself refuse to check out such a tree; either way nothing may be downloaded.
    let res = ops::clone(main.to_str().unwrap(), &dest, &CmdLog::default());
    let err = res.unwrap_err().to_string();
    assert!(err.contains("known attack") || err.contains("git clone"), "{err}");
    assert!(!dest.join(".git").join("modules").exists(), "no submodule was downloaded");
}

#[test]
fn nested_hostile_submodule_is_checked_too() {
    isolate();
    let tmp = tempfile::tempdir().unwrap();
    let leaf = server(tmp.path(), "leaf", |_| {});
    let leaf_head = git(&leaf, &["rev-parse", "main"]);
    let leaf_url = leaf.to_str().unwrap().replace('\\', "/");
    let mid = server(tmp.path(), "mid", |w| {
        add_raw_submodule(w, &format!("[submodule \"y\"]\n\tpath = \"deep\r\"\n\turl = {leaf_url}\n"), "deep", &leaf_head);
    });
    let mid_url = mid.to_str().unwrap().to_string();
    let main = server(tmp.path(), "main", |w| {
        git(w, &["submodule", "add", &mid_url, "Mid"]);
    });
    let dest = tmp.path().join("clone");
    let err = ops::clone(main.to_str().unwrap(), &dest, &CmdLog::default()).unwrap_err().to_string();
    assert!(err.contains("known attack"), "{err}");
    assert!(dest.join("Mid/README.md").exists(), "the safe level was downloaded");
    assert!(!dest.join(".git/modules/Mid/modules").exists(), "the hostile nested level was not");
}

#[test]
fn names_that_clash_on_this_disk_are_reported() {
    isolate();
    let tmp = tempfile::tempdir().unwrap();
    let main = server(tmp.path(), "main", |w| {
        for name in ["Hero.png", "hero.png"] {
            let blob = git(w, &["hash-object", "-w", "README.md"]);
            git(w, &["update-index", "--add", "--cacheinfo", &format!("100644,{blob},Art/{name}")]);
        }
    });
    let dest = tmp.path().join("clone");
    let warnings = ops::clone(main.to_str().unwrap(), &dest, &CmdLog::default()).unwrap();
    let out = Command::new("git").current_dir(&dest).args(["config", "--bool", "core.ignorecase"]).output().unwrap();
    let ignores_case = String::from_utf8_lossy(&out.stdout).trim() == "true";
    let reported = warnings.iter().any(|w| w.contains("upper/lower case") && w.contains("Art/Hero.png") && w.contains("Art/hero.png"));
    assert_eq!(reported, ignores_case, "{warnings:?}");
}
