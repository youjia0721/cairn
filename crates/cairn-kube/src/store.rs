//! The object store: one map of live objects, versioned for cheap change
//! detection.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::RwLock;

use crate::object::{Resource, Summary, jint, kind_info};

#[derive(Default)]
pub struct Store {
    resources: RwLock<HashMap<String, Resource>>,
    version: AtomicU64,
}

impl Store {
    pub fn new() -> Arc<Store> {
        Arc::new(Store::default())
    }

    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    fn bump(&self) -> u64 {
        self.version.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn upsert(&self, resource: Resource) -> bool {
        let same = self
            .resources
            .read()
            .get(&resource.uid)
            .map(|existing| Arc::ptr_eq(&existing.raw, &resource.raw))
            .unwrap_or(false);
        if same {
            return false;
        }
        self.resources.write().insert(resource.uid.clone(), resource);
        self.bump();
        true
    }

    pub fn upsert_many(&self, resources: impl IntoIterator<Item = Resource>) -> usize {
        let mut changed = 0;
        {
            let mut map = self.resources.write();
            for resource in resources {
                map.insert(resource.uid.clone(), resource);
                changed += 1;
            }
        }
        if changed > 0 {
            self.bump();
        }
        changed
    }

    /// Fold usage numbers onto the objects they belong to.
    ///
    /// Metrics arrive separately from objects (a different API, a different
    /// cadence), so they are merged here instead of replacing anything. The
    /// lookup is by kind + namespace + name because that is what the metrics API
    /// reports; the store's own key is the UID.
    pub fn apply_metrics(&self, samples: &[crate::metrics::MetricSample]) -> usize {
        use std::collections::HashMap;

        let mut applied = 0;
        let mut map = self.resources.write();
        if map.is_empty() || samples.is_empty() {
            return 0;
        }

        // Index by the identity metrics use, once per call.
        let mut index: HashMap<(String, String, String), String> = HashMap::new();
        for (uid, resource) in map.iter() {
            index.insert(
                (
                    resource.kind.to_string(),
                    resource.namespace.clone().unwrap_or_default(),
                    resource.name.clone(),
                ),
                uid.clone(),
            );
        }

        for sample in samples {
            let key = (
                sample.kind.to_string(),
                sample.namespace.clone().unwrap_or_default(),
                sample.name.clone(),
            );
            let Some(uid) = index.get(&key) else { continue };
            let Some(resource) = map.get(uid).cloned() else {
                continue;
            };
            let mut value = resource.raw.as_ref().clone();
            let containers: serde_json::Map<String, serde_json::Value> = sample
                .containers
                .iter()
                .map(|container| {
                    (
                        container.name.clone(),
                        serde_json::json!({
                            "cpu_millis": container.cpu_millis,
                            "memory_mib": container.memory_mib,
                        }),
                    )
                })
                .collect();
            let mut metrics = serde_json::json!({
                "cpu_millis": sample.cpu_millis,
                "memory_mib": sample.memory_mib,
                "containers": containers,
            });
            if let Some(rx) = sample.rx_bps {
                metrics["network_rx_bps"] = serde_json::json!(rx);
            }
            if let Some(tx) = sample.tx_bps {
                metrics["network_tx_bps"] = serde_json::json!(tx);
            }
            value["metrics"] = metrics;
            if let Some(parsed) = crate::object::Resource::parse(resource.kind, value) {
                map.insert(uid.clone(), parsed);
                applied += 1;
            }
        }
        drop(map);
        if applied > 0 {
            self.bump();
        }
        applied
    }

    /// Replace every object of one kind with a fresh snapshot, in one version
    /// bump, and report how many objects the snapshot had.
    pub fn replace_kind(&self, kind: &'static str, items: Vec<Resource>) -> usize {
        let count = items.len();
        {
            let mut map = self.resources.write();
            let keep: std::collections::HashSet<String> =
                items.iter().map(|r| r.uid.clone()).collect();
            map.retain(|uid, resource| resource.kind != kind || keep.contains(uid));
            for mut resource in items {
                // Metrics are an overlay on the object, written by a provider
                // between snapshots. A fresh list from the API carries no
                // `metrics` field, so without this the next poll would erase a
                // provider's numbers every three seconds.
                if resource.raw.get("metrics").is_none() {
                    if let Some(metrics) = map
                        .get(&resource.uid)
                        .and_then(|previous| previous.raw.get("metrics"))
                        .cloned()
                    {
                        if let Some(object) = std::sync::Arc::make_mut(&mut resource.raw).as_object_mut()
                        {
                            object.insert("metrics".into(), metrics);
                        }
                    }
                }
                map.insert(resource.uid.clone(), resource);
            }
        }
        self.bump();
        count
    }

    pub fn remove(&self, uid: &str) -> bool {
        let removed = self.resources.write().remove(uid).is_some();
        if removed {
            self.bump();
        }
        removed
    }

    pub fn clear(&self) {
        self.resources.write().clear();
        self.bump();
    }

    pub fn get(&self, uid: &str) -> Option<Resource> {
        self.resources.read().get(uid).cloned()
    }

    pub fn get_by(&self, kind: &str, namespace: Option<&str>, name: &str) -> Option<Resource> {
        let store = self.resources.read();
        store.values().find(|r| {
            r.kind == kind
                && r.name == name
                && match namespace {
                    Some(ns) => r.namespace.as_deref() == Some(ns),
                    None => true,
                }
        }).cloned()
    }

    /// All objects of a kind, newest last, optionally filtered by namespace.
    pub fn list(&self, kind: &str, namespace: Option<&str>) -> Vec<Resource> {
        let mut items: Vec<Resource> = self
            .resources
            .read()
            .values()
            .filter(|r| r.kind == kind)
            .filter(|r| match namespace {
                Some(ns) => r.namespace.as_deref() == Some(ns),
                None => true,
            })
            .cloned()
            .collect();
        items.sort_by(|a, b| a.name.cmp(&b.name));
        items
    }

    pub fn list_all(&self) -> Vec<Resource> {
        self.resources.read().values().cloned().collect()
    }

    pub fn count(&self, kind: &str) -> usize {
        self.resources.read().values().filter(|r| r.kind == kind).count()
    }

    pub fn namespaces(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .resources
            .read()
            .values()
            .filter(|r| r.kind == "Namespace")
            .map(|r| r.name.clone())
            .collect();
        v.sort();
        v
    }

    pub fn summary(&self) -> Summary {
        let store = self.resources.read();
        let mut summary = Summary::default();
        let mut pods_running = 0;
        for r in store.values() {
            match r.kind {
                "Node" => {
                    summary.nodes_total += 1;
                    if r.status() == "Ready" {
                        summary.nodes_ready += 1;
                    }
                    summary.cpu_capacity +=
                        crate::object::node_cpu_capacity_millis(&r.raw);
                    summary.mem_capacity +=
                        crate::object::node_memory_capacity_mib(&r.raw);
                    summary.cpu_used += jint(&r.raw, "metrics.cpu_millis").unwrap_or(0);
                    summary.mem_used += jint(&r.raw, "metrics.memory_mib").unwrap_or(0);
                }
                "Pod" => {
                    summary.pods_total += 1;
                    let status = r.status();
                    if status == "Running" {
                        pods_running += 1;
                    }
                    if r.severity() == 2 {
                        summary.pods_failing += 1;
                    }
                }
                "Deployment" => {
                    summary.deployments += 1;
                    let ready = jint(&r.raw, "status.readyReplicas").unwrap_or(0);
                    let desired = jint(&r.raw, "spec.replicas").unwrap_or(0);
                    if ready < desired {
                        summary.deployments_unavailable += 1;
                    }
                }
                "Namespace" => summary.namespaces += 1,
                _ => {}
            }
        }
        summary.pods_running = pods_running;
        summary
    }

    /// Kinds present in the store, in the order of the built-in catalog.
    pub fn kinds_present(&self) -> Vec<&'static str> {
        let store = self.resources.read();
        let mut kinds: Vec<&'static str> = Vec::new();
        for r in store.values() {
            if !kinds.contains(&r.kind) {
                kinds.push(r.kind);
            }
        }
        kinds.sort_by_key(|k| kind_info(k).map(|i| i.category as u8).unwrap_or(9));
        kinds
    }
}
