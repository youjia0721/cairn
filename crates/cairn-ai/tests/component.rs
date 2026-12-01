//! The AI component through the real loader: it is created, bound, withdrawn,
//! and re-created as a fresh fiber. No privileged path.

use cairn_ai::{AiHandle, ai_component, handle_key};
use cairn_core::loader::{Entry, Loader};
use cairn_core::{Context, Runtime};

#[test]
fn loader_installs_and_withdraws_the_ai_session() {
    let runtime = Runtime::new();
    let ctx = Context::root(runtime.clone());
    let mut loader = Loader::new(ctx.clone());

    let entries = vec![Entry::new("ai", ai_component(), ())];
    loader.render(&entries);
    assert!(
        ctx.get::<AiHandle>(handle_key()).is_some(),
        "the component must install its session binding"
    );

    let disabled = vec![Entry::new("ai", ai_component(), ()).disabled(true)];
    loader.render(&disabled);
    assert!(
        ctx.get::<AiHandle>(handle_key()).is_none(),
        "disabling the entry must withdraw the binding"
    );

    // A retired fiber never revives; re-enabling builds a new one.
    loader.render(&entries);
    assert!(ctx.get::<AiHandle>(handle_key()).is_some());
}
