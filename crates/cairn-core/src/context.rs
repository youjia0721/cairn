//! The first-class context `Γ∞` (§3.3.1).
//!
//! Everything a component does to the world goes through a context: reading a
//! coeffect, providing one, or instantiating another component. Because the
//! context mediates every effect and coeffect, the runtime sees them all — which
//! is exactly the discipline that makes composition safe.

use parking_lot::{Mutex, RwLock};
use std::any::Any;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use crate::component::{Component, ConfigValue};
use crate::effect::{Disposer, EffectScope, Inverse};
use crate::fiber::{Fiber, FiberData, FiberId};
use crate::runtime::{Binding, Event, Realm, Runtime};
use crate::Key;

static CONTEXT_IDS: AtomicU64 = AtomicU64::new(1);

/// Interception metadata `ℳ_k` — how a binding is used, rather than what it
/// resolves to.
pub type Meta = Arc<dyn Any + Send + Sync>;

/// Why a declared coeffect could not be read through a fiber's own view.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ResolveError {
    /// The key resolves to no binding at all: nobody provides it.
    Undeclared(Key),
    /// The key is declared by an ancestor fiber that is not loaded, so the
    /// access would read a binding that fiber has not committed.
    Inactive(Key),
    /// The binding exists but is not of the requested type.
    TypeMismatch(Key),
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResolveError::Undeclared(k) => write!(f, "coeffect `{k}` is not declared by any provider"),
            ResolveError::Inactive(k) => write!(f, "coeffect `{k}` is declared but its provider is not loaded"),
            ResolveError::TypeMismatch(k) => write!(f, "coeffect `{k}` has an unexpected type"),
        }
    }
}

impl std::error::Error for ResolveError {}

pub struct CtxData {
    pub(crate) runtime: Arc<Runtime>,
    pub(crate) parent: Option<Context>,
    isolate: RwLock<HashMap<Key, Realm>>,
    intercept: RwLock<HashMap<Key, Meta>>,
    dispose: Arc<Mutex<Vec<Inverse>>>,
    disposed: Arc<AtomicBool>,
    fiber: Option<Weak<FiberData>>,
    id: u64,
    label: RwLock<String>,
}

/// A handle to a context. Cloning is cheap: contexts are shared structure, and a
/// derived context (an isolation or interception scope) is a new node with the
/// same parent.
#[derive(Clone)]
pub struct Context {
    data: Arc<CtxData>,
}

impl Context {
    /// The root context: the one every component is ultimately instantiated on.
    pub fn root(runtime: Arc<Runtime>) -> Context {
        Context {
            data: Arc::new(CtxData {
                runtime,
                parent: None,
                isolate: RwLock::new(HashMap::new()),
                intercept: RwLock::new(HashMap::new()),
                dispose: Arc::new(Mutex::new(Vec::new())),
                disposed: Arc::new(AtomicBool::new(false)),
                fiber: None,
                id: CONTEXT_IDS.fetch_add(1, Ordering::Relaxed),
                label: RwLock::new("root".to_string()),
            }),
        }
    }

    pub(crate) fn child(parent: Context, fiber: Weak<FiberData>, label: String) -> Context {
        Context {
            data: Arc::new(CtxData {
                runtime: parent.data.runtime.clone(),
                parent: Some(parent),
                isolate: RwLock::new(HashMap::new()),
                intercept: RwLock::new(HashMap::new()),
                dispose: Arc::new(Mutex::new(Vec::new())),
                disposed: Arc::new(AtomicBool::new(false)),
                fiber: Some(fiber),
                id: CONTEXT_IDS.fetch_add(1, Ordering::Relaxed),
                label: RwLock::new(label),
            }),
        }
    }

    /// A derived context that adjusts one table and leaves the parent untouched,
    /// so recovery is implicit: discarding the child suffices (§5.1.2).
    fn derive(&self, isolate: Option<(Key, Realm)>, intercept: Option<(Key, Meta)>) -> Context {
        let mut iso = HashMap::new();
        if let Some((k, r)) = isolate {
            iso.insert(k, r);
        }
        let mut itc = HashMap::new();
        if let Some((k, m)) = intercept {
            itc.insert(k, m);
        }
        Context {
            data: Arc::new(CtxData {
                runtime: self.data.runtime.clone(),
                parent: Some(self.clone()),
                isolate: RwLock::new(iso),
                intercept: RwLock::new(itc),
                // Effects installed through a derived context still belong to
                // the owner, so they share its accumulator.
                dispose: self.data.dispose.clone(),
                disposed: self.data.disposed.clone(),
                fiber: self.data.fiber.clone(),
                id: CONTEXT_IDS.fetch_add(1, Ordering::Relaxed),
                label: RwLock::new(self.label()),
            }),
        }
    }

    pub fn runtime(&self) -> &Arc<Runtime> {
        &self.data.runtime
    }

    pub fn id(&self) -> u64 {
        self.data.id
    }

    pub fn parent(&self) -> Option<&Context> {
        self.data.parent.as_ref()
    }

    pub fn fiber(&self) -> Option<Fiber> {
        self.data
            .fiber
            .as_ref()
            .and_then(|w| w.upgrade())
            .map(Fiber)
    }

    pub fn fiber_id(&self) -> Option<FiberId> {
        self.data.fiber.as_ref().and_then(|w| w.upgrade()).map(|f| f.id)
    }

    pub fn label(&self) -> String {
        self.data.label.read().clone()
    }

    pub fn set_label(&self, label: impl Into<String>) {
        *self.data.label.write() = label.into();
    }

    /// `ρ(k)`: resolve a key to the realm this context reads it through.
    pub fn realm_for(&self, key: Key) -> Realm {
        let mut cursor = Some(self);
        while let Some(ctx) = cursor {
            if let Some(realm) = ctx.data.isolate.read().get(key) {
                return *realm;
            }
            cursor = ctx.data.parent.as_ref();
        }
        Realm::of_key(key)
    }

    /// `ctx.isolate(key, realm)`: derive a context whose binding for `key` is a
    /// realm of its own, so two such contexts resolve to independent values.
    pub fn isolate(&self, key: Key) -> Context {
        self.isolate_as(key, self.data.runtime.fresh_realm())
    }

    pub fn isolate_as(&self, key: Key, realm: Realm) -> Context {
        self.derive(Some((key, realm)), None)
    }

    /// `ctx.intercept(key, metadata)`: adjust how a binding is used.
    pub fn with_intercept<M: Any + Send + Sync>(&self, key: Key, meta: M) -> Context {
        self.derive(None, Some((key, Arc::new(meta))))
    }

    /// Merge interception metadata into this context in place.
    pub fn intercept_here<M: Any + Send + Sync>(&self, key: Key, meta: M) {
        self.data.intercept.write().insert(key, Arc::new(meta));
    }

    pub fn intercept(&self, key: Key) -> Option<Meta> {
        let mut cursor = Some(self);
        while let Some(ctx) = cursor {
            if let Some(meta) = ctx.data.intercept.read().get(key) {
                return Some(meta.clone());
            }
            cursor = ctx.data.parent.as_ref();
        }
        None
    }

    // ---- effects ---------------------------------------------------------

    /// `ctx.effect(callback)`: the sole primitive through which a context is
    /// mutated (Algorithm 1). The callback records inverses; the runtime holds
    /// their twisted composite and reverts it LIFO.
    pub fn effect<F>(&self, body: F) -> Disposer
    where
        F: FnOnce(&mut EffectScope<'_>),
    {
        let armed = Arc::new(AtomicBool::new(true));
        let mut scope = EffectScope {
            ctx: self,
            inverses: Vec::new(),
            armed: armed.clone(),
        };
        body(&mut scope);
        let composite = Arc::new(Mutex::new(Some(scope.inverses)));

        {
            let composite = composite.clone();
            let armed = armed.clone();
            let mut stack = self.data.dispose.lock();
            stack.push(Box::new(move || {
                if armed.swap(false, Ordering::SeqCst) {
                    if let Some(inverses) = composite.lock().take() {
                        for inverse in inverses.into_iter().rev() {
                            inverse();
                        }
                    }
                }
            }));
        }

        Disposer::new(composite, armed)
    }

    /// Revert every effect this context holds, LIFO. Called when a component is
    /// unloaded; safe to call twice.
    pub fn dispose(&self) {
        if self.data.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        let inverses: Vec<Inverse> = {
            let mut stack = self.data.dispose.lock();
            std::mem::take(&mut *stack)
        };
        for inverse in inverses.into_iter().rev() {
            inverse();
        }
    }

    /// Run and clear the accumulator without marking the context disposed.
    /// This is the fiber's `fiber.dispose`: reloads accumulate into it, and an
    /// unload drains it, leaving the fiber ready to load again.
    pub(crate) fn drain(&self) {
        let inverses: Vec<Inverse> = {
            let mut stack = self.data.dispose.lock();
            std::mem::take(&mut *stack)
        };
        for inverse in inverses.into_iter().rev() {
            inverse();
        }
    }

    pub fn is_disposed(&self) -> bool {
        self.data.disposed.load(Ordering::SeqCst)
    }

    // ---- coeffects -------------------------------------------------------

    /// The binding `key` resolves to, if any.
    pub fn binding(&self, key: Key) -> Option<Binding> {
        self.data.runtime.binding(self.realm_for(key))
    }

    /// `ctx.get(key)`: a store lookup that never fails.
    pub fn get<T: Any + Send + Sync>(&self, key: Key) -> Option<Arc<T>> {
        self.binding(key).and_then(|b| b.downcast::<T>())
    }

    pub fn has(&self, key: Key) -> bool {
        self.binding(key).is_some()
    }

    /// `ctx.set(key, value)`: provide a coeffect. This is an ordinary tracked
    /// effect, so withdrawing it is automatic (Algorithm 2).
    pub fn set<T: Any + Send + Sync>(&self, key: Key, value: T) -> Disposer {
        let shared: Arc<dyn Any + Send + Sync> = Arc::new(value);
        self.set_shared(key, shared)
    }

    pub fn set_shared(&self, key: Key, value: Arc<dyn Any + Send + Sync>) -> Disposer {
        let ctx = self.clone();
        let provider = self.fiber_id();
        self.effect(move |scope| {
            let realm = ctx.realm_for(key);
            let previous = ctx.data.runtime.install(Binding {
                key,
                realm,
                value: value.clone(),
                provider,
            });
            if let Some(id) = provider {
                if let Some(f) = ctx.data.runtime.fiber(id) {
                    f.mark_provided(key);
                }
            }
            ctx.data.runtime.emit(Event::BindingInstalled { key, realm, provider });
            ctx.data.runtime.notify(&[(key, realm)]);

            let ctx2 = ctx.clone();
            scope.on_dispose(move || {
                let removed = ctx2.data.runtime.withdraw(realm, provider);
                if removed.is_none() {
                    return;
                }
                if let Some(id) = provider {
                    if let Some(f) = ctx2.data.runtime.fiber(id) {
                        f.mark_withdrawn(key);
                    }
                }
                // Restore whatever this binding displaced, if its provider is
                // still in service — recovery must return the context to the
                // state the effect found it in, not merely to "empty".
                if let Some(prev) = previous {
                    let alive = match prev.provider {
                        None => true,
                        Some(pid) => ctx2
                            .data
                            .runtime
                            .fiber(pid)
                            .map(|f| f.is_active())
                            .unwrap_or(false),
                    };
                    if alive {
                        ctx2.data.runtime.install(prev);
                    }
                }
                ctx2.data.runtime.emit(Event::BindingRemoved { key, realm });
                ctx2.data.runtime.notify(&[(key, realm)]);
            });
        })
    }

    /// A distinct value per key, used by the loader's managed realms.
    pub fn set_in_realm<T: Any + Send + Sync>(&self, key: Key, realm: Realm, value: T) -> Disposer {
        self.isolate_as(key, realm).set(key, value)
    }

    /// Algorithm 6: read a coeffect through the accessing fiber's own view,
    /// enforcing its coeffect specification at the point of use.
    pub fn resolve<T: Any + Send + Sync>(&self, key: Key) -> Result<Arc<T>, ResolveError> {
        let mut cursor = Some(self.clone());
        while let Some(ctx) = cursor {
            match ctx.fiber() {
                Some(fiber) => {
                    if let Some(value) = fiber.0.committed(key) {
                        return value
                            .downcast::<T>()
                            .map_err(|_| ResolveError::TypeMismatch(key));
                    }
                    if fiber.0.injects(key) {
                        return Err(ResolveError::Inactive(key));
                    }
                    cursor = Some(fiber.0.parent.clone());
                }
                None => {
                    return match self.get::<T>(key) {
                        Some(value) => Ok(value),
                        None => Err(ResolveError::Undeclared(key)),
                    };
                }
            }
        }
        Err(ResolveError::Undeclared(key))
    }

    /// The older, forgiving form of [`Context::resolve`]: whatever is bound right
    /// now, regardless of the caller's specification. Used by infrastructure that
    /// deliberately reads outside its own dependencies.
    pub fn peek<T: Any + Send + Sync>(&self, key: Key) -> Option<Arc<T>> {
        self.get(key)
    }

    // ---- composition -----------------------------------------------------

    /// `ctx.use(component, config)`: instantiate a component. The instantiation
    /// is an ordinary tracked effect of this context, so unloading the parent
    /// cascades to the child (Algorithm 4).
    pub fn use_component(&self, component: Component, config: impl Into<ConfigValue>) -> Fiber {
        let fiber = Fiber::new(self.clone(), component, config.into());
        let tracked = fiber.clone();
        self.effect(move |scope| {
            let retired = tracked.clone();
            // O-Retire: the inverse forces the target to ⊥ and unloads.
            scope.on_dispose(move || retired.retire());
            // O-Insert: the callback initiates the child's lifecycle.
            tracked.refresh();
        });
        fiber
    }

    /// Instantiate with a pre-built configuration value.
    pub fn use_with(&self, component: Component, config: ConfigValue) -> Fiber {
        self.use_component(component, config)
    }
}

impl std::fmt::Debug for Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Context")
            .field("id", &self.data.id)
            .field("label", &self.label())
            .field("fiber", &self.fiber_id())
            .finish()
    }
}
