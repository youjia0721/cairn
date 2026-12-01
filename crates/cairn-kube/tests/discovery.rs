//! Discovery and the kind registry.
//!
//! The registry is process-global, and Cargo runs tests inside a binary in
//! parallel, so the registry assertions live in one test: a second test that
//! cleared the registry would race the first.

use cairn_kube::api;

#[test]
fn the_registry_keeps_builtins_and_gains_discovered_kinds() {
    api::clear_discovered();
    assert!(api::discovered_kinds().is_empty());
    assert!(api::api_for("Pod").is_some(), "built-ins survive a clear");
    assert!(api::api_for("Widget").is_none());

    let kind = cairn_kube::object::intern("Widget");
    api::register_discovered(
        kind,
        api::ApiResource {
            prefix: cairn_kube::object::intern("apis/example.com/v1"),
            plural: cairn_kube::object::intern("widgets"),
            namespaced: true,
        },
    );

    let resource = api::api_for("Widget").expect("registered");
    assert_eq!(
        resource.path(Some("platform")),
        "/apis/example.com/v1/namespaces/platform/widgets"
    );
    assert_eq!(resource.path(None), "/apis/example.com/v1/widgets");
    assert_eq!(resource.prefix, "apis/example.com/v1");
    assert!(api::discovered_kinds().contains(&kind));

    api::clear_discovered();
    assert!(api::api_for("Widget").is_none());
    assert!(api::api_for("Pod").is_some());
}

#[test]
fn interning_returns_one_string_per_name() {
    let a = cairn_kube::object::intern("WidgetSet");
    let b = cairn_kube::object::intern("WidgetSet");
    assert_eq!(a, b);
    assert!(std::ptr::eq(a.as_ptr(), b.as_ptr()), "same allocation");
}
