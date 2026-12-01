//! Fibers: the instantiation of a component in the context (§4.1, §5.1.3).
//!
//! A fiber is the unit of dynamic composition. It carries a coeffect
//! specification (`inject`), an effect function (`apply`), a committed view of
//! the bindings it was loaded against, and an accumulated inverse. Its lifecycle
//! is the inertial state machine of Algorithm 5.

use parking_lot::{Mutex, RwLock};
use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use crate::component::{Component, ConfigValue};
use crate::context::Context;
use crate::runtime::{Event, Runtime};
use crate::Key;

/// `n : 𝔑`, a fiber identity drawn fresh and never reused, so a provider that is
/// replaced cannot be mistaken for the one it replaced.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct FiberId(pub u64);

/// `target(γ, n)`: for each declared key, the fiber that currently provides it.
/// `None` is ⊥ — the fiber is not satisfiable.
pub type Target = BTreeMap<Key, FiberId>;

/// `θ`, the lifecycle state. `Failed` carries the error outcome of §4.4.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum State {
    /// Created, waiting for its coeffects to be provided (`L-Begin`).
    Pending,
    /// Running its effect function.
    Loading,
    /// Loaded and providing.
    Active,
    /// Out of service; its inverses are running or about to.
    Unloading,
    /// Fully recovered.
    Inactive,
    /// The effect function failed; the target is ⊥ and nothing is installed.
    Failed(String),
}

impl State {
    pub fn label(&self) -> &'static str {
        match self {
            State::Pending => "pending",
            State::Loading => "loading",
            State::Active => "active",
            State::Unloading => "unloading",
            State::Inactive => "inactive",
            State::Failed(_) => "failed",
        }
    }

    pub fn is_settled(&self) -> bool {
        matches!(self, State::Active | State::Inactive | State::Failed(_))
    }
}

/// A serialisable view of one fiber, for the composition inspector.
#[derive(Clone, Debug)]
pub struct FiberInfo {
    pub id: FiberId,
    pub label: String,
    pub component: String,
    pub state: State,
    pub inject: Vec<Key>,
    pub provided: Vec<Key>,
    pub target: Target,
    pub parent: Option<FiberId>,
}

pub struct FiberData {
    pub id: FiberId,
    pub(crate) runtime: Arc<Runtime>,
    pub(crate) parent: Context,
    pub(crate) component: Component,
    pub(crate) config: ConfigValue,
    ctx: OnceLock<Context>,
    state: Mutex<State>,
    target: Mutex<Option<Target>>,
    committed: RwLock<HashMap<Key, Arc<dyn Any + Send + Sync>>>,
    provided: Mutex<Vec<Key>>,
    retired: AtomicBool,
    settling: AtomicBool,
    label: String,
}

thread_local! {
    static DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

const MAX_DEPTH: u32 = 48;

struct DepthGuard;
impl DepthGuard {
    fn enter() -> (Self, u32) {
        let d = DEPTH.with(|c| {
            let d = c.get() + 1;
            c.set(d);
            d
        });
        (Self, d)
    }
}
impl Drop for DepthGuard {
    fn drop(&mut self) {
        DEPTH.with(|c| c.set(c.get().saturating_sub(1)));
    }
}

impl FiberData {
    pub(crate) fn new(parent: Context, component: Component, config: ConfigValue) -> Arc<FiberData> {
        let runtime = parent.runtime().clone();
        let id = runtime.next_fiber_id();
        let label = format!("{}#{}", component.name, id.0);
        let data = Arc::new(FiberData {
            id,
            runtime: runtime.clone(),
            parent: parent.clone(),
            component: component.clone(),
            config,
            ctx: OnceLock::new(),
            state: Mutex::new(State::Pending),
            target: Mutex::new(None),
            committed: RwLock::new(HashMap::new()),
            provided: Mutex::new(Vec::new()),
            retired: AtomicBool::new(false),
            settling: AtomicBool::new(false),
            label: label.clone(),
        });
        let ctx = Context::child(parent, Arc::downgrade(&data), label.clone());
        let _ = data.ctx.set(ctx);
        runtime.register(&data);
        runtime.emit(Event::FiberCreated {
            id,
            label,
            component: component.name.to_string(),
        });
        data
    }

    /// `fiber.ctx`, the child context the fiber runs in (`σ` of the tuple).
    pub fn ctx(&self) -> Context {
        self.ctx.get().expect("fiber context").clone()
    }

    pub fn state(&self) -> State {
        self.state.lock().clone()
    }

    pub fn target(&self) -> Option<Target> {
        self.target.lock().clone()
    }

    pub fn is_active(&self) -> bool {
        matches!(*self.state.lock(), State::Active)
    }

    pub fn is_retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }

    pub fn injects(&self, key: Key) -> bool {
        self.component.inject.iter().any(|k| *k == key)
    }

    /// The realm this fiber resolves `key` to: its own isolation table first,
    /// then its ancestors'.
    pub fn realm_for(&self, key: Key) -> crate::runtime::Realm {
        self.ctx().realm_for(key)
    }

    pub fn label(&self) -> String {
        self.label.clone()
    }

    pub fn provided(&self) -> Vec<Key> {
        let mut v = self.provided.lock().clone();
        v.sort_unstable();
        v
    }

    pub(crate) fn mark_provided(&self, key: Key) {
        let mut p = self.provided.lock();
        if !p.contains(&key) {
            p.push(key);
        }
    }

    pub(crate) fn mark_withdrawn(&self, key: Key) {
        let mut p = self.provided.lock();
        p.retain(|k| *k != key);
    }

    /// The committed view (`fiber.committed`): the bindings this fiber read at
    /// the moment it was loaded. Reads through a component's own context see
    /// this, which is what keeps a dependency readable throughout the teardown
    /// its disappearance triggered (Theorem 70).
    pub(crate) fn committed(&self, key: Key) -> Option<Arc<dyn Any + Send + Sync>> {
        self.committed.read().get(key).cloned()
    }

    pub fn info(&self) -> FiberInfo {
        FiberInfo {
            id: self.id,
            label: self.label(),
            component: self.component.name.to_string(),
            state: self.state(),
            inject: self.component.inject.clone(),
            provided: self.provided(),
            target: self.target.lock().clone().unwrap_or_default(),
            parent: self.parent.fiber_id(),
        }
    }

    fn set_state(&self, state: State) {
        let changed = {
            let mut guard = self.state.lock();
            if *guard == state {
                false
            } else {
                *guard = state.clone();
                true
            }
        };
        if changed {
            self.runtime.emit(Event::FiberState {
                id: self.id,
                label: self.label.clone(),
                state: state.label().to_string(),
            });
        }
    }

    // ---- target resolution ------------------------------------------------

    fn resolve_view(&self) -> HashMap<Key, Arc<dyn Any + Send + Sync>> {
        let ctx = self.ctx();
        let mut view = HashMap::new();
        for key in &self.component.inject {
            let realm = ctx.realm_for(key);
            if let Some(binding) = self.runtime.binding(realm) {
                if self.provider_ready(binding.provider) {
                    view.insert(*key, binding.value);
                }
            }
        }
        view
    }

    fn provider_ready(&self, provider: Option<FiberId>) -> bool {
        match provider {
            None => true,
            Some(id) => self
                .runtime
                .fiber(id)
                .map(|f| f.is_active())
                .unwrap_or(false),
        }
    }

    fn compute_target(&self) -> Option<Target> {
        let ctx = self.ctx();
        let mut target = Target::new();
        for key in &self.component.inject {
            let realm = ctx.realm_for(key);
            let binding = self.runtime.binding(realm)?;
            if !self.provider_ready(binding.provider) {
                return None;
            }
            target.insert(*key, binding.provider.unwrap_or(FiberId(0)));
        }
        Some(target)
    }

    // ---- lifecycle --------------------------------------------------------

    /// Algorithm 5 `refresh`: recompute the target and, if it changed, drive the
    /// fiber towards it.
    pub fn refresh(self: &Arc<Self>) {
        if self.is_retired() {
            return;
        }
        let target = self.compute_target();
        {
            let mut current = self.target.lock();
            if *current == target {
                return;
            }
            *current = target;
        }
        self.settle();
    }

    fn settle(self: &Arc<Self>) {
        if self.retired.load(Ordering::SeqCst) {
            return;
        }
        if self.settling.swap(true, Ordering::SeqCst) {
            // A transition is already in flight: it will observe the new target
            // when it completes. This is inertia.
            return;
        }
        struct Clear<'a>(&'a AtomicBool);
        impl Drop for Clear<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _clear = Clear(&self.settling);

        for _ in 0..64 {
            let target = self.target.lock().clone();
            let state = self.state();
            match (&target, &state) {
                (Some(_), State::Active) => return,
                (None, State::Inactive | State::Pending | State::Failed(_)) => return,
                (Some(_), _) => self.reload(),
                (None, _) => self.unload(),
            }
            if self.target.lock().clone() == target {
                return;
            }
        }
    }

    /// Algorithm 5 `reload`: commit the view, run the effect function, and
    /// activate — or chain into unload if the target moved while it ran.
    fn reload(self: &Arc<Self>) {
        self.set_state(State::Loading);
        let view = self.resolve_view();
        *self.committed.write() = view;

        let result = self.component.apply(&self.ctx(), &self.config);
        match result {
            Ok(()) => {
                self.set_state(State::Active);
                let provided = self.provided();
                if !provided.is_empty() {
                    let changed = self.changed_realms(&provided);
                    self.runtime.notify(&changed);
                }
            }
            Err(err) => {
                let message = err.to_string();
                self.runtime.emit(Event::Failure {
                    id: self.id,
                    label: self.label.clone(),
                    error: message.clone(),
                });
                // Nothing of a failed load survives: revert, then report.
                self.ctx().drain();
                self.committed.write().clear();
                self.provided.lock().clear();
                *self.target.lock() = None;
                self.set_state(State::Failed(message));
                let changed = self.changed_realms(&self.provided());
                self.runtime.notify(&changed);
            }
        }
    }

    /// Algorithm 5 `unload`: leave service first, drain dependents, then revert
    /// every tracked effect in LIFO order.
    fn unload(self: &Arc<Self>) {
        self.set_state(State::Unloading);

        let provided = self.provided();
        if !provided.is_empty() {
            let changed = self.changed_realms(&provided);
            let (guard, depth) = DepthGuard::enter();
            if depth > MAX_DEPTH {
                self.runtime.emit(Event::Notice(format!(
                    "dependency chain deeper than {MAX_DEPTH} at {} — draining skipped",
                    self.label
                )));
            } else {
                // The guard on L-Unload: every notified dependent settles before
                // our own recovery begins, and it settles while our bindings are
                // still installed.
                let _ = self.runtime.notify(&changed);
            }
            drop(guard);
        }

        self.provided.lock().clear();
        self.ctx().drain();
        self.committed.write().clear();
        self.set_state(State::Inactive);
    }

    fn changed_realms(&self, keys: &[Key]) -> Vec<(Key, crate::runtime::Realm)> {
        let ctx = self.ctx();
        keys.iter().map(|k| (*k, ctx.realm_for(k))).collect()
    }

    /// Retire the fiber (O-Remove): it never activates again, even if a provider
    /// reappears. Re-enablement instantiates a fresh fiber instead (§5.2.1).
    pub fn retire(self: &Arc<Self>) {
        if self.retired.swap(true, Ordering::SeqCst) {
            return;
        }
        *self.target.lock() = None;
        if !matches!(self.state(), State::Inactive | State::Failed(_)) {
            self.unload();
        }
        self.runtime.unregister(self.id);
    }
}

/// A handle to a fiber. Cheap to clone; `retire` is the explicit removal.
#[derive(Clone)]
pub struct Fiber(pub(crate) Arc<FiberData>);

impl Fiber {
    pub fn new(parent: Context, component: Component, config: ConfigValue) -> Fiber {
        Fiber(FiberData::new(parent, component, config))
    }

    pub fn id(&self) -> FiberId {
        self.0.id
    }

    pub fn state(&self) -> State {
        self.0.state()
    }

    pub fn target(&self) -> Option<Target> {
        self.0.target()
    }

    pub fn is_active(&self) -> bool {
        self.0.is_active()
    }

    pub fn refresh(&self) {
        self.0.refresh();
    }

    pub fn retire(&self) {
        self.0.retire();
    }

    pub fn ctx(&self) -> Context {
        self.0.ctx()
    }

    pub fn label(&self) -> String {
        self.0.label()
    }

    pub fn info(&self) -> FiberInfo {
        self.0.info()
    }

    pub fn provided(&self) -> Vec<Key> {
        self.0.provided()
    }

    pub fn component_name(&self) -> &'static str {
        self.0.component.name
    }

    pub(crate) fn data(&self) -> &Arc<FiberData> {
        &self.0
    }
}

impl std::fmt::Debug for Fiber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fiber")
            .field("id", &self.0.id)
            .field("label", &self.0.label)
            .field("state", &self.0.state())
            .finish()
    }
}
