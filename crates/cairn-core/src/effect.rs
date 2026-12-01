//! Revertible effects (§3.1).
//!
//! An effect is a transformation of the context paired with an inverse the
//! runtime holds: `Γ → Γ × (Γ → Γ)`. Inverses are folded with the twisted
//! composition of Definition 1, so recovery is LIFO and complete.
//!
//! Effects are *held by the context*, not by the handle: the runtime owns the
//! inverse (that is what makes them trackable), and a component never has to
//! write an uninstall path. The [`Disposer`] a call returns is an early-out
//! handle for code that wants to revert sooner — closing a tab, cancelling a
//! watch — and firing it twice is harmless.

use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::context::Context;

pub(crate) type Inverse = Box<dyn FnOnce() + Send + 'static>;

fn run_reverse(inverses: Vec<Inverse>) {
    for inverse in inverses.into_iter().rev() {
        inverse();
    }
}

/// The handle an effect returns. Invoking it reverts the effect — at most once,
/// because firing twice would apply an inverse at a state no application of the
/// effect produced (§5.1.1).
#[must_use = "the effect stays installed until the context is disposed or this handle is used"]
#[derive(Clone)]
pub struct Disposer {
    composite: Arc<Mutex<Option<Vec<Inverse>>>>,
    armed: Arc<AtomicBool>,
}

impl Disposer {
    pub(crate) fn none() -> Self {
        Self {
            composite: Arc::new(Mutex::new(Some(Vec::new()))),
            armed: Arc::new(AtomicBool::new(true)),
        }
    }

    pub(crate) fn new(composite: Arc<Mutex<Option<Vec<Inverse>>>>, armed: Arc<AtomicBool>) -> Self {
        Self { composite, armed }
    }

    /// Revert the effect. Idempotent, and safe to call from several places: the
    /// armed flag makes recovery fire at most once.
    pub fn dispose(&self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            let inverses = self.composite.lock().take();
            if let Some(inverses) = inverses {
                run_reverse(inverses);
            }
        }
    }

    /// True while the effect is installed.
    pub fn is_armed(&self) -> bool {
        self.armed.load(Ordering::SeqCst)
    }

    /// Build a disposer from a plain closure.
    pub fn from_fn(f: impl FnOnce() + Send + 'static) -> Disposer {
        Disposer {
            composite: Arc::new(Mutex::new(Some(vec![Box::new(f)]))),
            armed: Arc::new(AtomicBool::new(true)),
        }
    }

    /// A composite disposer: `other` is reverted before `self`, which is the
    /// order in which the two were installed.
    pub fn and(self, other: Disposer) -> Disposer {
        Disposer::from_fn(move || {
            other.dispose();
            self.dispose();
        })
    }
}

/// The scope an effect body runs in. Every inverse recorded here becomes part of
/// the composite the runtime holds, in the order recorded.
pub struct EffectScope<'a> {
    pub(crate) ctx: &'a Context,
    pub(crate) inverses: Vec<Inverse>,
    pub(crate) armed: Arc<AtomicBool>,
}

impl<'a> EffectScope<'a> {
    /// The context the effect is installed on.
    pub fn ctx(&self) -> &'a Context {
        self.ctx
    }

    /// The step-boundary guard of Algorithm 1: once the effect has been
    /// disposed, further steps record nothing.
    pub fn guard(&self) -> bool {
        self.armed.load(Ordering::SeqCst)
    }

    /// Record an inverse. Inverses run in reverse order of recording.
    pub fn on_dispose(&mut self, f: impl FnOnce() + Send + 'static) {
        if self.guard() {
            self.inverses.push(Box::new(f));
        }
    }

    /// Record another disposer's recovery as part of this effect's inverse.
    pub fn on_dispose_disposer(&mut self, d: Disposer) {
        if self.guard() {
            self.inverses.push(Box::new(move || d.dispose()));
        }
    }
}
