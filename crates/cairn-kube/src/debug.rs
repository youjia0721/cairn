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

/// Default image for a node shell. netshoot carries the networking and
/// filesystem tools node troubleshooting usually needs; overridable in Settings.
pub const DEFAULT_NODE_SHELL_IMAGE: &str = "nicolaka/netshoot:latest";

/// Namespace where node-shell pods are created.
pub const NODE_SHELL_NAMESPACE: &str = "default";

/// Container name inside a node-shell pod.
pub const NODE_SHELL_CONTAINER: &str = "node-shell";

/// Label value on disposable debug pods created by Cairn.
pub const DEBUG_POD_COMPONENT: &str = "namespace-debug";

/// Which of the two debug scopes the operator chose in the pod drawer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugScope {
    /// Append an ephemeral container to the pod being debugged. Kubernetes
    /// cannot remove it without deleting that pod.
    Pod,
    /// Create a separate disposable debug pod in the namespace, pinned to the
    /// same node. It can be deleted cleanly when the session ends.
    Namespace,
}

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

/// A unique DNS label for a disposable namespace debug pod. The source pod
/// name is sanitised so labels and dots from StatefulSets cannot break the
/// generated pod name.
pub fn namespace_debug_name(source_pod: &str) -> String {
    let mut clean: String = source_pod
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while clean.starts_with('-') {
        clean.remove(0);
    }
    while clean.ends_with('-') {
        clean.pop();
    }
    if clean.is_empty() {
        clean.push_str("pod");
    }
    clean.truncate(26);
    while clean.ends_with('-') {
        clean.pop();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let suffix = ((now & 0xffff_ffff) as u32) ^ (std::process::id().wrapping_mul(2_654_435_761));
    format!("cairn-debug-{clean}-{suffix:08x}")
}

/// Build a disposable debug pod in `namespace`, pinned to the source pod's node
/// when the source declares one. Unlike an ephemeral container, this pod is an
/// independent object: deleting it leaves the workload pod untouched.
///
/// `source` is the full Pod JSON used only to read `spec.nodeName` and
/// `spec.imagePullSecrets`, so a private debug image can still be pulled on a
/// cluster that needs registry credentials.
pub fn namespace_debug_pod(
    source: &Value,
    namespace: &str,
    name: &str,
    image: &str,
    container_name: &str,
) -> Result<Value, String> {
    let namespace = namespace.trim();
    let name = name.trim();
    let image = image.trim();
    let container = ephemeral_container(container_name, image, None)?;
    if namespace.is_empty() {
        return Err("namespace is required".into());
    }
    if name.is_empty() || name.len() > 63 {
        return Err("debug pod name must be 1-63 characters".into());
    }
    let source_pod = source
        .pointer("/metadata/name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut spec = json!({
        "restartPolicy": "Never",
        "terminationGracePeriodSeconds": 0,
        "tolerations": [{"operator": "Exists"}],
        "containers": [{
            "name": container["name"],
            "image": container["image"],
            "command": ["/bin/sh", "-c", "sleep infinity"],
            "stdin": true,
            "tty": true,
        }],
    });
    if let Some(node) = source.pointer("/spec/nodeName").and_then(Value::as_str) {
        if !node.is_empty() {
            spec["nodeName"] = Value::String(node.to_string());
        }
    }
    if let Some(secrets) = source.pointer("/spec/imagePullSecrets") {
        if secrets.is_array() {
            spec["imagePullSecrets"] = secrets.clone();
        }
    }
    Ok(json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": name,
            "namespace": namespace,
            "labels": {
                "app.kubernetes.io/managed-by": "cairn",
                "cairn.dev/component": DEBUG_POD_COMPONENT
            },
            "annotations": {
                "cairn.dev/debug-source": source_pod
            }
        },
        "spec": spec
    }))
}

/// Whether a Pod resource is a disposable debug pod created by Cairn. Used by
/// the drawer to offer a safe one-click cleanup without deleting a workload.
pub fn is_disposable_debug_pod(resource: &Value) -> bool {
    let component = resource
        .pointer("/metadata/labels/cairn.dev~1component")
        .and_then(Value::as_str)
        .unwrap_or("");
    resource.pointer("/metadata/labels/app.kubernetes.io~1managed-by")
        .and_then(Value::as_str)
        == Some("cairn")
        && (component == DEBUG_POD_COMPONENT || component == "node-shell")
}

/// A short-lived privileged pod pinned to one node. It shares the host's PID,
/// network and IPC namespaces and mounts the host root at `/host`, which is
/// what lets `crictl`, `journalctl`, `df` and `iptables` see the node itself.
pub fn node_shell_pod(
    node: &str,
    namespace: &str,
    name: &str,
    image: &str,
) -> Result<Value, String> {
    let node = node.trim();
    let namespace = namespace.trim();
    let name = name.trim();
    let image = image.trim();
    if node.is_empty() {
        return Err("node name is required".into());
    }
    if namespace.is_empty() {
        return Err("namespace is required".into());
    }
    if name.is_empty() || name.len() > 63 {
        return Err("node shell pod name must be 1-63 characters".into());
    }
    if image.is_empty() {
        return Err("image is required".into());
    }
    Ok(json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": name,
            "namespace": namespace,
            "labels": {
                "app.kubernetes.io/managed-by": "cairn",
                "cairn.dev/component": "node-shell"
            },
            "annotations": {
                "cairn.dev/node": node
            }
        },
        "spec": {
            "nodeName": node,
            "hostPID": true,
            "hostNetwork": true,
            "hostIPC": true,
            "dnsPolicy": "ClusterFirstWithHostNet",
            "restartPolicy": "Never",
            "terminationGracePeriodSeconds": 0,
            "tolerations": [{"operator": "Exists"}],
            "containers": [{
                "name": NODE_SHELL_CONTAINER,
                "image": image,
                "command": ["/bin/sh", "-c", "sleep infinity"],
                "stdin": true,
                "tty": true,
                "securityContext": {"privileged": true},
                "volumeMounts": [{"name": "host-root", "mountPath": "/host"}]
            }],
            "volumes": [{"name": "host-root", "hostPath": {"path": "/"}}]
        }
    }))
}

/// A unique pod name for a node shell, derived from the node name plus a
/// time/pid suffix. Node names may contain dots and capitals, so the node part
/// is sanitised into a DNS label first.
pub fn node_shell_name(node: &str) -> String {
    let mut clean: String = node
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while clean.starts_with('-') {
        clean.remove(0);
    }
    while clean.ends_with('-') {
        clean.pop();
    }
    if clean.is_empty() {
        clean.push_str("node");
    }
    clean.truncate(36);
    while clean.ends_with('-') {
        clean.pop();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let suffix = ((now & 0xffff_ffff) as u32) ^ (std::process::id().wrapping_mul(2_654_435_761));
    format!("cairn-node-shell-{clean}-{suffix:08x}")
}

/// Whether the node-shell pod is running, still starting, or has failed.
pub fn node_shell_ready(pod: &Value) -> Result<bool, String> {
    let phase = pod
        .pointer("/status/phase")
        .and_then(Value::as_str)
        .unwrap_or("");
    match phase {
        "Running" => Ok(true),
        "Failed" | "Succeeded" => Err(format!("node shell pod {phase}: {}", pod_problem(pod))),
        _ => Ok(false),
    }
}

/// A short human-readable reason a pod has not started (image pull error,
/// scheduling message, ...), for timeout and failure messages.
pub fn pod_problem(pod: &Value) -> String {
    for path in [
        "/status/containerStatuses/0/state/waiting/reason",
        "/status/initContainerStatuses/0/state/waiting/reason",
    ] {
        if let Some(reason) = pod.pointer(path).and_then(Value::as_str) {
            let message = pod
                .pointer(&path.replace("/reason", "/message"))
                .and_then(Value::as_str)
                .unwrap_or("");
            return if message.is_empty() {
                reason.to_string()
            } else {
                format!("{reason}: {message}")
            };
        }
    }
    if let Some(message) = pod.pointer("/status/message").and_then(Value::as_str) {
        if !message.is_empty() {
            return message.to_string();
        }
    }
    if let Some(reason) = pod.pointer("/status/reason").and_then(Value::as_str) {
        return reason.to_string();
    }
    "still pending".to_string()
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
    fn namespace_debug_pod_is_independent_and_inherits_node_and_pull_secrets() {
        let mut source = sample_pod();
        source["spec"]["nodeName"] = json!("worker-2");
        source["spec"]["imagePullSecrets"] = json!([{"name": "registry-cred"}]);
        let pod = namespace_debug_pod(
            &source,
            "payments",
            "cairn-debug-ledger-0-1",
            "busybox:1.36",
            "debug",
        )
        .unwrap();
        assert_eq!(pod["metadata"]["name"], "cairn-debug-ledger-0-1");
        assert_eq!(pod["metadata"]["namespace"], "payments");
        assert_eq!(pod["metadata"]["annotations"]["cairn.dev/debug-source"], "ledger-0");
        assert_eq!(pod["metadata"]["labels"]["cairn.dev/component"], DEBUG_POD_COMPONENT);
        assert_eq!(pod["spec"]["nodeName"], "worker-2");
        assert_eq!(pod["spec"]["imagePullSecrets"], source["spec"]["imagePullSecrets"]);
        assert_eq!(pod["spec"]["containers"][0]["name"], "debug");
        assert_eq!(pod["spec"]["containers"][0]["image"], "busybox:1.36");
        assert_eq!(pod["spec"]["containers"][0]["stdin"], true);
        assert_eq!(pod["spec"]["containers"][0]["tty"], true);
        assert!(pod["spec"]["ephemeralContainers"].is_null());
        assert!(is_disposable_debug_pod(&pod));
        assert!(!is_disposable_debug_pod(&source));
    }

    #[test]
    fn namespace_debug_name_is_a_valid_unique_dns_label() {
        let name = namespace_debug_name("ledger-0.apps.svc");
        assert!(name.starts_with("cairn-debug-ledger-0"), "{name}");
        assert!(name.len() <= 63, "{} chars: {name}", name.len());
        assert!(name.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-'));
        assert!(!name.starts_with('-') && !name.ends_with('-'));
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert_ne!(name, namespace_debug_name("ledger-0.apps.svc"));
    }

    #[test]
    fn namespace_debug_pod_rejects_empty_fields() {
        let source = sample_pod();
        assert!(namespace_debug_pod(&source, "", "pod", "busybox", "debug").is_err());
        assert!(namespace_debug_pod(&source, "default", "", "busybox", "debug").is_err());
        assert!(namespace_debug_pod(&source, "default", "pod", " ", "debug").is_err());
        assert!(namespace_debug_pod(&source, "default", "pod", "busybox", "Bad").is_err());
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


#[cfg(test)]
mod node_shell_tests {
    use super::*;

    #[test]
    fn node_shell_pod_is_privileged_on_the_host_namespaces() {
        let pod = node_shell_pod("worker-1", "default", "shell-1", "netshoot:1").unwrap();
        assert_eq!(pod["spec"]["nodeName"], "worker-1");
        assert_eq!(pod["spec"]["hostPID"], true);
        assert_eq!(pod["spec"]["hostNetwork"], true);
        assert_eq!(pod["spec"]["hostIPC"], true);
        assert_eq!(pod["spec"]["dnsPolicy"], "ClusterFirstWithHostNet");
        assert_eq!(pod["spec"]["tolerations"][0]["operator"], "Exists");
        assert_eq!(pod["spec"]["containers"][0]["securityContext"]["privileged"], true);
        assert_eq!(pod["spec"]["containers"][0]["name"], NODE_SHELL_CONTAINER);
        assert_eq!(pod["spec"]["volumes"][0]["hostPath"]["path"], "/");
        assert_eq!(pod["spec"]["containers"][0]["volumeMounts"][0]["mountPath"], "/host");
        assert_eq!(pod["metadata"]["labels"]["cairn.dev/component"], "node-shell");
        assert_eq!(pod["metadata"]["annotations"]["cairn.dev/node"], "worker-1");
    }

    #[test]
    fn node_shell_name_is_a_valid_unique_dns_label() {
        let name = node_shell_name("ip-10-0-1-23.eu-west-1.compute.internal");
        assert!(name.starts_with("cairn-node-shell-ip-10-0-1-23"), "{name}");
        assert!(name.len() <= 63, "{} chars: {name}", name.len());
        assert!(name.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-'));
        assert!(!name.starts_with('-') && !name.ends_with('-'));
        let first = node_shell_name("worker-1");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let second = node_shell_name("worker-1");
        assert_ne!(first, second);
    }

    #[test]
    fn node_shell_pod_validation_rejects_missing_fields() {
        assert!(node_shell_pod("", "default", "pod", "image").is_err());
        assert!(node_shell_pod("node", "", "pod", "image").is_err());
        assert!(node_shell_pod("node", "default", "", "image").is_err());
        assert!(node_shell_pod("node", "default", "pod", " ").is_err());
    }

    #[test]
    fn readiness_distinguishes_pending_running_and_failed() {
        let mut pod = node_shell_pod("worker-1", "default", "shell-1", "netshoot:1").unwrap();
        assert_eq!(node_shell_ready(&pod), Ok(false));
        pod["status"] = json!({"phase": "Running"});
        assert_eq!(node_shell_ready(&pod), Ok(true));
        pod["status"] = json!({
            "phase": "Failed",
            "reason": "Evicted",
            "containerStatuses": [{"state": {"waiting": {"reason": "ErrImagePull", "message": "image not found"}}}]
        });
        assert_eq!(node_shell_ready(&pod), Err("node shell pod Failed: ErrImagePull: image not found".into()));
        pod["status"] = json!({"phase": "Pending", "message": "0/1 nodes available"});
        assert_eq!(pod_problem(&pod), "0/1 nodes available");
    }
}
