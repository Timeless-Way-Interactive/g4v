//! Work a tab does on threads of its own, outside its job queue: watching an editor it started, and clearing away the
//! files macOS makes on drives that can't hold its metadata (see [`crate::git::sidecars`]).

use crate::git::{sidecars, Repo};
use eframe::egui;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

const IDLE: u8 = 0;
const RUNNING: u8 = 1;
/// Running, and asked to run again: files changed after it started.
const AGAIN: u8 = 2;

pub struct Background {
    pub ctx: egui::Context,
    /// Messages for the user, shown by the next frame.
    pub errors: Arc<Mutex<Vec<String>>>,
    /// The project is on a drive that needs tidying.
    unsuitable: bool,
    tidy: Arc<AtomicU8>,
    tidied: Arc<AtomicBool>,
}

impl Background {
    pub fn new(repo: &Repo, ctx: &egui::Context) -> Background {
        let b = Background {
            ctx: ctx.clone(),
            errors: Arc::default(),
            unsuitable: sidecars::unsuitable_drive(repo.root()).is_some(),
            tidy: Arc::default(),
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
        let before = self.tidy.fetch_update(Ordering::AcqRel, Ordering::Acquire, |s| Some(if s == IDLE { RUNNING } else { AGAIN }));
        if before != Ok(IDLE) {
            return; // the running one goes round again
        }
        let (repo, state, tidied, ctx) = (repo.clone(), self.tidy.clone(), self.tidied.clone(), self.ctx.clone());
        std::thread::spawn(move || loop {
            let mut removed = repo.tidy_git_folders();
            for r in repo.with_submodules() {
                removed += r.remove_worktree_sidecars().unwrap_or(0);
            }
            if removed > 0 {
                tidied.store(true, Ordering::Release);
                ctx.request_repaint();
            }
            if state.compare_exchange(RUNNING, IDLE, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                return;
            }
            state.store(RUNNING, Ordering::Release);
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
