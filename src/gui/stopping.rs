//! Children that were told to stop and haven't exited yet. The launcher's
//! window never waits for them: a background thread forces the ones that take
//! too long and collects them all, and only closing the launcher waits.

use std::process::Child;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long a child has to say goodbye to the other computer.
const GOODBYE: Duration = Duration::from_secs(2);
const CHECK_EVERY: Duration = Duration::from_millis(10);

/// The children of every [`super::Proc`] in this process.
pub(super) static STOPPING: std::sync::LazyLock<Stopping> =
    std::sync::LazyLock::new(Stopping::default);

#[derive(Clone, Default)]
pub(super) struct Stopping(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    children: Vec<Leaving>,
    /// Whether the background thread is running.
    watched: bool,
}

struct Leaving {
    label: String,
    child: Child,
    deadline: Instant,
    killed: bool,
}

impl Leaving {
    fn kill(&mut self) {
        if !self.killed {
            self.killed = true;
            let _ = self.child.kill();
        }
    }

    /// Whether the child is gone. Forces it once its time is up.
    fn gone(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(Some(_)) => return true,
            Err(_) if self.killed => return true,
            _ => {}
        }
        if Instant::now() >= self.deadline {
            self.kill();
        }
        false
    }
}

impl Stopping {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Takes over a child that was asked to finish, or with `now` kills it.
    /// Returns without waiting for it to exit.
    pub(super) fn add(&self, label: String, child: Child, now: bool) {
        let mut leaving = Leaving {
            label,
            child,
            deadline: Instant::now() + GOODBYE,
            killed: false,
        };
        if now {
            leaving.kill();
        }
        let mut state = self.state();
        state.children.push(leaving);
        if state.watched {
            return;
        }
        let stopping = self.clone();
        state.watched = std::thread::Builder::new()
            .name("stopping-children".into())
            .spawn(move || {
                while !stopping.collect() {
                    std::thread::sleep(CHECK_EVERY);
                }
            })
            .is_ok();
        let watched = state.watched;
        drop(state);
        if !watched {
            self.finish();
        }
    }

    /// Drops the children that exited. Returns whether none are left, in
    /// which case the background thread ends.
    fn collect(&self) -> bool {
        let mut state = self.state();
        state.children.retain_mut(|child| !child.gone());
        if state.children.is_empty() {
            state.watched = false;
        }
        state.children.is_empty()
    }

    /// Forces the children called `label` that are still finishing, so an old
    /// viewer that was still connecting can't take the desktop from a new one.
    pub(super) fn kill(&self, label: &str) {
        for child in &mut self.state().children {
            if child.label == label {
                child.kill();
            }
        }
    }

    /// Waits until every child is gone. Each still has only what is left of
    /// its own two seconds, so this takes no longer for many than for one.
    pub(super) fn finish(&self) {
        while !self.collect() {
            std::thread::sleep(CHECK_EVERY);
        }
    }

    /// The children called `label` still finishing: whether each was forced.
    #[cfg(test)]
    pub(super) fn forced(&self, label: &str) -> Vec<bool> {
        let state = self.state();
        let named = state.children.iter().filter(|child| child.label == label);
        named.map(|child| child.killed).collect()
    }
}
