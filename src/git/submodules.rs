//! Which submodules g4v fetches for everyone, from the project's `.g4v/submodules.toml`:
//!
//! ```toml
//! # Private to a few people: updated for whoever already has it, never cloned on anyone else's behalf.
//! optional = ["BusinessOrganization"]
//! ```
//!
//! Without the file every submodule is required, as plain `git submodule update --init --recursive` treats them.
//! Reading it needs no trust: it can only make g4v fetch less.

use super::{ops::user_error, status::StatusSnapshot, GitResult, Repo};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

pub const CONFIG_PATH: &str = ".g4v/submodules.toml";

#[derive(Debug, Default, Deserialize)]
struct File {
    #[serde(default)]
    optional: Vec<String>,
}

/// Top-level submodule paths the project marks optional (normalized to forward slashes, no trailing slash).
pub fn optional(root: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(root.join(CONFIG_PATH)) else { return Vec::new() };
    optional_paths(&text)
}

fn optional_paths(text: &str) -> Vec<String> {
    toml::from_str::<File>(text.trim_start_matches('\u{feff}'))
        .map(|f| f.optional.into_iter().map(|p| p.replace('\\', "/").trim_end_matches('/').to_string()).filter(|p| !p.is_empty()).collect())
        .unwrap_or_default()
}

/// Whether a submodule has been checked out here (its `.git` file or folder exists).
pub fn is_present(root: &Path, path: &str) -> bool {
    root.join(path).join(".git").exists()
}

/// Splits the top-level submodules into those to initialize and update (`required`) and the optional ones this
/// workspace already has, which are updated but never initialized.
pub fn split(root: &Path, all: &[String], optional: &[String]) -> (Vec<String>, Vec<String>) {
    let is_opt = |p: &str| optional.iter().any(|o| o.eq_ignore_ascii_case(p));
    let required = all.iter().filter(|p| !is_opt(p)).cloned().collect();
    let present = all.iter().filter(|p| is_opt(p) && is_present(root, p)).cloned().collect();
    (required, present)
}

/// With `git config -z --get-regexp`, a newline separates key and value and a NUL ends each record.
pub fn parse_paths(text: &str) -> Vec<String> {
    text.split('\0').filter_map(|record| record.split_once('\n').map(|(_, path)| path.to_owned())).filter(|p| !p.is_empty()).collect()
}

/// Decisions made against the *old* index. After moving the parent every incoming
/// pin looks like local drift, including the ones we actually want to check out.
#[derive(Default)]
pub(crate) struct SyncModules {
    pub keep: HashSet<String>,
    pub local_code: Option<String>,
    pub needs_checkout: bool,
    pub required_checkout: Option<String>,
    drift: HashSet<String>,
}

impl SyncModules {
    pub fn kept_paths(&self) -> Vec<String> {
        let mut paths: Vec<_> = self.keep.iter().cloned().collect();
        paths.sort();
        paths
    }

    pub fn overlap(&self, status: &StatusSnapshot, dirty: &[String], incoming: &HashSet<String>) -> Vec<String> {
        let local = status.files.iter().flat_map(|f| std::iter::once(&f.path).chain(f.orig_path.as_ref()));
        let mut paths: Vec<_> = dirty.iter().chain(local).filter(|p| !self.drift.contains(*p) && incoming.contains(*p)).cloned().collect();
        paths.sort();
        paths.dedup();
        paths
    }
}

impl Repo {
    pub(crate) fn sync_modules(&self, status: &StatusSnapshot) -> GitResult<SyncModules> {
        let mut plan = SyncModules::default();
        if !self.abs(".gitmodules").exists() {
            return Ok(plan);
        }
        let mut optional = optional(self.root());
        // On the first sync that introduces an opt-in module, its incoming policy
        // already needs to protect work in a previously required checkout.
        if status.branch.behind > 0 {
            if let Ok(out) = self.git().args(["show", &format!("@{{upstream}}:{CONFIG_PATH}")]).quiet().run() {
                optional.extend(optional_paths(&out.text()));
                optional.sort();
                optional.dedup();
            }
        }
        for f in status.files.iter().filter(|f| f.submodule) {
            if f.x != '.' || f.y != 'M' {
                return Err(user_error(
                    "sync",
                    &format!("Review the change to the {} pin in the parent project before getting latest.", f.path),
                ));
            }
            plan.drift.insert(f.path.clone());
        }
        for (flag, _, path) in self.module_states()? {
            let optional_owner = optional.iter().find(|p| **p == path || path.starts_with(&format!("{p}/")));
            if flag != '-' && optional_owner.is_some_and(|p| p == &path) {
                let child = Repo::open(&self.abs(&path), self.cmd_log().clone()).map_err(|e| user_error("sync", &e.to_string()))?;
                let dirty =
                    child.git().args(["status", "--porcelain", "--untracked-files=normal", "--ignore-submodules=none"]).quiet().run()?;
                if !dirty.stdout.is_empty() || child.current_op() != super::status::RepoOp::None {
                    plan.keep.insert(path.clone());
                }
            }
            if plan.keep.iter().any(|p| p == &path || path.starts_with(&format!("{p}/"))) {
                continue;
            }
            if flag == 'U' {
                return Err(user_error("sync", &format!("Resolve the conflict in {path} before getting latest.")));
            }
            if flag == '+' {
                let dir = self.abs(&path);
                let known = self
                    .git()
                    .arg("-C")
                    .arg(dir)
                    .args(["for-each-ref", "--count=1", "--contains=HEAD", "--format=%(refname)", "refs/remotes/"])
                    .quiet()
                    .run()?;
                if known.stdout.is_empty() {
                    // Updating recursively would detach this local commit, possibly its only reference.
                    let top = self.submodule_owner(&path)?;
                    if !optional.contains(&top) {
                        plan.local_code = Some(format!("{path} has local commits"));
                    }
                    plan.keep.insert(top);
                    continue;
                }
            }
            if flag == '+' || (flag == '-' && optional_owner.is_none()) {
                plan.needs_checkout = true;
                if optional_owner.is_none() {
                    plan.required_checkout = Some(path);
                }
            }
        }
        Ok(plan)
    }

    pub(crate) fn submodule_owner(&self, path: &str) -> GitResult<String> {
        let listing = self.run(&["config", "-z", "-f", ".gitmodules", "--get-regexp", r"^submodule\..*\.path$"])?;
        parse_paths(&listing)
            .into_iter()
            .find(|p| p == path || path.starts_with(&format!("{p}/")))
            .ok_or_else(|| user_error("sync", &format!("Could not locate the parent submodule for {path}.")))
    }

    pub(crate) fn module_states(&self) -> GitResult<Vec<(char, String, String)>> {
        if !self.abs(".gitmodules").exists() {
            return Ok(Vec::new());
        }
        let out = self.git().args(["submodule", "status", "--recursive"]).quiet().run()?;
        out.text()
            .lines()
            .map(|line| {
                let flag = line.chars().next();
                let fields = line.get(1..).and_then(|s| s.split_once(' '));
                match (flag, fields) {
                    (Some(flag), Some((sha, tail))) => {
                        let path = if flag == '-' {
                            tail
                        } else {
                            tail.strip_suffix(')').and_then(|s| s.rsplit_once(" (")).map_or(tail, |(p, _)| p)
                        };
                        Ok((flag, sha.to_owned(), path.to_owned()))
                    }
                    _ => Err(user_error("submodule status", &format!("Unrecognized submodule status: {line}"))),
                }
            })
            .collect()
    }
}

impl SyncModules {
    pub fn check_target(&self, repo: &Repo, target: &str) -> GitResult<()> {
        for p in self.drift.union(&self.keep) {
            let entry = repo.git().args(["ls-tree", target, "--", p]).quiet().run()?;
            if !entry.stdout.starts_with(b"160000 ") {
                return Err(user_error(
                    "sync",
                    &format!("The incoming project removes or replaces {p}. Save your work in that repository before updating."),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_submodules_are_only_updated_where_present() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".g4v")).unwrap();
        std::fs::write(dir.path().join(CONFIG_PATH), "optional = [\"Business/\"]\n").unwrap();
        let all = parse_paths("submodule.Engine.path\nEngine\0submodule.Business.path\nBusiness\0");
        assert_eq!(all, ["Engine", "Business"]);
        let opt = optional(dir.path());
        assert_eq!(opt, ["Business"]);
        assert_eq!(split(dir.path(), &all, &opt), (vec!["Engine".to_string()], vec![]));
        std::fs::create_dir_all(dir.path().join("Business")).unwrap();
        std::fs::write(dir.path().join("Business/.git"), "gitdir: x").unwrap();
        assert_eq!(split(dir.path(), &all, &opt), (vec!["Engine".to_string()], vec!["Business".to_string()]));
    }

    #[test]
    fn no_file_means_everything_is_required() {
        let dir = tempfile::tempdir().unwrap();
        assert!(optional(dir.path()).is_empty());
    }
}
