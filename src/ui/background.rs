//! Work a tab does on threads of its own, outside its job queue: watching an editor it started, and clearing away the
//! files macOS makes on drives that can't hold its metadata (see [`crate::git::sidecars`]).

use crate::git::{sidecars, Repo};
use eframe::egui;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub struct Background {
    pub ctx: egui::Context,
    /// Messages for the user, shown by the next frame.
    pub errors: Arc<Mutex<Vec<String>>>,
    /// The project is on a drive that needs tidying.
    unsuitable: bool,
    /// Requests not yet covered by a finished tidy; one is running while this isn't 0.
    wanted: Arc<AtomicUsize>,
    tidied: Arc<AtomicBool>,
}

impl Background {
    pub fn new(repo: &Repo, ctx: &egui::Context) -> Background {
        let b = Background {
            ctx: ctx.clone(),
            errors: Arc::default(),
            unsuitable: sidecars::unsuitable_drive(repo.root()).is_some(),
            wanted: Arc::default(),
            tidied: Arc::default(),
        };
        if b.unsuitable {
            // Before the first status, so the files are never listed as changes.
            repo.tidy_git_folders();
            b.tidy(repo);
        }
        b
    }

    /// Clears the files away, unless the drive never has any. Walking the engine's folder takes a while on these
    /// drives; nothing waits for it.
    pub fn tidy(&self, repo: &Repo) {
        if !self.unsuitable {
            return;
        }
        if self.wanted.fetch_add(1, Ordering::AcqRel) > 0 {
            return; // the running one goes round again
        }
        let (repo, wanted, tidied, ctx) = (repo.clone(), self.wanted.clone(), self.tidied.clone(), self.ctx.clone());
        std::thread::spawn(move || loop {
            let covered = wanted.load(Ordering::Acquire);
            let mut removed = repo.tidy_git_folders();
            for r in repo.with_submodules() {
                removed += r.remove_worktree_sidecars().unwrap_or(0);
            }
            if removed > 0 {
                tidied.store(true, Ordering::Release);
                ctx.request_repaint();
            }
            if wanted.compare_exchange(covered, 0, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                return;
            }
        });
    }

    pub fn take_errors(&self) -> Vec<String> {
        self.errors.lock().map(|mut e| std::mem::take(&mut *e)).unwrap_or_default()
    }

    /// Did a tidy remove anything since the last call?
    pub fn take_tidied(&self) -> bool {
        self.tidied.swap(false, Ordering::AcqRel)
    }
}
