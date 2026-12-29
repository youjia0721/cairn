//! Read-only cluster tools the AI assistant may request.
//!
//! The model chooses a tool name and identifiers; the host validates them,
//! reads its cluster snapshot (and `pods/log` against a live cluster) and
//! returns plain text that is bounded before it goes back to the model.
//! Nothing in this module mutates the cluster or the store: a tool result is
//! evidence, never an action. Writes still go through `Cairn::apply_ai_action`,
//! which requires a second operator click.
use cairn_ai::{ToolRequest, redact_secret};
use cairn_kube::object::{Resource, format_cpu, format_mem, jbool, jint, jstr};
use cairn_kube::store::Store;
use cairn_kube::{ClusterHandle, KubeClient};
use serde_json::Value;

/// Upper bound on one tool result sent back to the model.
pub const MAX_RESULT_CHARS: usize = 6000;

/// Run one validated tool request against a cluster handle.
pub fn execute(cluster: &ClusterHandle, request: &ToolRequest) -> Result<String, String> {
    let store = cluster.store();
    let client = cluster.client();
    run(&store, client.as_deref(), request)
}

/// Run a tool request against a store and optional live client. Kept separate
/// from [`execute`] so the executors are testable without a TCP connection.
pub fn run(
    store: &Store,
    client: Option<&KubeClient>,
    request: &ToolRequest,
) -> Result<String, String> {
    request.validate()?;
    let result = match request.tool.to_ascii_lowercase().as_str() {
        "logs" => logs(store, client, request),
        "events" => events(store, request),
        "get" => get(store, request),
        "list" => list(store, request),
        "metrics" => metrics(store, request),
        "related" => related(store, request),
        other => Err(format!("unsupported tool `{other}`")),
    }?;
    Ok(truncate(&result, MAX_RESULT_CHARS))
}

fn logs(
    store: &Store,
    client: Option<&KubeClient>,
    request: &ToolRequest,
) -> Result<String, String> {
    let pod_name = request
        .pod
        .as_deref()
        .ok_or_else(|| "logs requires `pod`".to_string())?;
    let pod = resolve(store, "Pod", request.namespace.as_deref(), pod_name)?;
    let namespace = pod
        .namespace
        .clone()
        .or_else(|| request.namespace.clone())
        .unwrap_or_default();
    let containers: Vec<String> = pod
        .raw
        .pointer("/spec/containers")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|container| jstr(container, "name").map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let container = match request.container.as_deref().filter(|name| !name.is_empty()) {
        Some(name) => name.to_string(),
        None => default_container(&pod).or_else(|| {
            if containers.len() == 1 {
                containers.first().cloned()
            } else {
                None
            }
        })
        .ok_or_else(|| {
            if containers.is_empty() {
                "the pod has no containers in the snapshot".to_string()
            } else {
                format!(
                    "Pod {namespace}/{pod_name} has several containers ({}); include `container`",
                    containers.join(", ")
                )
            }
        })?,
    };
    if !containers.is_empty() && !containers.iter().any(|name| name == &container) {
        return Err(format!(
            "container `{container}` is not in Pod {namespace}/{pod_name} (containers: {})",
            containers.join(", ")
        ));
    }
    let tail = request.tail.unwrap_or(200).clamp(1, 1000) as usize;
    match client {
        Some(client) => {
            let text = client
                .pod_logs(&namespace, &pod.name, Some(&container), request.previous, tail)
                .map_err(|error| format!("pods/log failed: {error}"))?;
            if text.trim().is_empty() {
                return Ok(format!(
                    "Pod {namespace}/{} container {container}: no log lines returned{}",
                    pod.name,
                    if request.previous { " (previous instance)" } else { "" }
                ));
            }
            Ok(tail_text(
                &format!(
                    "Pod {namespace}/{} container {container} (last {tail} lines{})",
                    pod.name,
                    if request.previous { ", previous instance" } else { "" }
                ),
                &text,
                MAX_RESULT_CHARS,
            ))
        }
        None => {
            // The simulator has no container runtime. Be explicit that this is
            // synthesized output instead of letting it pass as a real log.
            let mut text = String::from(
                "DEMO simulator: container logs are synthesized, not produced by a runtime.\n",
            );
            if request.previous {
                text.push_str("DEMO simulator: previous container instance is unavailable.\n");
            }
            text.push_str(&format!("Pod {namespace}/{} container {container}:\n", pod.name));
            for line in crate::views::logs::synth_logs(&pod.name, tail.min(80) as usize) {
                text.push_str(&line.text);
                text.push('\n');
            }
            Ok(tail_text("", &text, MAX_RESULT_CHARS))
        }
    }
}

fn default_container(pod: &Resource) -> Option<String> {
    pod.raw
        .get("metadata")
        .and_then(|metadata| metadata.get("annotations"))
        .and_then(|annotations| annotations.get("kubectl.kubernetes.io/default-container"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn events(store: &Store, request: &ToolRequest) -> Result<String, String> {
    let namespace = request.namespace.as_deref().filter(|ns| !ns.is_empty());
    let mut items = store.list("Event", namespace);
    let filter_kind = request.kind.as_deref();
    let filter_name = request.name.as_deref();
    if filter_kind.is_some() || filter_name.is_some() {
        items.retain(|event| {
            let Some(involved) = event.raw.get("involvedObject") else {
                return false;
            };
            if let Some(kind) = filter_kind {
                if !jstr(involved, "kind")
                    .is_some_and(|value| value.eq_ignore_ascii_case(kind))
                {
                    return false;
                }
            }
            if let Some(name) = filter_name {
                if jstr(involved, "name") != Some(name) {
                    return false;
                }
            }
            true
        });
    }
    if items.is_empty() {
        return Ok(format!(
            "No events found for {}.",
            describe_scope(namespace, filter_kind, filter_name)
        ));
    }
    items.sort_by(|a, b| event_time(b).cmp(&event_time(a)));
    let total = items.len();
    let mut out = format!(
        "{total} event(s) for {}, newest first:\n",
        describe_scope(namespace, filter_kind, filter_name)
    );
    for event in items.iter().take(40) {
        let kind = event
            .raw
            .get("involvedObject")
            .and_then(|object| jstr(object, "kind"))
            .unwrap_or("");
        let name = event
            .raw
            .get("involvedObject")
            .and_then(|object| jstr(object, "name"))
            .unwrap_or("");
        let event_type = jstr(&event.raw, "type").unwrap_or("Normal");
        let reason = jstr(&event.raw, "reason").unwrap_or("");
        let message = jstr(&event.raw, "message")
            .unwrap_or("")
            .replace('\n', " ");
        let count = jint(&event.raw, "count").unwrap_or(1);
        let time = event_time(event);
        let time = if time.len() >= 19 { &time[..19] } else { time.as_str() };
        let message = collapse(message, 240);
        out.push_str(&format!(
            "- {time} {event_type} {reason} {kind}/{name} (x{count}): {message}\n"
        ));
    }
    if total > 40 {
        out.push_str(&format!("… {} older events omitted\n", total - 40));
    }
    Ok(out)
}

fn describe_scope(namespace: Option<&str>, kind: Option<&str>, name: Option<&str>) -> String {
    let mut parts = Vec::new();
    if let Some(ns) = namespace {
        parts.push(format!("namespace {ns}"));
    } else {
        parts.push("all namespaces".to_string());
    }
    match (kind, name) {
        (Some(kind), Some(name)) => parts.push(format!("{kind} {name}")),
        (Some(kind), None) => parts.push(kind.to_string()),
        (None, Some(name)) => parts.push(format!("object {name}")),
        (None, None) => {}
    }
    parts.join(", ")
}

fn event_time(event: &Resource) -> String {
    ["lastTimestamp", "eventTime", "firstTimestamp"]
        .iter()
        .find_map(|field| jstr(&event.raw, field).filter(|value| !value.is_empty()))
        .unwrap_or("")
        .to_string()
}

fn get(store: &Store, request: &ToolRequest) -> Result<String, String> {
    let kind = request
        .kind
        .as_deref()
        .ok_or_else(|| "get requires `kind`".to_string())?;
    let name = request
        .name
        .as_deref()
        .ok_or_else(|| "get requires `name`".to_string())?;
    let resource = resolve(store, kind, request.namespace.as_deref(), name)?;
    let mut value = resource.raw.as_ref().clone();
    redact_secret(resource.kind, &mut value);
    if let Some(metadata) = value
        .get_mut("metadata")
        .and_then(Value::as_object_mut)
    {
        metadata.remove("managedFields");
    }
    let yaml = serde_yaml::to_string(&value).unwrap_or_else(|_| "<unserializable>".into());
    Ok(format!(
        "{kind} {} (live snapshot)\n```yaml\n{yaml}\n```",
        display_name(&resource)
    ))
}

fn list(store: &Store, request: &ToolRequest) -> Result<String, String> {
    let kind = request
        .kind
        .as_deref()
        .ok_or_else(|| "list requires `kind`".to_string())?;
    let api = cairn_kube::api::api_for(kind)
        .ok_or_else(|| format!("unknown kind `{kind}`; use `get` with a known kind"))?;
    let namespace = request.namespace.as_deref().filter(|ns| !ns.is_empty());
    let scope = if api.namespaced {
        namespace.map(|ns| format!("namespace {ns}")).unwrap_or_else(|| "all namespaces".into())
    } else {
        "cluster scope".into()
    };
    let items = store.list(kind, namespace);
    if items.is_empty() {
        return Ok(format!("No {kind} objects found in {scope}."));
    }
    let total = items.len();
    let mut out = format!("{total} {kind} object(s) in {scope}:\n");
    for item in items.iter().take(50) {
        out.push_str("- ");
        out.push_str(&brief(item));
        out.push('\n');
    }
    if total > 50 {
        out.push_str(&format!(
            "… {} more omitted; narrow with `namespace` or use `get` for one object\n",
            total - 50
        ));
    }
    Ok(out)
}

fn brief(resource: &Resource) -> String {
    let base = display_name(resource);
    match resource.kind {
        "Pod" => {
            let phase = jstr(&resource.raw, "status.phase").unwrap_or("Unknown");
            let restarts: i64 = resource
                .raw
                .pointer("/status/containerStatuses")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(|item| jint(item, "restartCount").unwrap_or(0))
                        .sum()
                })
                .unwrap_or(0);
            let node = jstr(&resource.raw, "spec.nodeName").unwrap_or("-");
            format!("{base} · {phase} · restarts {restarts} · node {node}")
        }
        "Node" => {
            let ready = resource
                .raw
                .pointer("/status/conditions")
                .and_then(Value::as_array)
                .and_then(|conditions| {
                    conditions.iter().find(|c| jstr(c, "type") == Some("Ready"))
                })
                .and_then(|c| jstr(c, "status"))
                .unwrap_or("Unknown");
            let unschedulable = jbool(&resource.raw, "spec.unschedulable").unwrap_or(false);
            format!(
                "{base} · Ready={ready}{}",
                if unschedulable { " · cordoned" } else { "" }
            )
        }
        "Deployment" | "StatefulSet" | "ReplicaSet" => {
            let ready = jint(&resource.raw, "status.readyReplicas").unwrap_or(0);
            let desired = jint(&resource.raw, "spec.replicas")
                .or_else(|| jint(&resource.raw, "status.replicas"))
                .unwrap_or(0);
            format!("{base} · ready {ready}/{desired}")
        }
        "DaemonSet" => {
            let ready = jint(&resource.raw, "status.numberReady").unwrap_or(0);
            let desired = jint(&resource.raw, "status.desiredNumberScheduled").unwrap_or(0);
            format!("{base} · ready {ready}/{desired}")
        }
        "Job" => {
            let succeeded = jint(&resource.raw, "status.succeeded").unwrap_or(0);
            let failed = jint(&resource.raw, "status.failed").unwrap_or(0);
            format!("{base} · succeeded {succeeded} · failed {failed}")
        }
        _ => base,
    }
}

fn metrics(store: &Store, request: &ToolRequest) -> Result<String, String> {
    let kind = request
        .kind
        .as_deref()
        .ok_or_else(|| "metrics requires `kind`".to_string())?;
    let name = request
        .name
        .as_deref()
        .ok_or_else(|| "metrics requires `name`".to_string())?;
    let resource = resolve(store, kind, request.namespace.as_deref(), name)?;
    let label = display_name(&resource);
    let Some(sample) = resource.raw.get("metrics") else {
        return Ok(format!(
            "No metrics sample for {kind} {label}. The cluster may not have metrics-server \
             or a Prometheus provider returning data yet."
        ));
    };
    let mut out = format!("{kind} {label} · current sample:");
    if let Some(cpu) = jint(sample, "cpu_millis") {
        out.push_str(&format!(" CPU {}", format_cpu(cpu)));
    }
    if let Some(memory) = jint(sample, "memory_mib") {
        out.push_str(&format!(" · memory {}", format_mem(memory)));
    }
    if let Some(rx) = jint(sample, "network_rx_bps") {
        out.push_str(&format!(" · network rx {rx} B/s"));
    }
    if let Some(tx) = jint(sample, "network_tx_bps") {
        out.push_str(&format!(" · network tx {tx} B/s"));
    }
    Ok(out)
}

fn related(store: &Store, request: &ToolRequest) -> Result<String, String> {
    let kind = request
        .kind
        .as_deref()
        .ok_or_else(|| "related requires `kind`".to_string())?;
    let name = request
        .name
        .as_deref()
        .ok_or_else(|| "related requires `name`".to_string())?;
    let resource = resolve(store, kind, request.namespace.as_deref(), name)?;
    let target = display_name(&resource);
    let mut sections: Vec<String> = Vec::new();

    // Owner chain, walking up until a kind has no owner reference.
    let mut chain = vec![format!("{} {}", resource.kind, resource.name)];
    let mut current = resource.clone();
    for _ in 0..6 {
        let Some(owner) = current
            .raw
            .pointer("/metadata/ownerReferences")
            .and_then(Value::as_array)
            .and_then(|owners| owners.first())
        else {
            break;
        };
        let owner_kind = owner.get("kind").and_then(Value::as_str).unwrap_or("");
        let owner_name = owner.get("name").and_then(Value::as_str).unwrap_or("");
        let owner_uid = owner.get("uid").and_then(Value::as_str).unwrap_or("");
        if owner_name.is_empty() {
            break;
        }
        chain.push(format!("{owner_kind} {owner_name}"));
        let found = store
            .get(owner_uid)
            .or_else(|| {
                let namespace = if cairn_kube::api::api_for(owner_kind).is_some_and(|api| !api.namespaced) {
                    None
                } else {
                    current.namespace.as_deref()
                };
                store.get_by(owner_kind, namespace, owner_name)
            });
        match found {
            Some(next) => current = next,
            None => break,
        }
    }
    if chain.len() > 1 {
        sections.push(format!("Owner chain: {}", chain.join(" → ")));
    }

    // Direct children by ownerReferences uid, then one more level (a
    // Deployment owns ReplicaSets, which own Pods).
    let mut child_uids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut children: Vec<String> = Vec::new();
    for candidate in store.list_all() {
        if candidate.uid == resource.uid {
            continue;
        }
        if owned_by(&candidate, &resource.uid) {
            child_uids.insert(candidate.uid.clone());
            children.push(format!("{} {}", candidate.kind, display_name(&candidate)));
        }
    }
    if matches!(
        resource.kind,
        "Deployment" | "StatefulSet" | "DaemonSet" | "Job"
    ) {
        for candidate in store.list_all() {
            if candidate.uid == resource.uid || child_uids.contains(&candidate.uid) {
                continue;
            }
            if child_uids.iter().any(|uid| owned_by(&candidate, uid)) {
                let line = format!("{} {}", candidate.kind, display_name(&candidate));
                if !children.contains(&line) {
                    children.push(line);
                }
            }
        }
    }
    if !children.is_empty() {
        children.sort();
        let total = children.len();
        children.truncate(20);
        sections.push(format!(
            "Owned objects ({total}): {}",
            children.join(", ")
        ));
    }

    // Pod-specific relations.
    if resource.kind == "Pod" {
        if let Some(node) = jstr(&resource.raw, "spec.nodeName") {
            sections.push(format!("Scheduled on Node {node}"));
        }
        let services = selecting_services(store, &resource);
        if services.is_empty() {
            sections.push("No Service selector matches this Pod's labels.".into());
        } else {
            sections.push(format!("Services selecting this Pod: {}", services.join(", ")));
        }
        let mounts = pod_references(&resource);
        if !mounts.is_empty() {
            sections.push(format!("Referenced objects: {}", mounts.join(", ")));
        }
    }

    // Workload-specific relations: Services selecting the template labels.
    if let Some(labels) = workload_labels(&resource) {
        let namespace = resource.namespace.clone();
        let services: Vec<String> = store
            .list("Service", namespace.as_deref())
            .into_iter()
            .filter(|service| selector_matches(&service.raw, &labels))
            .map(|service| format!("Service {}", service.name))
            .collect();
        if !services.is_empty() {
            sections.push(format!("Services selecting this workload: {}", services.join(", ")));
        }
    }

    if resource.kind == "Service" {
        let pods: Vec<String> = store
            .list("Pod", resource.namespace.as_deref())
            .into_iter()
            .filter(|pod| selector_matches(&resource.raw, &pod.labels))
            .map(|pod| display_name(&pod))
            .collect();
        if pods.is_empty() {
            sections.push("No Pod labels match this Service's selector.".into());
        } else {
            let total = pods.len();
            let shown: Vec<String> = pods.into_iter().take(12).collect();
            sections.push(format!(
                "Pods matching the selector ({total}): {}{}",
                shown.join(", "),
                if total > 12 { ", …" } else { "" }
            ));
        }
        let slices: Vec<String> = store
            .list("EndpointSlice", resource.namespace.as_deref())
            .into_iter()
            .filter(|slice| {
                slice
                    .labels
                    .get("kubernetes.io/service-name")
                    .is_some_and(|name| name == &resource.name)
            })
            .map(|slice| slice.name)
            .collect();
        if !slices.is_empty() {
            sections.push(format!("EndpointSlices: {}", slices.join(", ")));
        }
        let ingresses: Vec<String> = store
            .list("Ingress", resource.namespace.as_deref())
            .into_iter()
            .filter(|ingress| ingress_backends(&ingress.raw).contains(&resource.name))
            .map(|ingress| format!("Ingress {}", ingress.name))
            .collect();
        if !ingresses.is_empty() {
            sections.push(format!("Ingresses routing to this Service: {}", ingresses.join(", ")));
        }
    }

    if resource.kind == "Ingress" {
        let backends = ingress_backends(&resource.raw);
        if backends.is_empty() {
            sections.push("No Service backends are declared.".into());
        } else {
            let mut found = Vec::new();
            for backend in &backends {
                let exists = store
                    .get_by("Service", resource.namespace.as_deref(), backend)
                    .is_some();
                found.push(format!("Service {backend}{}", if exists { "" } else { " (missing)" }));
            }
            sections.push(format!("Backends: {}", found.join(", ")));
        }
    }

    if resource.kind == "Node" {
        let pods: Vec<Resource> = store
            .list("Pod", None)
            .into_iter()
            .filter(|pod| jstr(&pod.raw, "spec.nodeName") == Some(resource.name.as_str()))
            .collect();
        let failing: Vec<String> = pods
            .iter()
            .filter(|pod| {
                let phase = jstr(&pod.raw, "status.phase").unwrap_or("");
                !phase.is_empty() && phase != "Running" && phase != "Succeeded"
            })
            .map(|pod| format!("{} ({})", display_name(pod), jstr(&pod.raw, "status.phase").unwrap_or("Unknown")))
            .collect();
        sections.push(format!("Pods scheduled here: {}", pods.len()));
        if !failing.is_empty() {
            sections.push(format!("Not running: {}", failing.join(", ")));
        }
    }

    if resource.kind == "PersistentVolumeClaim" {
        let pods: Vec<String> = store
            .list("Pod", resource.namespace.as_deref())
            .into_iter()
            .filter(|pod| pod_references(pod).iter().any(|r| r == &format!("PersistentVolumeClaim {}", resource.name)))
            .map(|pod| display_name(&pod))
            .collect();
        if !pods.is_empty() {
            sections.push(format!("Pods mounting this claim: {}", pods.join(", ")));
        }
    }

    if sections.is_empty() {
        sections.push("No owner, dependents or selectors relate to this object in the current snapshot.".into());
    }
    Ok(format!("Relations for {kind} {target}:\n- {}", sections.join("\n- ")))
}

fn owned_by(resource: &Resource, owner_uid: &str) -> bool {
    resource
        .raw
        .pointer("/metadata/ownerReferences")
        .and_then(Value::as_array)
        .is_some_and(|owners| {
            owners.iter().any(|owner| {
                owner.get("uid").and_then(Value::as_str) == Some(owner_uid)
            })
        })
}

fn display_name(resource: &Resource) -> String {
    match resource.namespace.as_deref().filter(|ns| !ns.is_empty()) {
        Some(namespace) => format!("{namespace}/{}", resource.name),
        None => resource.name.clone(),
    }
}

fn resolve(
    store: &Store,
    kind: &str,
    namespace: Option<&str>,
    name: &str,
) -> Result<Resource, String> {
    let api = cairn_kube::api::api_for(kind)
        .ok_or_else(|| format!("unknown kind `{kind}`; supported built-in kinds only"))?;
    if let Some(namespace) = namespace.filter(|ns| !ns.is_empty()) {
        return store.get_by(kind, Some(namespace), name).ok_or_else(|| {
            format!("{kind} {namespace}/{name} is not in the current cluster snapshot")
        });
    }
    if !api.namespaced {
        return store
            .get_by(kind, None, name)
            .ok_or_else(|| format!("{kind} {name} is not in the current cluster snapshot"));
    }
    let matches: Vec<Resource> = store
        .list(kind, None)
        .into_iter()
        .filter(|resource| resource.name == name)
        .collect();
    match matches.len() {
        0 => Err(format!(
            "{kind} {name} is not in the current cluster snapshot"
        )),
        1 => Ok(matches.into_iter().next().expect("one match")),
        _ => Err(format!(
            "{kind} `{name}` exists in several namespaces ({}); include `namespace`",
            matches
                .iter()
                .filter_map(|resource| resource.namespace.clone())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn selector_matches(raw: &Value, labels: &std::collections::BTreeMap<String, String>) -> bool {
    let Some(selector) = raw.pointer("/spec/selector").and_then(Value::as_object) else {
        return false;
    };
    if selector.is_empty() {
        return false;
    }
    selector.iter().all(|(key, value)| {
        value
            .as_str()
            .is_some_and(|wanted| labels.get(key).is_some_and(|have| have == wanted))
    })
}

fn selecting_services(store: &Store, pod: &Resource) -> Vec<String> {
    store
        .list("Service", pod.namespace.as_deref())
        .into_iter()
        .filter(|service| selector_matches(&service.raw, &pod.labels))
        .map(|service| service.name)
        .collect()
}

fn workload_labels(resource: &Resource) -> Option<std::collections::BTreeMap<String, String>> {
    let labels = match resource.kind {
        "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet" | "Job" => {
            resource.raw.pointer("/spec/template/metadata/labels")
        }
        "CronJob" => resource
            .raw
            .pointer("/spec/jobTemplate/spec/template/metadata/labels"),
        _ => None,
    }?;
    let object = labels.as_object()?;
    Some(
        object
            .iter()
            .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_string())))
            .collect(),
    )
}

fn pod_references(pod: &Resource) -> Vec<String> {
    let namespace = pod.namespace.as_deref();
    let ns = namespace.unwrap_or("");
    let mut out: Vec<String> = Vec::new();
    if let Some(volumes) = pod.raw.pointer("/spec/volumes").and_then(Value::as_array) {
        for volume in volumes {
            if let Some(claim) = volume
                .pointer("/persistentVolumeClaim/claimName")
                .and_then(Value::as_str)
            {
                out.push(format!("PersistentVolumeClaim {ns}/{claim}"));
            }
            if let Some(config) = volume.pointer("/configMap/name").and_then(Value::as_str) {
                out.push(format!("ConfigMap {ns}/{config}"));
            }
            if let Some(secret) = volume.pointer("/secret/secretName").and_then(Value::as_str) {
                out.push(format!("Secret {ns}/{secret}"));
            }
        }
    }
    for key in ["/spec/containers", "/spec/initContainers"] {
        if let Some(containers) = pod.raw.pointer(key).and_then(Value::as_array) {
            for container in containers {
                if let Some(from) = container.get("envFrom").and_then(Value::as_array) {
                    for source in from {
                        if let Some(name) = source.pointer("/configMapRef/name").and_then(Value::as_str) {
                            out.push(format!("ConfigMap {ns}/{name}"));
                        }
                        if let Some(name) = source.pointer("/secretRef/name").and_then(Value::as_str) {
                            out.push(format!("Secret {ns}/{name}"));
                        }
                    }
                }
                if let Some(env) = container.get("env").and_then(Value::as_array) {
                    for entry in env {
                        if let Some(name) = entry
                            .pointer("/valueFrom/configMapKeyRef/name")
                            .and_then(Value::as_str)
                        {
                            out.push(format!("ConfigMap {ns}/{name}"));
                        }
                        if let Some(name) = entry
                            .pointer("/valueFrom/secretKeyRef/name")
                            .and_then(Value::as_str)
                        {
                            out.push(format!("Secret {ns}/{name}"));
                        }
                    }
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn ingress_backends(raw: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(rules) = raw.pointer("/spec/rules").and_then(Value::as_array) {
        for rule in rules {
            if let Some(paths) = rule.pointer("/http/paths").and_then(Value::as_array) {
                for path in paths {
                    if let Some(name) = path
                        .pointer("/backend/service/name")
                        .or_else(|| path.pointer("/backend/serviceName"))
                        .and_then(Value::as_str)
                    {
                        out.push(name.to_string());
                    }
                }
            }
        }
    }
    if let Some(name) = raw
        .pointer("/spec/defaultBackend/service/name")
        .or_else(|| raw.pointer("/spec/backend/serviceName"))
        .and_then(Value::as_str)
    {
        out.push(name.to_string());
    }
    out.sort();
    out.dedup();
    out
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(limit).collect();
        out.push_str("\n… (truncated)");
        out
    }
}

/// Keep the end of a text (the newest log lines) within `limit` characters.
fn tail_text(header: &str, text: &str, limit: usize) -> String {
    let body_limit = limit.saturating_sub(header.chars().count() + 32).max(200);
    let count = text.chars().count();
    let body = if count <= body_limit {
        text.to_string()
    } else {
        let skip = count - body_limit;
        let mut out = String::from("… (earlier lines omitted)\n");
        out.push_str(&text.chars().skip(skip).collect::<String>());
        out
    };
    if header.is_empty() {
        body
    } else {
        format!("{header}\n{body}")
    }
}

fn collapse(text: String, limit: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= limit {
        joined
    } else {
        let mut out: String = joined.chars().take(limit).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cairn_kube::object::Resource;
    use serde_json::json;

    fn store_with(resources: Vec<(&'static str, Value)>) -> std::sync::Arc<Store> {
        let store = Store::new();
        for (kind, value) in resources {
            let resource = Resource::parse(kind, value).expect("valid resource");
            store.upsert(resource);
        }
        store
    }

    fn request(value: Value) -> ToolRequest {
        serde_json::from_value(value).expect("tool request")
    }

    fn demo() -> std::sync::Arc<Store> {
        store_with(vec![
            (
                "Node",
                json!({
                    "apiVersion": "v1", "kind": "Node",
                    "metadata": {"name": "node-1", "uid": "node-uid"},
                    "spec": {"unschedulable": false},
                    "status": {"conditions": [{"type": "Ready", "status": "True"}]},
                    "metrics": {"cpu_millis": 1250, "memory_mib": 1024}
                }),
            ),
            (
                "Deployment",
                json!({
                    "apiVersion": "apps/v1", "kind": "Deployment",
                    "metadata": {"name": "api", "namespace": "payments", "uid": "deploy-uid"},
                    "spec": {"replicas": 2, "template": {"metadata": {"labels": {"app": "api"}}}},
                    "status": {"readyReplicas": 1, "replicas": 2}
                }),
            ),
            (
                "ReplicaSet",
                json!({
                    "apiVersion": "apps/v1", "kind": "ReplicaSet",
                    "metadata": {"name": "api-7f9c", "namespace": "payments", "uid": "rs-uid",
                        "ownerReferences": [{"kind": "Deployment", "name": "api", "uid": "deploy-uid"}]},
                    "spec": {"replicas": 2, "selector": {"matchLabels": {"app": "api"}},
                        "template": {"metadata": {"labels": {"app": "api"}}}},
                    "status": {"readyReplicas": 1}
                }),
            ),
            (
                "Pod",
                json!({
                    "apiVersion": "v1", "kind": "Pod",
                    "metadata": {"name": "api-7f9c-abc", "namespace": "payments", "uid": "pod-uid",
                        "labels": {"app": "api"},
                        "ownerReferences": [{"kind": "ReplicaSet", "name": "api-7f9c", "uid": "rs-uid"}],
                        "annotations": {"kubectl.kubernetes.io/default-container": "api"}},
                    "spec": {"nodeName": "node-1", "containers": [{"name": "api", "image": "api:v1"}],
                        "volumes": [{"name": "cfg", "configMap": {"name": "api-config"}}]},
                    "status": {"phase": "CrashLoopBackOff", "containerStatuses": [{"restartCount": 4}]},
                    "metrics": {"cpu_millis": 80, "memory_mib": 64}
                }),
            ),
            (
                "Service",
                json!({
                    "apiVersion": "v1", "kind": "Service",
                    "metadata": {"name": "api", "namespace": "payments", "uid": "svc-uid"},
                    "spec": {"selector": {"app": "api"}}
                }),
            ),
            (
                "Event",
                json!({
                    "apiVersion": "v1", "kind": "Event",
                    "metadata": {"name": "api-7f9c-abc.1", "namespace": "payments", "uid": "evt-uid"},
                    "involvedObject": {"kind": "Pod", "name": "api-7f9c-abc"},
                    "type": "Warning", "reason": "BackOff", "message": "Back-off restarting failed container",
                    "count": 5, "lastTimestamp": "2026-12-29T10:00:00Z"
                }),
            ),
        ])
    }

    #[test]
    fn logs_tool_reports_demo_synthesis_and_needs_an_unambiguous_container() {
        let store = demo();
        let req = request(json!({"tool": "logs", "pod": "api-7f9c-abc"}));
        let text = run(&store, None, &req).expect("logs");
        assert!(text.contains("synthesized"));
        assert!(text.contains("api-7f9c-abc"));

        let store = store_with(vec![(
            "Pod",
            json!({
                "apiVersion": "v1", "kind": "Pod",
                "metadata": {"name": "two", "namespace": "default", "uid": "p2"},
                "spec": {"containers": [{"name": "a"}, {"name": "b"}]}
            }),
        )]);
        let err = run(
            &store,
            None,
            &request(json!({"tool": "logs", "pod": "two"})),
        )
        .expect_err("two containers need a choice");
        assert!(err.contains("a, b"));
    }

    #[test]
    fn events_tool_filters_by_object_and_formats_newest_first() {
        let store = demo();
        let text = run(
            &store,
            None,
            &request(json!({"tool": "events", "namespace": "payments", "kind": "Pod", "name": "api-7f9c-abc"})),
        )
        .expect("events");
        assert!(text.contains("BackOff"));
        assert!(text.contains("Pod/api-7f9c-abc"));
        let none = run(
            &store,
            None,
            &request(json!({"tool": "events", "kind": "Pod", "name": "other"})),
        )
        .expect("empty");
        assert!(none.contains("No events"));
    }

    #[test]
    fn get_tool_redacts_secrets_and_hides_managed_fields() {
        let store = store_with(vec![(
            "Secret",
            json!({
                "apiVersion": "v1", "kind": "Secret",
                "metadata": {"name": "db", "namespace": "payments", "uid": "s1",
                    "managedFields": [{"manager": "kubectl"}]},
                "data": {"password": "c2VjcmV0"}
            }),
        )]);
        let text = run(
            &store,
            None,
            &request(json!({"tool": "get", "kind": "Secret", "namespace": "payments", "name": "db"})),
        )
        .expect("get");
        assert!(text.contains("<redacted>"));
        assert!(!text.contains("c2VjcmV0"));
        assert!(!text.contains("managedFields"));
    }

    #[test]
    fn list_and_metrics_tools_answer_from_the_snapshot() {
        let store = demo();
        let listed = run(
            &store,
            None,
            &request(json!({"tool": "list", "kind": "Pod", "namespace": "payments"})),
        )
        .expect("list");
        assert!(listed.contains("payments/api-7f9c-abc"));
        assert!(listed.contains("CrashLoopBackOff"));
        assert!(listed.contains("restarts 4"));

        let metrics = run(
            &store,
            None,
            &request(json!({"tool": "metrics", "kind": "Pod", "namespace": "payments", "name": "api-7f9c-abc"})),
        )
        .expect("metrics");
        assert!(metrics.contains("80m"));
        assert!(metrics.contains("MiB"));
        let none = run(
            &store,
            None,
            &request(json!({"tool": "metrics", "kind": "Node", "name": "node-1"})),
        )
        .expect("node metrics");
        assert!(none.contains("1.25"));
        assert!(none.contains("GiB"));
    }

    #[test]
    fn related_tool_walks_owners_services_and_references() {
        let store = demo();
        let pod = run(
            &store,
            None,
            &request(json!({"tool": "related", "kind": "Pod", "namespace": "payments", "name": "api-7f9c-abc"})),
        )
        .expect("related");
        assert!(pod.contains("Pod api-7f9c-abc → ReplicaSet api-7f9c → Deployment api"));
        assert!(pod.contains("Services selecting this Pod: api"));
        assert!(pod.contains("ConfigMap payments/api-config"));
        assert!(pod.contains("Scheduled on Node node-1"));

        let service = run(
            &store,
            None,
            &request(json!({"tool": "related", "kind": "Service", "namespace": "payments", "name": "api"})),
        )
        .expect("service related");
        assert!(service.contains("Pods matching the selector (1): payments/api-7f9c-abc"));
    }

    #[test]
    fn unknown_or_ambiguous_objects_are_explained_not_guessed() {
        let store = demo();
        let err = run(
            &store,
            None,
            &request(json!({"tool": "get", "kind": "Pod", "name": "missing"})),
        )
        .expect_err("missing pod");
        assert!(err.contains("not in the current cluster snapshot"));
        let other = store_with(vec![
            ("Pod", json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "same", "namespace": "a", "uid": "1"}})),
            ("Pod", json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "same", "namespace": "b", "uid": "2"}})),
        ]);
        let err = run(
            &other,
            None,
            &request(json!({"tool": "get", "kind": "Pod", "name": "same"})),
        )
        .expect_err("ambiguous");
        assert!(err.contains("several namespaces"));
    }
}
