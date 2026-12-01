//! Components: a coeffect specification paired with an effect function (§5.1.3).

use std::any::Any;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::Key;
use crate::context::Context;

pub type ApplyResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

type ApplyFn = dyn Fn(&Context, &ConfigValue) -> ApplyResult + Send + Sync;

/// The configuration bound into a component to form its effect function.
///
/// Configurations are type-erased so the loader can treat every component
/// uniformly, and fingerprinted so reconciliation can tell a material change
/// from an incidental one without knowing the type.
#[derive(Clone)]
pub struct ConfigValue {
    value: Arc<dyn Any + Send + Sync>,
    fingerprint: u64,
}

impl Default for ConfigValue {
    fn default() -> Self {
        Self::empty()
    }
}

impl ConfigValue {
    pub fn empty() -> Self {
        Self {
            value: Arc::new(()),
            fingerprint: 0,
        }
    }

    pub fn new<T: Any + std::fmt::Debug + Send + Sync>(value: T) -> Self {
        let mut hasher = DefaultHasher::new();
        std::any::type_name::<T>().hash(&mut hasher);
        format!("{value:?}").hash(&mut hasher);
        Self {
            value: Arc::new(value),
            fingerprint: hasher.finish(),
        }
    }

    /// A stable digest of the payload, used as the reconciliation key.
    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    pub fn is<T: Any>(&self) -> bool {
        self.value.is::<T>()
    }

    pub fn with<T: Any + Send + Sync, R>(&self, f: impl FnOnce(&T) -> R) -> Option<R> {
        self.value.downcast_ref::<T>().map(f)
    }

    /// The payload as an `Arc`, cloning the pointer rather than the value.
    pub fn share<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.value.clone().downcast::<T>().ok()
    }
}

impl std::fmt::Debug for ConfigValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ConfigValue({:016x})", self.fingerprint)
    }
}

impl From<()> for ConfigValue {
    fn from(_: ()) -> Self {
        ConfigValue::empty()
    }
}

/// A component: what a fiber is an instantiation of.
///
/// `inject` is the coeffect specification `d`; `apply` is the effect function
/// `e`. Everything the component installs is installed through its fiber's
/// context, so everything is tracked and reverted on unload.
#[derive(Clone)]
pub struct Component {
    pub name: &'static str,
    pub inject: Vec<Key>,
    apply: Arc<ApplyFn>,
}

impl Component {
    pub fn builder(name: &'static str) -> ComponentBuilder {
        ComponentBuilder {
            name,
            inject: Vec::new(),
            apply: None,
        }
    }

    /// A component with no declared coeffects.
    pub fn new<F>(name: &'static str, apply: F) -> Component
    where
        F: Fn(&Context, &ConfigValue) -> ApplyResult + Send + Sync + 'static,
    {
        Component {
            name,
            inject: Vec::new(),
            apply: Arc::new(apply),
        }
    }

    /// A stable identity for the effect function: the address of the `Arc`.
    /// Two entries naming the same function share an identity, which is what
    /// lets the loader tell "same component, new config" from "different
    /// component".
    pub fn identity(&self) -> usize {
        Arc::as_ptr(&self.apply) as *const () as usize
    }

    pub(crate) fn apply(&self, ctx: &Context, config: &ConfigValue) -> ApplyResult {
        (self.apply)(ctx, config)
    }
}

impl std::fmt::Debug for Component {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Component")
            .field("name", &self.name)
            .field("inject", &self.inject)
            .finish()
    }
}

pub struct ComponentBuilder {
    name: &'static str,
    inject: Vec<Key>,
    apply: Option<Arc<ApplyFn>>,
}

impl ComponentBuilder {
    pub fn inject(mut self, keys: impl IntoIterator<Item = Key>) -> Self {
        self.inject.extend(keys);
        self
    }

    pub fn apply<F>(mut self, f: F) -> Self
    where
        F: Fn(&Context, &ConfigValue) -> ApplyResult + Send + Sync + 'static,
    {
        self.apply = Some(Arc::new(f));
        self
    }

    pub fn build(self) -> Component {
        Component {
            name: self.name,
            inject: self.inject,
            apply: self
                .apply
                .expect("ComponentBuilder::apply must be called before build"),
        }
    }
}
