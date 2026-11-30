//! Switching branches in a project with submodules without ever losing work.
//!
//! A branch switch in a parent project moves every submodule to the commit that branch records. Git's own
//! `--recurse-submodules` does that blindly: it aborts on a submodule whose index is merely stat-stale, checks
//! nothing for unpublished commits, and ignores uncommitted work inside submodules when the parent looks clean.
//! g4v instead:
//!
//! 1. **plans** the switch before touching anything: which submodules move, which of those hold uncommitted
//!    edits, and which hold commits that exist only on this computer;
//! 2. optionally **shelves** the uncommitted work, in the parent and in every moving submodule, as one
//!    "work in progress on branch X" set that is offered back on return;
//! 3. **switches** the parent alone, then updates the submodules itself (`git submodule update` refreshes each
//!    submodule's index first, so stale stat data never blocks it);
//! 4. **rolls everything back** — branch, submodules and shelved work — if any step fails.

use super::ops::user_error;
use super::shelf::{wip_description, Shelf};
use super::status::RepoOp;
use super::{submodules, GitResult, Repo};
use std::collections::HashSet;

/// Nested submodules deeper than this are not inspected (matches the clone safety limit).
const MAX_DEPTH: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwitchTo {
    /// A local branch.
    Branch(String),
    /// A remote branch such as `origin/feature`; switches to (creating if needed) the local branch tracking it.
    Track(String),
}

impl SwitchTo {
    /// The local branch name this ends up on.
    pub fn local_name(&self) -> &str {
        match self {
            SwitchTo::Branch(b) => b,
            SwitchTo::Track(r) => r.split_once('/').map(|(_, b)| b).unwrap_or(r),
        }
    }
}

/// Uncommitted work inside a submodule that the switch would move.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModuleWork {
    /// Path from the parent project's root, e.g. `Game` or `Game/Plugins/Foo`.
    pub path: String,
    pub files: Vec<String>,
}

/// What a switch would do, worked out without changing anything.
#[derive(Clone, Debug, Default)]
pub struct SwitchPlan {
    /// The current branch, or `detached`.
    pub from: String,
    pub target_commit: String,
    /// Uncommitted files in the parent project itself.
    pub local_files: usize,
    /// Moving submodules that hold uncommitted edits.
    pub dirty_modules: Vec<ModuleWork>,
    /// Moving submodules whose checked-out commit exists only on this computer. Moving them could strand that
    /// work, so they are left exactly where they are (and only with the user's say-so).
    pub unpublished: Vec<String>,
}

impl SwitchPlan {
    /// Whether the user has to choose what happens to their work before switching.
    pub fn needs_choice(&self) -> bool {
        self.has_edits() || !self.unpublished.is_empty()
    }

    pub fn has_edits(&self) -> bool {
        self.local_files > 0 || !self.dirty_modules.is_empty()
    }

    pub fn module_file_count(&self) -> usize {
        self.dirty_modules.iter().map(|m| m.files.len()).sum()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SwitchOptions {
    /// Shelve uncommitted work (parent and moving submodules) instead of carrying it to the new branch.
    pub shelve: bool,
    /// Switch even though some submodules hold unpublished commits; those submodules are not moved.
    pub leave_unpublished: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SwitchOutcome {
    pub from: String,
    pub branch: String,
    /// Where work was shelved: `""` for the parent project, otherwise a submodule path.
    pub shelved: Vec<String>,
    /// Submodules left where they were because they hold unpublished commits.
    pub left_alone: Vec<String>,
}

/// A WIP shelf inside a submodule, left there when the parent switched away from a branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleShelf {
    pub path: String,
    pub shelf: Shelf,
}

impl Repo {
    /// Works out what switching to `to` would do. Changes nothing.
    pub fn plan_switch(&self, to: &SwitchTo) -> GitResult<SwitchPlan> {
        let rev = self.switch_rev(to);
        let target_commit = self
            .git()
            .args(["rev-parse", "--verify", "--quiet"])
            .arg(format!("{rev}^{{commit}}"))
            .quiet()
            .run()
            .map(|o| o.text().trim().to_string())
            .map_err(|_| user_error("switch", &format!("The branch {rev} doesn't exist on this computer. Get Latest, then try again.")))?;
        let status = self.status()?;
        if status.has_conflicts() || status.op != RepoOp::None {
            return Err(user_error("switch", "Finish (or abort) the merge or rebase in progress before switching branches."));
        }
        let mut plan = SwitchPlan {
            from: status.branch.head.clone().unwrap_or_else(|| "detached".into()),
            local_files: status.files.iter().filter(|f| !f.submodule).count(),
            ..Default::default()
        };
        plan_modules(self, Some(&target_commit), "", 0, &mut plan)?;
        plan.target_commit = target_commit;
        Ok(plan)
    }

    /// Switches branches, moving submodules only after checking them, and undoing everything if any step fails.
    pub fn switch_safely(&self, to: &SwitchTo, opts: SwitchOptions) -> GitResult<SwitchOutcome> {
        // Never act on a plan the UI made earlier: the workspace may have changed since.
        let plan = self.plan_switch(to)?;
        let name = to.local_name().to_string();
        if !plan.unpublished.is_empty() && !opts.leave_unpublished {
            return Err(user_error(
                "switch",
                &format!(
                    "{} {} commits that exist only on this computer. Submit (push) them first, or choose to leave {} as {} and switch anyway.",
                    plan.unpublished.join(", "),
                    if plan.unpublished.len() == 1 { "has" } else { "have" },
                    if plan.unpublished.len() == 1 { "it" } else { "them" },
                    if plan.unpublished.len() == 1 { "it is" } else { "they are" },
                ),
            ));
        }
        let old_head = self.run(&["rev-parse", "HEAD"])?;
        let mut keep: HashSet<String> = HashSet::new();
        for p in &plan.unpublished {
            keep.insert(self.submodule_owner(p)?);
        }

        let mut shelved: Vec<(String, Repo, Shelf)> = Vec::new();
        let res = (|| {
            if opts.shelve {
                let desc = wip_description(&plan.from);
                shelve_and_revert(self, "", &desc, &mut shelved)?;
                for m in &plan.dirty_modules {
                    shelve_and_revert(&self.child(&m.path)?, &m.path, &desc, &mut shelved)?;
                }
            }
            self.raw_switch(to)?;
            self.update_submodules_except(&keep)
        })();

        if let Err(e) = res {
            let undo = (|| {
                if self.run(&["rev-parse", "HEAD"])? != old_head || self.current_branch().as_deref() != Some(plan.from.as_str()) {
                    if plan.from == "detached" {
                        self.git().args(["switch", "--detach", "--quiet"]).arg(&old_head).run()?;
                    } else {
                        self.git().args(["switch", "--quiet", "--"]).arg(&plan.from).run()?;
                    }
                }
                self.update_submodules_except(&keep)?;
                for (_, repo, shelf) in shelved.iter().rev() {
                    repo.unshelve(shelf, None)?;
                    repo.delete_shelf(shelf)?;
                }
                GitResult::Ok(())
            })();
            let why = e.stderr.trim();
            return Err(match undo {
                Ok(()) => user_error(
                    "switch",
                    &format!("g4v couldn't switch to {name}, so it put everything back the way it was. Nothing was lost.\n\nWhat stopped it:\n{why}"),
                ),
                Err(u) => user_error(
                    "switch",
                    &format!(
                        "g4v couldn't switch to {name}, and then couldn't fully put things back.{}\n\nWhat stopped the switch:\n{why}\n\nWhat stopped the undo:\n{}",
                        if shelved.is_empty() { String::new() } else { " Your uncommitted work is safe in Shelves (\"Work in progress on branch …\")." .into() },
                        u.stderr.trim()
                    ),
                ),
            });
        }

        let mut left_alone = plan.unpublished.clone();
        left_alone.sort();
        Ok(SwitchOutcome { from: plan.from, branch: name, shelved: shelved.into_iter().map(|(p, _, _)| p).collect(), left_alone })
    }

    /// WIP shelves inside submodules that were left behind when the parent switched away from `branch`.
    pub fn module_wip_shelves(&self, branch: &str) -> GitResult<Vec<ModuleShelf>> {
        let want = wip_description(branch);
        let mut v = Vec::new();
        for (flag, _, path) in self.module_states()? {
            if flag == '-' {
                continue;
            }
            let Ok(child) = self.child(&path) else { continue };
            let Ok(shelves) = child.list_shelves() else { continue };
            for shelf in shelves.into_iter().filter(|s| s.remote.is_none() && s.description == want) {
                v.push(ModuleShelf { path: path.clone(), shelf });
            }
        }
        Ok(v)
    }

    /// Opens a checked-out submodule at `path` (relative to this repository).
    pub fn child(&self, path: &str) -> GitResult<Repo> {
        Repo::open(&self.abs(path), self.cmd_log().clone()).map_err(|e| user_error("submodule", &e.to_string()))
    }

    fn current_branch(&self) -> Option<String> {
        self.run(&["symbolic-ref", "--quiet", "--short", "HEAD"]).ok().filter(|b| !b.is_empty())
    }

    /// The revision a switch lands on: the local branch if it exists, else the remote one.
    fn switch_rev(&self, to: &SwitchTo) -> String {
        match to {
            SwitchTo::Branch(b) => b.clone(),
            SwitchTo::Track(r) => {
                let local = to.local_name();
                if self.has_local_branch(local) {
                    local.to_string()
                } else {
                    r.clone()
                }
            }
        }
    }

    fn has_local_branch(&self, name: &str) -> bool {
        self.git().args(["show-ref", "--verify", "--quiet"]).arg(format!("refs/heads/{name}")).quiet().run().is_ok()
    }

    /// Moves the parent alone (submodule recursion is always off in g4v).
    fn raw_switch(&self, to: &SwitchTo) -> GitResult<()> {
        match to {
            SwitchTo::Track(r) if !self.has_local_branch(to.local_name()) => {
                self.git().args(["switch", "--track", "-c"]).arg(to.local_name()).arg(r).run()?;
            }
            _ => {
                self.git().args(["switch", "--no-guess", "--"]).arg(to.local_name()).run()?;
            }
        }
        Ok(())
    }

    /// Whether `commit` is reachable from a remote-tracking branch (so moving away from it can't strand it).
    fn is_published(&self, commit: &str) -> GitResult<bool> {
        let out = self
            .git()
            .args(["for-each-ref", "--count=1", "--format=%(refname)"])
            .arg(format!("--contains={commit}"))
            .arg("refs/remotes/")
            .quiet()
            .run()?;
        Ok(!out.stdout.is_empty())
    }

    /// The commit `rev` records for the submodule at `path`, if `rev` exists here and has one.
    fn pin_at(&self, rev: &str, path: &str) -> Option<String> {
        let out = self.git().args(["ls-tree", "-z", rev, "--"]).arg(path).quiet().run().ok()?;
        let text = out.text();
        let entry = text.split('\0').next()?;
        let (meta, _) = entry.split_once('\t')?;
        let mut f = meta.split(' ');
        (f.next()? == "160000").then_some(())?;
        f.nth(1).map(str::to_string)
    }
}

/// Fills `plan` with the submodules of `repo` that move when it goes to `to` (`None`: target unknown here, so
/// every submodule is assumed to move).
fn plan_modules(repo: &Repo, to: Option<&str>, prefix: &str, depth: usize, plan: &mut SwitchPlan) -> GitResult<()> {
    if depth > MAX_DEPTH || !repo.abs(".gitmodules").exists() {
        return Ok(());
    }
    let listing = repo
        .git()
        .args(["config", "-z", "-f", ".gitmodules", "--get-regexp", r"^submodule\..*\.path$"])
        .ok_codes(&[0, 1])
        .quiet()
        .run()?
        .text();
    for path in submodules::parse_paths(&listing) {
        if !submodules::is_present(repo.root(), &path) {
            continue;
        }
        let full = format!("{prefix}{path}");
        let Ok(child) = repo.child(&path) else { continue };
        let Ok(head) = child.run(&["rev-parse", "HEAD"]) else { continue };
        let new_pin = match to {
            Some(rev) => match repo.pin_at(rev, &path) {
                // Removed on the target: Git leaves the folder untouched, so nothing in it can be lost.
                None => continue,
                Some(pin) if pin == head => continue,
                Some(pin) => Some(pin),
            },
            None => None,
        };
        if child.current_op() != RepoOp::None {
            return Err(user_error("switch", &format!("Finish (or abort) the merge or rebase in {full} before switching branches.")));
        }
        if !child.is_published(&head)? {
            // Left untouched, so its nested submodules don't move either.
            plan.unpublished.push(full);
            continue;
        }
        let status = child.status()?;
        if status.has_conflicts() {
            return Err(user_error("switch", &format!("Resolve the conflicts in {full} before switching branches.")));
        }
        let files: Vec<String> =
            status.files.iter().filter(|f| !f.submodule).flat_map(|f| std::iter::once(f.path.clone()).chain(f.orig_path.clone())).collect();
        if !files.is_empty() {
            plan.dirty_modules.push(ModuleWork { path: full.clone(), files });
        }
        let nested_to = new_pin.filter(|p| child.git().args(["cat-file", "-e"]).arg(format!("{p}^{{commit}}")).quiet().run().is_ok());
        plan_modules(&child, nested_to.as_deref(), &format!("{full}/"), depth + 1, plan)?;
    }
    Ok(())
}

/// Shelves every uncommitted change in `repo` (not submodule pins), records the shelf in `shelved`, then reverts
/// the files. The shelf is recorded *before* reverting, so even a revert that fails halfway is undone from it.
fn shelve_and_revert(repo: &Repo, path: &str, description: &str, shelved: &mut Vec<(String, Repo, Shelf)>) -> GitResult<()> {
    let files: Vec<_> = repo.status()?.files.into_iter().filter(|f| !f.submodule).collect();
    if files.is_empty() {
        return Ok(());
    }
    let mut paths: Vec<String> = files.iter().map(|f| f.path.clone()).collect();
    paths.extend(files.iter().filter_map(|f| f.orig_path.clone()));
    let shelf = repo.create_shelf(&paths, description)?;
    shelved.push((path.to_string(), repo.clone(), shelf));
    repo.revert_files(&files)
}
