//! A long computation that others can watch and stop.
//!
//! [`Work::run`] makes a computation known to the thread it runs on; the engine reports each
//! step and gives up with [`KernelError::Cancelled`] soon after [`Work::cancel`].

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::KernelError;

#[derive(Debug)]
pub struct Work {
    pub since: Instant,
    /// 1 = stop. OpenCASCADE looks at it while it computes.
    cancelled: AtomicU8,
    step: Mutex<String>,
    done: AtomicU32,
    total: AtomicU32,
    /// `total` is for everything, not for what began so far.
    planned: AtomicBool,
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Work>>> = const { RefCell::new(None) };
}

impl Default for Work {
    fn default() -> Self {
        Self { since: Instant::now(), cancelled: AtomicU8::new(0), step: Mutex::default(), done: AtomicU32::new(0), total: AtomicU32::new(0), planned: AtomicBool::new(false) }
    }
}

impl Work {
    pub fn cancel(&self) {
        self.cancelled.store(1, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed) != 0
    }

    /// This many steps to do in all.
    pub fn plan(&self, steps: usize) {
        self.total.store(steps as u32, Ordering::Relaxed);
        self.planned.store(true, Ordering::Relaxed);
    }

    pub(crate) fn expect_more(steps: usize) {
        if let Some(w) = Self::current().filter(|w| !w.planned.load(Ordering::Relaxed)) {
            w.total.fetch_add(steps as u32, Ordering::Relaxed);
        }
    }

    /// What is computed now, steps done and steps in all.
    pub fn progress(&self) -> (String, u32, u32) {
        let (done, total) = (self.done.load(Ordering::Relaxed), self.total.load(Ordering::Relaxed));
        // More was done than planned (a linked part, a second pass).
        (self.step.lock().unwrap_or_else(|p| p.into_inner()).clone(), done, if total > 0 { total.max(done) } else { 0 })
    }

    pub fn run<T>(self: &Arc<Self>, f: impl FnOnce() -> T) -> T {
        struct Restore(Option<Arc<Work>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                let outer = self.0.take();
                crate::occt_ffi::watch_cancel(outer.as_ref().map(|w| &w.cancelled));
                CURRENT.with(|c| *c.borrow_mut() = outer);
            }
        }
        let _outer = Restore(CURRENT.with(|c| c.borrow_mut().replace(Arc::clone(self))));
        crate::occt_ffi::watch_cancel(Some(&self.cancelled));
        f()
    }

    pub fn current() -> Option<Arc<Work>> {
        CURRENT.with(|c| c.borrow().clone())
    }
}

/// The next step begins; `Err` when the work was cancelled.
pub(crate) fn step(name: &str) -> Result<(), KernelError> {
    CURRENT.with(|c| {
        let c = c.borrow();
        let Some(w) = c.as_ref() else { return Ok(()) };
        if w.is_cancelled() {
            return Err(KernelError::Cancelled);
        }
        name.clone_into(&mut w.step.lock().unwrap_or_else(|p| p.into_inner()));
        w.done.fetch_add(1, Ordering::Relaxed);
        Ok(())
    })
}

/// Says what is computed now.
pub fn report(name: &str) {
    let _ = step(name);
}

/// The work running on this thread was cancelled: its results may be incomplete.
pub fn is_cancelled() -> bool {
    cancelled()
}

pub(crate) fn cancelled() -> bool {
    CURRENT.with(|c| c.borrow().as_ref().is_some_and(|w| w.is_cancelled()))
}
