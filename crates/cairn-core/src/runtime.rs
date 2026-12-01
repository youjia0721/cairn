//! The runtime: the shared environment that contexts mediate.
//!
//! A [`Runtime`] owns the three layers the paper distinguishes — the reachable
//! store `Σ`, the realm symbol table `Σ_iso` and the interception table
//! `Σ_inter` — plus the registry of live fibers and an event log used by the
//! IDE's composition inspector.

use parking_lot::{Mutex, RwLock};
use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use crate::fiber::{FiberData, FiberId, FiberInfo};
use crate::Key;

/// A realm symbol `𝔯`. A binding lives under a realm; a context resolves a key
/// to a realm and then the realm to a binding (the two-layer resolution
/// `k → ρ(k) → σ(ρ(k))` of §5.1.2).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub enum Realm {
    /// The realm every context resolves a key to unless it isolates the key.
    /// Deterministically derived from the key so that independent components
    /// written by different authors meet at the same binding.
    Shared(u64),
    /// A freshly drawn realm symbol, private to one isolation scope. Never
    /// reused, so a replaced provider cannot be mistaken for the one it
    /// replaced (§5.1.3).
    Symbol(u64),
}

impl Realm {
    /// The default realm of `key`: a stable hash of the name.
    pub fn of_key(key: Key) -> Self {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in key.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
        // Top bit marks shared realms; symbol realms count up from 1.
        Realm::Shared(h | (1 << 63))
    }

    pub fn is_symbol(self) -> bool {
        matches!(self, Realm::Symbol(_))
    }
}

/// A typed value installed in the store, together with its provenance.
#[derive(Clone)]
pub struct Binding {
    pub key: Key,
    pub realm: Realm,
    pub value: Arc<dyn Any + Send + Sync>,
    /// The fiber that installed the binding; `None` for the root component.
    /// Identification is by provider rather than by value: two providers of
    /// equal values are still distinct (paper §5.1.3).
    pub provider: Option<FiberId>,
}

impl Binding {
    pub fn downcast<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.value.clone().downcast::<T>().ok()
    }
}

/// Something worth showing in the composition inspector.
#[derive(Clone, Debug)]
pub enum Event {
    FiberCreated {
        id: FiberId,
        label: String,
        component: String,
    },
    FiberState {
        id: FiberId,
        label: String,
        state: String,
    },
    BindingInstalled {
        key: Key,
        realm: Realm,
        provider: Option<FiberId>,
    },
    BindingRemoved {
        key: Key,
        realm: Realm,
    },
    Failure {
        id: FiberId,
        label: String,
        error: String,
    },
    Notice(String),
}

const EVENT_LOG_CAPACITY: usize = 512;

pub struct Runtime {
    store: RwLock<HashMap<Realm, Binding>>,
    fibers: RwLock<HashMap<FiberId, Weak<FiberData>>>,
    seq: AtomicU64,
    realm_seq: AtomicU64,
    listeners: RwLock<Vec<Arc<dyn Fn(&Event) + Send + Sync>>>,
    events: Mutex<VecDeque<Event>>,
}

impl Runtime {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            store: RwLock::new(HashMap::new()),
            fibers: RwLock::new(HashMap::new()),
            seq: AtomicU64::new(1),
            realm_seq: AtomicU64::new(1),
            listeners: RwLock::new(Vec::new()),
            events: Mutex::new(VecDeque::with_capacity(EVENT_LOG_CAPACITY)),
        })
    }

    pub(crate) fn next_fiber_id(&self) -> FiberId {
        FiberId(self.seq.fetch_add(1, Ordering::Relaxed))
    }

    pub(crate) fn fresh_realm(&self) -> Realm {
        Realm::Symbol(self.realm_seq.fetch_add(1, Ordering::Relaxed))
    }

    // ---- store -----------------------------------------------------------

    pub(crate) fn install(&self, binding: Binding) -> Option<Binding> {
        self.store.write().insert(binding.realm, binding)
    }

    pub(crate) fn withdraw(&self, realm: Realm, owner: Option<FiberId>) -> Option<Binding> {
        let mut store = self.store.write();
        match store.get(&realm) {
            Some(b) if b.provider == owner => store.remove(&realm),
            _ => None,
        }
    }

    pub fn binding(&self, realm: Realm) -> Option<Binding> {
        self.store.read().get(&realm).cloned()
    }

    /// Number of live bindings, used by tests to assert full recovery.
    pub fn binding_count(&self) -> usize {
        self.store.read().len()
    }

    pub fn all_bindings(&self) -> Vec<Binding> {
        self.store.read().values().cloned().collect()
    }

    pub fn lookups(&self) -> Vec<(Key, Realm, Option<FiberId>)> {
        let store = self.store.read();
        let mut v: Vec<_> = store
            .values()
            .map(|b| (b.key, b.realm, b.provider))
            .collect();
        v.sort_by_key(|(k, r, _)| (*k, *r));
        v
    }

    // ---- registry --------------------------------------------------------

    pub(crate) fn register(&self, fiber: &Arc<FiberData>) {
        self.fibers.write().insert(fiber.id, Arc::downgrade(fiber));
    }

    pub(crate) fn unregister(&self, id: FiberId) {
        self.fibers.write().remove(&id);
    }

    pub fn live_fibers(&self) -> Vec<Arc<FiberData>> {
        let mut v: Vec<_> = self
            .fibers
            .read()
            .values()
            .filter_map(|w| w.upgrade())
            .collect();
        v.sort_by_key(|f| f.id);
        v
    }

    pub fn fiber(&self, id: FiberId) -> Option<Arc<FiberData>> {
        self.fibers.read().get(&id).and_then(|w| w.upgrade())
    }

    pub fn fiber_count(&self) -> usize {
        self.fibers.read().len()
    }

    pub fn inspect(&self) -> Vec<FiberInfo> {
        self.live_fibers().iter().map(|f| f.info()).collect()
    }

    // ---- reactive notification -------------------------------------------

    /// Algorithm 3: propagate each binding change to dependents.
    ///
    /// A fiber is affected when a changed key appears in its `inject` **and**
    /// the realm it resolves that key to is the realm that changed. Each
    /// affected fiber is refreshed, which reclassifies the change as
    /// activating, deactivating or neutral. The affected fibers are returned so
    /// that a caller can wait for them — the runtime form of the guard on
    /// L-Unload.
    pub(crate) fn notify(&self, changed: &[(Key, Realm)]) -> Vec<Arc<FiberData>> {
        if changed.is_empty() {
            return Vec::new();
        }
        let snapshot = self.live_fibers();
        let mut affected = Vec::new();
        for fiber in snapshot {
            if fiber.is_retired() {
                continue;
            }
            let hit = changed
                .iter()
                .any(|(key, realm)| fiber.injects(key) && fiber.realm_for(key) == *realm);
            if hit {
                fiber.refresh();
                affected.push(fiber);
            }
        }
        affected
    }

    /// Recompute every fiber's target view. Used by the loader after a realm
    /// reassignment, and by the inspector's "refresh" button.
    pub fn refresh_all(&self) {
        for fiber in self.live_fibers() {
            fiber.refresh();
        }
    }

    // ---- observability ---------------------------------------------------

    pub fn subscribe<F>(&self, f: F)
    where
        F: Fn(&Event) + Send + Sync + 'static,
    {
        self.listeners.write().push(Arc::new(f));
    }

    pub(crate) fn emit(&self, event: Event) {
        {
            let mut log = self.events.lock();
            if log.len() == EVENT_LOG_CAPACITY {
                log.pop_front();
            }
            log.push_back(event.clone());
        }
        for listener in self.listeners.read().iter() {
            listener(&event);
        }
    }

    pub fn events(&self) -> Vec<Event> {
        self.events.lock().iter().cloned().collect()
    }
}
