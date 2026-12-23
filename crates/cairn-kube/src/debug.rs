//! Ephemeral debug containers and node shells.
//!
//! Both are ways to get a tool into a place the workload image cannot reach:
//! an ephemeral container is appended to a running pod's spec (distroless or
//! scratch images have no shell), and a node shell is a short-lived privileged
//! pod scheduled onto one node. This module holds the pure manifest and status
//! helpers so they can be tested without a cluster.

use serde_json::{Value, json};

/// Default image for an ephemeral debug container. Small enough to pull fast,
/// and overridable in Settings.
pub const DEFAULT_DEBUG_IMAGE: &str = "busybox:1.36";

/// Build the container entry that goes into `spec.ephemeralContainers`.
///
/// Ephemeral containers cannot carry ports, resources or probes; they only
/// name an image, an optional command, whether they want a terminal, and the
/// container whose namespaces they should join.
pub fn ephemeral_container(
    name: &str,
    image: &str,
    target: Option<&str>,
) -> Result<Value, String> {
    let name = name.trim();
    let image = image.trim();
    if name.is_empty() {
        return Err("container name is required".into());
    }
    if image.is_empty() {
        return Err("image is required".into());
    }
    if name.len() > 63
        || !name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        || name.starts_with('-')
        || name.ends_with('-')
    {
        return Err(format!(
            "`{name}` is not a valid container name: use lowercase letters, digits and `-`, at most 63 characters"
        ));
    }
    let mut container = json!({
        "name": name,
        "image": image,
        "stdin": true,
        "tty": true,
    });
    if let Some(target) = target.map(str::trim).filter(|target| !target.is_empty()) {
        container["targetContainerName"] = Value::String(target.to_string());
    }
    Ok(container)
}

/// Reject a name already used by any container on the pod. The API server
/// rejects this too, but a local check gives a clearer message before the
/// round-trip and keeps the test surface pure.
pub fn check_new_container_name(pod: &Value, name: &str) -> Result<(), String> {
    for path in [
        "/spec/containers",
        "/spec/initContainers",
        "/spec/ephemeralContainers",
    ] {
        let taken = pod
            .pointer(path)
            .and_then(Value::as_array)
            .map(|containers| {
                containers
                    .iter()
                    .any(|container| container.get("name").and_then(Value::as_str) == Some(name))
            })
            .unwrap_or(false);
        if taken {
            return Err(format!(
                "a container named `{name}` already exists in this pod"
            ));
        }
    }
    Ok(())
}

/// Pick a free default name instead of always suggesting `debug`, so adding a
/// second debug container does not collide with the first.
pub fn next_debug_name(pod: &Value) -> String {
    if check_new_container_name(pod, "debug").is_ok() {
        return "debug".into();
    }
    for index in 1..100 {
        let candidate = format!("debug-{index}");
        if check_new_container_name(pod, &candidate).is_ok() {
            return candidate;
        }
    }
    "debug".into()
}

/// A small snapshot of where an ephemeral container is in its lifecycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EphemeralState {
    /// The container is in the spec but has no status yet.
    Pending,
    Running,
    Terminated(String),
    /// The pod no longer declares it (the pod was replaced).
    Missing,
}

/// Read `status.ephemeralContainerStatuses` for one container.
pub fn ephemeral_state(pod: &Value, name: &str) -> EphemeralState {
    let declared = pod
        .pointer("/spec/ephemeralContainers")
        .and_then(Value::as_array)
        .map(|containers| {
            containers
                .iter()
                .any(|container| container.get("name").and_then(Value::as_str) == Some(name))
        })
        .unwrap_or(false);
    if !declared {
        return EphemeralState::Missing;
    }
    let status = pod
        .pointer("/status/ephemeralContainerStatuses")
        .and_then(Value::as_array)
        .and_then(|statuses| {
            statuses
                .iter()
                .find(|status| status.get("name").and_then(Value::as_str) == Some(name))
        });
    let Some(status) = status else {
        return EphemeralState::Pending;
    };
    let Some(state) = status.get("state").and_then(Value::as_object) else {
        return EphemeralState::Pending;
    };
    if state.get("running").is_some() {
        return EphemeralState::Running;
    }
    if let Some(terminated) = state.get("terminated") {
        let reason = terminated
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("terminated");
        let exit = terminated
            .get("exitCode")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        return EphemeralState::Terminated(format!("{reason} (exit {exit})"));
    }
    EphemeralState::Pending
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_pod() -> Value {
        json!({
            "metadata": {"name": "ledger-0", "namespace": "payments"},
            "spec": {
                "containers": [{"name": "ledger", "image": "ledger:1"}],
                "initContainers": [{"name": "migrate", "image": "ledger:1"}]
            },
            "status": {
                "containerStatuses": [{"name": "ledger", "state": {"running": {}}}]
            }
        })
    }

    #[test]
    fn ephemeral_spec_keeps_only_supported_fields() {
        let container = ephemeral_container("debug", "busybox:1.36", Some("ledger")).unwrap();
        assert_eq!(container["name"], "debug");
        assert_eq!(container["image"], "busybox:1.36");
        assert_eq!(container["targetContainerName"], "ledger");
        assert_eq!(container["stdin"], true);
        assert_eq!(container["tty"], true);
        assert!(container.get("ports").is_none());
        assert!(container.get("resources").is_none());
    }

    #[test]
    fn ephemeral_spec_rejects_bad_names_and_empty_images() {
        assert!(ephemeral_container("", "busybox", None).is_err());
        assert!(ephemeral_container("debug", "  ", None).is_err());
        assert!(ephemeral_container("Debug", "busybox", None).is_err());
        assert!(ephemeral_container("-debug", "busybox", None).is_err());
        assert!(ephemeral_container("debug", "busybox", None).is_ok());
        assert!(ephemeral_container("debug", "busybox", Some("")).unwrap().get("targetContainerName").is_none());
    }

    #[test]
    fn names_must_be_free_across_regular_init_and_ephemeral_containers() {
        let mut pod = sample_pod();
        assert!(check_new_container_name(&pod, "ledger").is_err());
        assert!(check_new_container_name(&pod, "migrate").is_err());
        assert!(check_new_container_name(&pod, "debug").is_ok());
        pod["spec"]["ephemeralContainers"] = json!([{"name": "debug"}]);
        assert!(check_new_container_name(&pod, "debug").is_err());
        assert_eq!(next_debug_name(&pod), "debug-1");
    }

    #[test]
    fn status_transitions_are_read_from_ephemeral_container_statuses() {
        let mut pod = sample_pod();
        pod["spec"]["ephemeralContainers"] = json!([{"name": "debug", "image": "busybox"}]);
        assert_eq!(ephemeral_state(&pod, "debug"), EphemeralState::Pending);
        pod["status"]["ephemeralContainerStatuses"] = json!([
            {"name": "debug", "state": {"running": {"startedAt": "2026-01-01T00:00:00Z"}}}
        ]);
        assert_eq!(ephemeral_state(&pod, "debug"), EphemeralState::Running);
        pod["status"]["ephemeralContainerStatuses"] = json!([
            {"name": "debug", "state": {"terminated": {"reason": "Completed", "exitCode": 0}}}
        ]);
        assert_eq!(
            ephemeral_state(&pod, "debug"),
            EphemeralState::Terminated("Completed (exit 0)".into())
        );
        assert_eq!(ephemeral_state(&pod, "other"), EphemeralState::Missing);
    }
}
