//! Key naming and interning (specification §2).
//!
//! `cairn_core::Key` is a `&'static str`. A manifest arrives as a `String`, so
//! names have to be interned for the lifetime of the process. This is the one
//! place where P1 is not fully revertible: a leaked string cannot be reclaimed
//! on unload. The paper's §6.4 asks an unload to undo symbol registration; a
//! native Rust `&'static str` has no such operation, and the specification says
//! so rather than pretending otherwise.

use cairn_core::Key;
use parking_lot::RwLock;
use std::collections::HashSet;
use std::sync::OnceLock;

/// The host's own capability, expressed in exactly the same schema protocol a
/// third-party component uses. `cairn-app` publishes this from a normal
/// component that injects `cluster`; there is no special host API.
pub const HOST_SNAPSHOT_KEY: &str = "cairn.host/cluster-snapshot@1";
pub const HOST_SNAPSHOT_SCHEMA: &str = "cairn.host/cluster-snapshot.v1";

static INTERNED: OnceLock<RwLock<HashSet<Key>>> = OnceLock::new();

/// Intern a name into a `&'static str` suitable for `Key` and `Component::name`.
/// Repeating a name returns the same pointer, which matters because
/// `Realm::of_key` hashes the *name* to decide where providers and consumers
/// meet.
pub fn intern_key(raw: &str) -> Key {
    let table = INTERNED.get_or_init(|| RwLock::new(HashSet::new()));
    if let Some(found) = table.read().get(raw).copied() {
        return found;
    }
    let mut write = table.write();
    if let Some(found) = write.get(raw).copied() {
        return found;
    }
    let leaked: Key = Box::leak(raw.to_owned().into_boxed_str());
    write.insert(leaked);
    leaked
}

/// How many names have been interned (diagnostics and tests).
pub fn interned_len() -> usize {
    INTERNED
        .get()
        .map(|table| table.read().len())
        .unwrap_or(0)
}

/// Validate the namespaced form `<vendor.package>/<name>@<major>`.
///
/// The namespace is what keeps two independently developed providers from
/// colliding on a key (paper §6.6, "Key namespacing"), and `@major` is the
/// coarse compatibility marker a consumer checks at load time.
pub fn validate_key(raw: &str) -> Result<(), String> {
    let (namespace, rest) = raw
        .split_once('/')
        .ok_or_else(|| format!("key `{raw}` must be <vendor.package>/<name>@<major>"))?;
    let (name, major) = rest
        .split_once('@')
        .ok_or_else(|| format!("key `{raw}` is missing its @major version"))?;
    if namespace.split('.').count() < 2 {
        return Err(format!(
            "key `{raw}`: namespace must contain at least one dot, e.g. acme.telemetry/metrics@1"
        ));
    }
    for segment in namespace.split('.') {
        if !is_ident(segment) {
            return Err(format!("key `{raw}`: bad namespace segment `{segment}`"));
        }
    }
    if !is_ident(name) {
        return Err(format!("key `{raw}`: bad name `{name}`"));
    }
    if major.is_empty() || !major.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("key `{raw}`: @major must be a number"));
    }
    if major.parse::<u32>().is_err() {
        return Err(format!("key `{raw}`: @major is out of range"));
    }
    Ok(())
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.bytes();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return false,
    }
    chars.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// The `@major` part of a validated key.
pub fn key_major(raw: &str) -> Option<u32> {
    raw.split_once('@').and_then(|(_, m)| m.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_namespaced_keys() {
        assert!(validate_key("acme.hello/greeting@1").is_ok());
        assert!(validate_key("cairn.host/cluster-snapshot@1").is_ok());
        assert_eq!(key_major("acme.hello/greeting@12"), Some(12));
    }

    #[test]
    fn rejects_collision_prone_keys() {
        for bad in [
            "cluster",
            "greeting@1",
            "acme/greeting@1",
            "acme.hello/greeting",
            "Acme.Hello/Greeting@1",
            "acme.hello/greeting@v1",
        ] {
            assert!(validate_key(bad).is_err(), "`{bad}` should be rejected");
        }
    }

    #[test]
    fn interning_is_stable() {
        let a = intern_key("acme.test/value@1");
        let b = intern_key("acme.test/value@1");
        assert_eq!(a.as_ptr(), b.as_ptr());
    }
}
