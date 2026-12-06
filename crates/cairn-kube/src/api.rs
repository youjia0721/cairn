//! Which HTTP path serves which kind.
//!
//! Kubernetes spreads its API over `/api/v1` and a set of `/apis/<group>/<version>`
//! roots. The IDE only needs to know, for each kind it displays, which root and
//! which plural to use.

/// The address of a collection of resources.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApiResource {
    /// Either `api/v1` or `apis/<group>/<version>`.
    pub prefix: &'static str,
    /// The plural used in the path.
    pub plural: &'static str,
    pub namespaced: bool,
}

impl ApiResource {
    /// `/api/v1/namespaces/platform/pods`, or `/api/v1/nodes` for cluster-scoped
    /// kinds.
    pub fn path(&self, namespace: Option<&str>) -> String {
        match (self.namespaced, namespace) {
            (true, Some(ns)) if !ns.is_empty() => {
                format!("/{}/namespaces/{}/{}", self.prefix, ns, self.plural)
            }
            _ => format!("/{}/{}", self.prefix, self.plural),
        }
    }
}

const fn core(plural: &'static str, namespaced: bool) -> ApiResource {
    ApiResource {
        prefix: "api/v1",
        plural,
        namespaced,
    }
}

const fn grouped(prefix: &'static str, plural: &'static str, namespaced: bool) -> ApiResource {
    ApiResource {
        prefix,
        plural,
        namespaced,
    }
}

/// The kinds Cairn can fetch. Anything else is a custom resource, which needs a
/// discovery round-trip this client does not do yet.
pub fn api_for(kind: &str) -> Option<ApiResource> {
    Some(match kind {
        "Pod" => core("pods", true),
        "Service" => core("services", true),
        "ConfigMap" => core("configmaps", true),
        "Secret" => core("secrets", true),
        "ServiceAccount" => core("serviceaccounts", true),
        "PersistentVolumeClaim" => core("persistentvolumeclaims", true),
        "PersistentVolume" => core("persistentvolumes", false),
        "Node" => core("nodes", false),
        "Namespace" => core("namespaces", false),
        "Event" => core("events", true),
        "Deployment" => grouped("apis/apps/v1", "deployments", true),
        "StatefulSet" => grouped("apis/apps/v1", "statefulsets", true),
        "DaemonSet" => grouped("apis/apps/v1", "daemonsets", true),
        "ReplicaSet" => grouped("apis/apps/v1", "replicasets", true),
        "Job" => grouped("apis/batch/v1", "jobs", true),
        "CronJob" => grouped("apis/batch/v1", "cronjobs", true),
        "Ingress" => grouped("apis/networking.k8s.io/v1", "ingresses", true),
        "EndpointSlice" => grouped("apis/discovery.k8s.io/v1", "endpointslices", true),
        "StorageClass" => grouped("apis/storage.k8s.io/v1", "storageclasses", false),
        "Role" => grouped("apis/rbac.authorization.k8s.io/v1", "roles", true),
        "ClusterRole" => grouped("apis/rbac.authorization.k8s.io/v1", "clusterroles", false),
        "RoleBinding" => grouped("apis/rbac.authorization.k8s.io/v1", "rolebindings", true),
        "HorizontalPodAutoscaler" => {
            grouped("apis/autoscaling/v2", "horizontalpodautoscalers", true)
        }
        _ => dynamic::get(kind)?,
    })
}

/// Resources discovered from the API server, keyed by kind.
///
/// Built-in kinds have a static path; everything else (custom resources) is
/// registered here once discovery has run.
mod dynamic {
    use super::ApiResource;
    use parking_lot::RwLock;
    use std::collections::BTreeMap;
    use std::sync::OnceLock;

    fn table() -> &'static RwLock<BTreeMap<&'static str, ApiResource>> {
        static TABLE: OnceLock<RwLock<BTreeMap<&'static str, ApiResource>>> = OnceLock::new();
        TABLE.get_or_init(|| RwLock::new(BTreeMap::new()))
    }

    pub fn register(kind: &'static str, resource: ApiResource) {
        table().write().insert(kind, resource);
    }

    pub fn get(kind: &str) -> Option<ApiResource> {
        table().read().get(kind).copied()
    }

    pub fn kinds() -> Vec<&'static str> {
        table().read().keys().copied().collect()
    }

    pub fn clear() {
        table().write().clear();
    }
}

/// Register a kind found by discovery.
pub fn register_discovered(kind: &'static str, resource: ApiResource) {
    dynamic::register(kind, resource);
}

/// Drop everything discovery found (used when the connection changes).
pub fn clear_discovered() {
    dynamic::clear();
}

/// Kinds discovered from the server, in alphabetical order.
pub fn discovered_kinds() -> Vec<&'static str> {
    dynamic::kinds()
}

/// The kinds a live cluster client keeps in sync, in the order it fetches them:
/// the dashboard kinds first, so the first screen fills before the long tail.
pub const SYNC_KINDS: &[&str] = &[
    "Node",
    "Namespace",
    "Pod",
    "Deployment",
    "ReplicaSet",
    "StatefulSet",
    "DaemonSet",
    "Service",
    "Event",
    "ConfigMap",
    // Secrets are read so the detail drawer can show a masked view and
    // certificate metadata; the AI context redacts their data on the way out.
    "Secret",
    "Ingress",
    "PersistentVolumeClaim",
    "Job",
    "CronJob",
    "HorizontalPodAutoscaler",
    "StorageClass",
    "PersistentVolume",
    "ServiceAccount",
    "Role",
    "ClusterRole",
    "RoleBinding",
    "EndpointSlice",
];
