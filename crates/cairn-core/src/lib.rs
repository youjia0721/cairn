//! # cairn-core — the context paradigm, as a runtime
//!
//! This crate is a direct implementation of *A Programming Paradigm for
//! Spatiotemporal Composability*. Every construct of the paper has a runtime
//! counterpart here; the table below is the counterpart of the paper's Table 2.
//!
//! | Theory (§3, §4)                         | Runtime (this crate)                       |
//! |-----------------------------------------|--------------------------------------------|
//! | `Γ∞`, the first-class context           | [`Context`]                                |
//! | `effect_Γ(e)`, `ctx.effect(callback)`   | [`Context::effect`] → [`Disposer`]          |
//! | `Σ, Σ_iso, Σ_inter`                     | [`Runtime::store`], [`Context::isolate`], [`Context::intercept`] |
//! | `get(k)`, `set(k,v)`                    | [`Context::get`], [`Context::set`]          |
//! | `⟨d,p,e,π,σ,τ,θ⟩` fiber                 | [`Fiber`]                                   |
//! | `n : 𝔑` fiber.uid                       | [`FiberId`]                                 |
//! | `d : 𝔇Γ` fiber.inject                   | [`Component::inject`]                       |
//! | `θ` lifecycle state                     | [`State`]                                   |
//! | `target(γ,n)`, recomputed by refresh    | [`Fiber::refresh`] / [`Fiber::target`]      |
//! | recover accumulator `g`                 | [`Fiber`]'s dispose stack                   |
//! | O-Insert / O-Retire                     | [`Context::use_component`] and its inverse  |
//! | declarative configuration               | [`loader::Entry`], [`loader::Loader`]       |
//!
//! ## The two dimensions
//!
//! **Temporal composability.** Every mutation of the shared environment goes
//! through [`Context::effect`]. An effect hands back an inverse; the runtime
//! folds inverses with the *twisted composition* of Definition 1 — `(f₁,g₁)∘(f₂,g₂)
//! = (f₁∘f₂, g₂∘g₁)` — so recovery is LIFO and a component's contribution to the
//! context is withdrawn exactly when its fiber unloads.
//!
//! **Spatial composability.** A component declares the coeffects it needs
//! (`inject`). Every context change is classified against that declaration as
//! activating, deactivating or neutral; a fiber activates when each declared key
//! resolves to a provider, and deactivates when one stops doing so — ahead of the
//! provider's own recovery, so a dependent always tears down against the bindings
//! it was loaded with (the coeffect ordering of Theorem 70).
//!
//! ## Design note on granularity
//!
//! Cairn uses these mechanisms at the granularity it is built for: a Kubernetes
//! IDE. A *fiber* is a live piece of the IDE — a cluster connection, a resource
//! watch, an open editor tab, a log stream. Closing a tab is an unload: the watch
//! stops, the subscription is dropped, the binding is withdrawn, and dependents
//! deactivate, with no restart and no residual state.

pub mod component;
pub mod context;
pub mod effect;
pub mod fiber;
pub mod loader;
pub mod runtime;

pub use component::{Component, ComponentBuilder, ConfigValue};
pub use context::{Context, ResolveError};
pub use effect::{Disposer, EffectScope};
pub use fiber::{Fiber, FiberId, FiberInfo, State, Target};
pub use runtime::{Binding, Event, Realm, Runtime};

/// A coeffect key. Keys are interned string literals: a coeffect is a name, and
/// the name is what components agree on when they were written by different
/// authors who coordinate on nothing else (paper §5.3).
pub type Key = &'static str;
