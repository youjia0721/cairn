//! Relationship graph data for the detail drawer's Relations tab.
//!
//! Pure functions over the store: the view only lays out what
//! [`build`] returns. Every link is derived from `ownerReferences` or a
//! selector/backend reference the operator can verify in the YAML, never from
//! a name prefix alone (except where Kubernetes itself defines the link, like
//! `spec.volumeName` on a PVC).
use std::collections::{BTreeMap, HashSet};

use cairn_kube::object::{Resource, jint, jstr};
use cairn_kube::store::Store;
use serde_json::Value;

/// Maximum nodes shown per side; the focus card stays in the middle.
pub const MAX_SIDE: usize = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelNode {
    pub uid: String,
    pub kind: &'static str,
    pub name: String,
    pub namespace: Option<String>,
    pub detail: String,
    /// Short relationship label shown on the card ("owner", "selects", ...).
    pub edge: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RelationGraph {
    /// Left column: owners and dependencies of the focus object.
    pub upstream: Vec<RelNode>,
    /// Right column: objects owned by, selecting or using the focus object.
    pub downstream: Vec<RelNode>,
    pub focus_detail: String,
}

impl RelationGraph {
    pub fn is_empty(&self) -> bool {
        self.upstream.is_empty() && self.downstream.is_empty()
    }
}

fn display_name(resource: &Resource) -> String {
    match resource.namespace.as_deref().filter(|ns| !ns.is_empty()) {
        Some(namespace) => format!("{namespace}/{}", resource.name),
        None => resource.name.clone(),
    }
}

fn push_unique(
    side: &mut Vec<RelNode>,
    seen: &mut HashSet<(String, String)>,
    resource: &Resource,
    edge: &str,
) {
    if side.len() >= MAX_SIDE {
        return;
    }
    let key = (resource.uid.clone(), edge.to_string());
    if !seen.insert(key) {
        return;
    }
    side.push(RelNode {
        uid: resource.uid.clone(),
        kind: resource.kind,
        name: display_name(resource),
        namespace: resource.namespace.clone(),
        detail: detail(resource),
        edge: edge.to_string(),
    });
}

fn resolve(store: &Store, kind: &'static str, namespace: Option<&str>, name: &str, uid: &str) -> Option<Resource> {
    store
        .get(uid)
        .or_else(|| store.get_by(kind, namespace, name))
}

fn detail(resource: &Resource) -> String {
    let raw = resource.raw.as_ref();
    match resource.kind {
        "Pod" => {
            let phase = jstr(raw, "status.phase").unwrap_or("Unknown");
            let restarts: i64 = raw
                .pointer("/status/containerStatuses")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(|item| jint(item, "restartCount").unwrap_or(0))
                        .sum()
                })
                .unwrap_or(0);
            let node = jstr(raw, "spec.nodeName").unwrap_or("-");
            format!("{phase} · {restarts} restarts · {node}")
        }
        "Deployment" | "StatefulSet" | "ReplicaSet" | "DaemonSet" => {
            let ready = jint(raw, "status.readyReplicas")
                .or_else(|| jint(raw, "status.numberReady"))
                .unwrap_or(0);
            let desired = jint(raw, "spec.replicas")
                .or_else(|| jint(raw, "status.desiredNumberScheduled"))
                .unwrap_or(0);
            format!("ready {ready}/{desired}")
        }
        "Job" => format!(
            "succeeded {} · failed {}",
            jint(raw, "status.succeeded").unwrap_or(0),
            jint(raw, "status.failed").unwrap_or(0)
        ),
        "CronJob" => format!(
            "schedule {}",
            jstr(raw, "spec.schedule").unwrap_or("—")
        ),
        "Service" => {
            let kind = jstr(raw, "spec.type").unwrap_or("ClusterIP");
            let ip = jstr(raw, "spec.clusterIP").unwrap_or("-");
            let port = raw
                .pointer("/spec/ports/0/port")
                .and_then(Value::as_i64)
                .map(|port| format!(":{port}"))
                .unwrap_or_default();
            format!("{kind} · {ip}{port}")
        }
        "Ingress" => {
            let hosts: Vec<&str> = raw
                .pointer("/spec/rules")
                .and_then(Value::as_array)
                .map(|rules| rules.iter().filter_map(|rule| jstr(rule, "host")).collect())
                .unwrap_or_default();
            if hosts.is_empty() {
                "no host rule".into()
            } else {
                hosts.join(", ")
            }
        }
        "Node" => {
            let ready = raw
                .pointer("/status/conditions")
                .and_then(Value::as_array)
                .and_then(|conditions| {
                    conditions.iter().find(|c| jstr(c, "type") == Some("Ready"))
                })
                .and_then(|c| jstr(c, "status"))
                .unwrap_or("Unknown");
            let cordoned = raw
                .pointer("/spec/unschedulable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if cordoned {
                format!("Ready={ready} · cordoned")
            } else {
                format!("Ready={ready}")
            }
        }
        "PersistentVolumeClaim" => format!(
            "{} · {}",
            jstr(raw, "status.phase").unwrap_or("Pending"),
            raw.pointer("/status/capacity/storage")
                .and_then(Value::as_str)
                .unwrap_or("—")
        ),
        "ConfigMap" => format!("{} key(s)", raw.get("data").and_then(Value::as_object).map(|m| m.len()).unwrap_or(0)),
        "Secret" => format!(
            "{} {} key(s)",
            jstr(raw, "type").unwrap_or("Opaque"),
            raw.get("data").and_then(Value::as_object).map(|m| m.len()).unwrap_or(0)
        ),
        "PersistentVolume" => jstr(raw, "status.phase").unwrap_or("Unknown").to_string(),
        _ => jstr(raw, "apiVersion").unwrap_or("").to_string(),
    }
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

fn selector_matches(raw: &Value, labels: &BTreeMap<String, String>) -> bool {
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

fn template_labels(resource: &Resource) -> Option<BTreeMap<String, String>> {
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

/// ConfigMaps, Secrets, PVCs and ServiceAccounts a Pod references.
fn pod_references(pod: &Resource) -> Vec<&'static str> {
    let mut kinds = Vec::new();
    if let Some(volumes) = pod.raw.pointer("/spec/volumes").and_then(Value::as_array) {
        for volume in volumes {
            if volume.pointer("/persistentVolumeClaim/claimName").is_some() {
                kinds.push("PersistentVolumeClaim");
            }
            if volume.pointer("/configMap/name").is_some() {
                kinds.push("ConfigMap");
            }
            if volume.pointer("/secret/secretName").is_some() {
                kinds.push("Secret");
            }
        }
    }
    for key in ["/spec/containers", "/spec/initContainers"] {
        if let Some(containers) = pod.raw.pointer(key).and_then(Value::as_array) {
            for container in containers {
                if let Some(from) = container.get("envFrom").and_then(Value::as_array) {
                    for source in from {
                        if source.pointer("/configMapRef/name").is_some() {
                            kinds.push("ConfigMap");
                        }
                        if source.pointer("/secretRef/name").is_some() {
                            kinds.push("Secret");
                        }
                    }
                }
                if let Some(env) = container.get("env").and_then(Value::as_array) {
                    for entry in env {
                        if entry.pointer("/valueFrom/configMapKeyRef/name").is_some() {
                            kinds.push("ConfigMap");
                        }
                        if entry.pointer("/valueFrom/secretKeyRef/name").is_some() {
                            kinds.push("Secret");
                        }
                    }
                }
            }
        }
    }
    kinds.sort();
    kinds.dedup();
    kinds
}

fn references_in(resource: &Resource, kind: &str) -> Vec<String> {
    let mut names = Vec::new();
    let raw = resource.raw.as_ref();
    match kind {
        "PersistentVolumeClaim" => {
            if let Some(volumes) = raw.pointer("/spec/volumes").and_then(Value::as_array) {
                for volume in volumes {
                    if let Some(name) = volume
                        .pointer("/persistentVolumeClaim/claimName")
                        .and_then(Value::as_str)
                    {
                        names.push(name.to_string());
                    }
                }
            }
        }
        "ConfigMap" => {
            if let Some(volumes) = raw.pointer("/spec/volumes").and_then(Value::as_array) {
                for volume in volumes {
                    if let Some(name) = volume.pointer("/configMap/name").and_then(Value::as_str) {
                        names.push(name.to_string());
                    }
                }
            }
            for key in ["/spec/containers", "/spec/initContainers"] {
                if let Some(containers) = raw.pointer(key).and_then(Value::as_array) {
                    for container in containers {
                        if let Some(from) = container.get("envFrom").and_then(Value::as_array) {
                            for source in from {
                                if let Some(name) = source
                                    .pointer("/configMapRef/name")
                                    .and_then(Value::as_str)
                                {
                                    names.push(name.to_string());
                                }
                            }
                        }
                        if let Some(env) = container.get("env").and_then(Value::as_array) {
                            for entry in env {
                                if let Some(name) = entry
                                    .pointer("/valueFrom/configMapKeyRef/name")
                                    .and_then(Value::as_str)
                                {
                                    names.push(name.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        "Secret" => {
            if let Some(volumes) = raw.pointer("/spec/volumes").and_then(Value::as_array) {
                for volume in volumes {
                    if let Some(name) = volume.pointer("/secret/secretName").and_then(Value::as_str) {
                        names.push(name.to_string());
                    }
                }
            }
            for key in ["/spec/containers", "/spec/initContainers"] {
                if let Some(containers) = raw.pointer(key).and_then(Value::as_array) {
                    for container in containers {
                        if let Some(from) = container.get("envFrom").and_then(Value::as_array) {
                            for source in from {
                                if let Some(name) = source.pointer("/secretRef/name").and_then(Value::as_str) {
                                    names.push(name.to_string());
                                }
                            }
                        }
                        if let Some(env) = container.get("env").and_then(Value::as_array) {
                            for entry in env {
                                if let Some(name) = entry
                                    .pointer("/valueFrom/secretKeyRef/name")
                                    .and_then(Value::as_str)
                                {
                                    names.push(name.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    names.sort();
    names.dedup();
    names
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

/// Build the relationship graph around `resource` from the current snapshot.
pub fn build(resource: &Resource, store: &Store) -> RelationGraph {
    let mut graph = RelationGraph {
        focus_detail: detail(resource),
        ..RelationGraph::default()
    };
    let mut up_seen: HashSet<(String, String)> = HashSet::new();
    let mut down_seen: HashSet<(String, String)> = HashSet::new();
    let namespace = resource.namespace.as_deref();

    // ---- upstream: owner chain, dependencies --------------------------------
    let mut owners: Vec<RelNode> = Vec::new();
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
        let kind = owner.get("kind").and_then(Value::as_str).unwrap_or("");
        let name = owner.get("name").and_then(Value::as_str).unwrap_or("");
        let uid = owner.get("uid").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() {
            break;
        }
        let static_kind: &'static str = match kind {
            "Deployment" => "Deployment",
            "StatefulSet" => "StatefulSet",
            "DaemonSet" => "DaemonSet",
            "ReplicaSet" => "ReplicaSet",
            "Job" => "Job",
            "CronJob" => "CronJob",
            "ReplicationController" => "ReplicationController",
            _ => break,
        };
        let owner_namespace = if cairn_kube::api::api_for(static_kind).is_some_and(|api| api.namespaced) {
            namespace
        } else {
            None
        };
        let resolved = resolve(store, static_kind, owner_namespace, name, uid);
        let node = RelNode {
            uid: uid.to_string(),
            kind: static_kind,
            name: match owner_namespace {
                Some(ns) => format!("{ns}/{name}"),
                None => name.to_string(),
            },
            namespace: owner_namespace.map(str::to_string),
            detail: resolved
                .as_ref()
                .map(detail)
                .unwrap_or_else(|| "not in snapshot".into()),
            edge: "owner".into(),
        };
        owners.push(node);
        current = match resolved {
            Some(next) => next,
            None => break,
        };
    }
    // Root owner first so the chain reads top-down into the focus card.
    owners.reverse();
    for node in owners {
        if graph.upstream.len() >= MAX_SIDE {
            break;
        }
        if up_seen.insert((node.uid.clone(), node.edge.clone())) {
            graph.upstream.push(node);
        }
    }

    match resource.kind {
        "Pod" => {
            if let Some(node_name) = jstr(&resource.raw, "spec.nodeName") {
                if let Some(node) = store.get_by("Node", None, node_name) {
                    push_unique(&mut graph.upstream, &mut up_seen, &node, "node");
                }
            }
            let labels = resource.labels.clone();
            for service in store.list("Service", namespace) {
                if selector_matches(&service.raw, &labels) {
                    push_unique(&mut graph.downstream, &mut down_seen, &service, "selects");
                }
            }
            for kind in pod_references(resource) {
                for name in references_in(resource, kind) {
                    let Some(static_kind) = kind_for_reference(kind) else {
                        continue;
                    };
                    if let Some(object) = store.get_by(static_kind, namespace, &name) {
                        push_unique(&mut graph.upstream, &mut up_seen, &object, "uses");
                    }
                }
            }
        }
        "Service" => {
            let selector = resource
                .raw
                .pointer("/spec/selector")
                .and_then(Value::as_object);
            if selector.is_some_and(|selector| !selector.is_empty()) {
                for pod in store.list("Pod", namespace) {
                    if selector_matches(&resource.raw, &pod.labels) {
                        push_unique(&mut graph.downstream, &mut down_seen, &pod, "pod");
                    }
                }
            }
            for slice in store.list("EndpointSlice", namespace) {
                if slice
                    .labels
                    .get("kubernetes.io/service-name")
                    .is_some_and(|name| name == &resource.name)
                {
                    push_unique(&mut graph.downstream, &mut down_seen, &slice, "endpoints");
                }
            }
            for ingress in store.list("Ingress", namespace) {
                if ingress_backends(&ingress.raw).contains(&resource.name) {
                    push_unique(&mut graph.upstream, &mut up_seen, &ingress, "routes");
                }
            }
        }
        "Ingress" => {
            for service_name in ingress_backends(&resource.raw) {
                if let Some(service) = store.get_by("Service", namespace, &service_name) {
                    push_unique(&mut graph.downstream, &mut down_seen, &service, "service");
                }
            }
        }
        "PersistentVolumeClaim" => {
            if let Some(volume) = jstr(&resource.raw, "spec.volumeName") {
                if let Some(pv) = store.get_by("PersistentVolume", None, volume) {
                    push_unique(&mut graph.upstream, &mut up_seen, &pv, "volume");
                }
            }
            for pod in store.list("Pod", namespace) {
                let uses = pod
                    .raw
                    .pointer("/spec/volumes")
                    .and_then(Value::as_array)
                    .is_some_and(|volumes| {
                        volumes.iter().any(|volume| {
                            volume
                                .pointer("/persistentVolumeClaim/claimName")
                                .and_then(Value::as_str)
                                == Some(resource.name.as_str())
                        })
                    });
                if uses {
                    push_unique(&mut graph.downstream, &mut down_seen, &pod, "pod");
                }
            }
        }
        "ConfigMap" | "Secret" => {
            for pod in store.list("Pod", namespace) {
                if references_in(&pod, resource.kind).contains(&resource.name) {
                    push_unique(&mut graph.downstream, &mut down_seen, &pod, "pod");
                }
            }
        }
        "Node" => {
            for pod in store.list("Pod", None) {
                if jstr(&pod.raw, "spec.nodeName") == Some(resource.name.as_str()) {
                    push_unique(&mut graph.downstream, &mut down_seen, &pod, "pod");
                }
            }
        }
        _ => {}
    }

    // Owned objects: workloads show their pods (through ReplicaSet/Job
    // owners); other kinds show direct ownerReference children.
    if matches!(
        resource.kind,
        "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet" | "Job" | "CronJob"
    ) {
        let pods = crate::views::logs::workload_pods(
            store,
            resource.kind,
            namespace.unwrap_or(""),
            &resource.name,
        );
        for pod in &pods {
            push_unique(&mut graph.downstream, &mut down_seen, pod, "pod");
        }
        if resource.kind == "CronJob" {
            for job in store.list("Job", namespace) {
                if owned_by(&job, &resource.uid) {
                    push_unique(&mut graph.downstream, &mut down_seen, &job, "job");
                }
            }
        }
        if let Some(labels) = template_labels(resource) {
            for service in store.list("Service", namespace) {
                if selector_matches(&service.raw, &labels) {
                    push_unique(&mut graph.downstream, &mut down_seen, &service, "selects");
                }
            }
        }
    } else if resource.kind != "Pod" && resource.kind != "Service" {
        for candidate in store.list_all() {
            if candidate.uid != resource.uid && owned_by(&candidate, &resource.uid) {
                push_unique(&mut graph.downstream, &mut down_seen, &candidate, "owned");
            }
        }
    }

    graph
}

fn kind_for_reference(kind: &str) -> Option<&'static str> {
    match kind {
        "PersistentVolumeClaim" => Some("PersistentVolumeClaim"),
        "ConfigMap" => Some("ConfigMap"),
        "Secret" => Some("Secret"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn demo() -> (std::sync::Arc<Store>, Resource) {
        let store = Store::new();
        let add = |kind: &'static str, value: Value| {
            store.upsert(Resource::parse(kind, value).expect("resource"));
        };
        add("Node", json!({"apiVersion":"v1","kind":"Node","metadata":{"name":"worker-1","uid":"node-1"},"status":{"conditions":[{"type":"Ready","status":"True"}]}}));
        add("Deployment", json!({"apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"api","namespace":"payments","uid":"d1"},"spec":{"replicas":2,"template":{"metadata":{"labels":{"app":"api"}}}},"status":{"readyReplicas":2}}));
        add("ReplicaSet", json!({"apiVersion":"apps/v1","kind":"ReplicaSet","metadata":{"name":"api-rs","namespace":"payments","uid":"rs1","ownerReferences":[{"kind":"Deployment","name":"api","uid":"d1"}]}}));
        add("Pod", json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":"api-rs-a","namespace":"payments","uid":"p1","labels":{"app":"api"},"ownerReferences":[{"kind":"ReplicaSet","name":"api-rs","uid":"rs1"}]},"spec":{"nodeName":"worker-1","containers":[{"name":"api"}],"volumes":[{"name":"cfg","configMap":{"name":"api-config"}}]},"status":{"phase":"Running","containerStatuses":[{"restartCount":2}]}}));
        add("Service", json!({"apiVersion":"v1","kind":"Service","metadata":{"name":"api","namespace":"payments","uid":"s1"},"spec":{"selector":{"app":"api"},"ports":[{"port":80}]}}));
        add("Ingress", json!({"apiVersion":"networking.k8s.io/v1","kind":"Ingress","metadata":{"name":"api-web","namespace":"payments","uid":"i1"},"spec":{"rules":[{"host":"api.example.test","http":{"paths":[{"backend":{"service":{"name":"api"}}}]}}]}}));
        add("ConfigMap", json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"api-config","namespace":"payments","uid":"cm1"},"data":{"a":"1"}}));
        let pod = store.get("p1").expect("pod");
        (store, pod)
    }

    #[test]
    fn pod_graph_links_owner_node_service_and_configmap() {
        let (store, pod) = demo();
        let graph = build(&pod, &store);
        let kinds: Vec<(&str, &str)> = graph
            .upstream
            .iter()
            .map(|n| (n.kind, n.edge.as_str()))
            .collect();
        assert!(kinds.contains(&("Deployment", "owner")));
        assert!(kinds.contains(&("ReplicaSet", "owner")));
        assert!(kinds.contains(&("Node", "node")));
        assert!(kinds.contains(&("ConfigMap", "uses")));
        let down: Vec<(&str, &str)> = graph
            .downstream
            .iter()
            .map(|n| (n.kind, n.edge.as_str()))
            .collect();
        assert!(down.contains(&("Service", "selects")));
        // Root owner first in the upstream column.
        assert_eq!(graph.upstream[0].kind, "Deployment");
    }

    #[test]
    fn service_and_ingress_relations_go_both_ways() {
        let (store, _) = demo();
        let service = store.get("s1").expect("service");
        let graph = build(&service, &store);
        assert!(graph.upstream.iter().any(|n| n.kind == "Ingress" && n.edge == "routes"));
        assert!(graph.downstream.iter().any(|n| n.kind == "Pod" && n.edge == "pod"));
        let ingress = store.get("i1").expect("ingress");
        let graph = build(&ingress, &store);
        assert!(graph.downstream.iter().any(|n| n.kind == "Service" && n.edge == "service"));
    }

    #[test]
    fn workload_graph_lists_pods_and_selecting_services() {
        let (store, _) = demo();
        let deployment = store.get("d1").expect("deployment");
        let graph = build(&deployment, &store);
        let down: Vec<(&str, &str)> = graph
            .downstream
            .iter()
            .map(|n| (n.kind, n.edge.as_str()))
            .collect();
        assert!(down.contains(&("Pod", "pod")));
        assert!(down.contains(&("Service", "selects")));
    }
}
