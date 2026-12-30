//! A simulated cluster.
//!
//! Cairn is a client: it has to be usable the first time it starts, on a laptop
//! with no cluster in reach, and it has to *move* — statuses changing, metrics
//! drifting, events arriving — or the interface cannot be judged. This module
//! generates a plausible cluster and keeps it alive in the background.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::cluster::{ClusterHandle, ClusterInfo};
use crate::object::{Resource, jstr, now_secs};
use crate::store::Store;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo).max(1)
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.range(0, 100) < percent
    }
    fn uid(&mut self) -> String {
        let a = self.next();
        let b = self.next();
        format!(
            "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            (a >> 32) as u32,
            (a >> 16) as u16,
            (a & 0xffff) as u16,
            (b >> 48) as u16,
            b & 0xffff_ffff_ffff
        )
    }
}

const ALPHABET: &[u8] = b"bcdfghjklmnpqrstvwxz2456789";

fn suffix(rng: &mut Rng, len: usize) -> String {
    (0..len)
        .map(|_| ALPHABET[rng.range(0, ALPHABET.len() as u64) as usize] as char)
        .collect()
}

fn ts(ago_secs: i64) -> String {
    let t = now_secs() - ago_secs;
    // 2026-01-01T00:00:00Z as an anchor; we only need monotone, plausible stamps.
    let days = t.div_euclid(86_400);
    let secs = t.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

struct App {
    namespace: &'static str,
    name: &'static str,
    image: &'static str,
    replicas: u32,
    port: u32,
}

const APPS: &[App] = &[
    App { namespace: "platform", name: "gateway", image: "ghcr.io/cairn/gateway:1.8.2", replicas: 3, port: 8080 },
    App { namespace: "platform", name: "auth-service", image: "ghcr.io/cairn/auth:2.4.0", replicas: 2, port: 8081 },
    App { namespace: "platform", name: "scheduler", image: "ghcr.io/cairn/scheduler:0.9.4", replicas: 2, port: 8082 },
    App { namespace: "payments", name: "ledger", image: "ghcr.io/cairn/ledger:3.1.7", replicas: 4, port: 9090 },
    App { namespace: "payments", name: "risk-engine", image: "ghcr.io/cairn/risk:1.2.3", replicas: 2, port: 9091 },
    App { namespace: "payments", name: "payout-worker", image: "ghcr.io/cairn/payout:0.6.1", replicas: 2, port: 9092 },
    App { namespace: "storefront", name: "web", image: "ghcr.io/cairn/web:5.2.0", replicas: 6, port: 3000 },
    App { namespace: "storefront", name: "search", image: "ghcr.io/cairn/search:2.0.5", replicas: 3, port: 7700 },
    App { namespace: "storefront", name: "cart", image: "ghcr.io/cairn/cart:1.4.2", replicas: 2, port: 8080 },
    App { namespace: "monitoring", name: "prometheus", image: "prom/prometheus:v2.55.1", replicas: 1, port: 9090 },
    App { namespace: "monitoring", name: "grafana", image: "grafana/grafana:11.3.0", replicas: 1, port: 3000 },
    App { namespace: "argocd", name: "argocd-server", image: "quay.io/argoproj/argocd:v2.12.4", replicas: 1, port: 8080 },
    App { namespace: "kube-system", name: "coredns", image: "registry.k8s.io/coredns/coredns:v1.11.3", replicas: 2, port: 53 },
];

struct NodeSpec {
    name: &'static str,
    role: &'static str,
    cpu: i64,
    mem: i64,
}

const NODES: &[NodeSpec] = &[
    NodeSpec { name: "cp-1", role: "control-plane", cpu: 8000, mem: 32768 },
    NodeSpec { name: "worker-1", role: "worker", cpu: 16000, mem: 65536 },
    NodeSpec { name: "worker-2", role: "worker", cpu: 16000, mem: 65536 },
    NodeSpec { name: "worker-3", role: "worker", cpu: 8000, mem: 32768 },
];

const NAMESPACES: &[&str] = &[
    "argocd", "default", "ingress-nginx", "kube-system", "monitoring", "payments", "platform",
    "storefront",
];

fn meta(rng: &mut Rng, name: &str, namespace: Option<&str>, ago: i64, labels: Value) -> Value {
    match namespace {
        Some(ns) => json!({
            "name": name,
            "namespace": ns,
            "uid": rng.uid(),
            "creationTimestamp": ts(ago),
            "labels": labels,
            "resourceVersion": rng.range(10000, 900000).to_string(),
        }),
        None => json!({
            "name": name,
            "uid": rng.uid(),
            "creationTimestamp": ts(ago),
            "labels": labels,
            "resourceVersion": rng.range(10000, 900000).to_string(),
        }),
    }
}

fn push(store: &Store, kind: &'static str, value: Value) {
    if let Some(r) = Resource::parse(kind, value) {
        store.upsert(r);
    }
}

/// An image one or more releases behind `image`, so a simulated Deployment has
/// believable history: `gateway:1.8.2` → `gateway:1.8.1`. A tag that does not
/// end in a number falls back to a `-prev` suffix rather than inventing one.
fn earlier_image(image: &str, steps: u32) -> String {
    let Some((repository, tag)) = image.rsplit_once(':') else {
        return format!("{image}-prev");
    };
    let mut parts: Vec<String> = tag.split('.').map(str::to_string).collect();
    if let Some(last) = parts.last_mut() {
        if let Ok(number) = last.parse::<i64>() {
            if number > steps as i64 {
                *last = (number - steps as i64).to_string();
                return format!("{repository}:{}", parts.join("."));
            }
        }
    }
    format!("{repository}:{tag}-prev")
}

fn seed(store: &Store, rng: &mut Rng) {
    for ns in NAMESPACES {
        let created = rng.range(2_000_000, 9_000_000) as i64;
        push(
            store,
            "Namespace",
            json!({
                "apiVersion": "v1",
                "kind": "Namespace",
                "metadata": meta(rng, ns, None, created, json!({"kubernetes.io/metadata.name": ns})),
                "spec": {"finalizers": ["kubernetes"]},
                "status": {"phase": "Active"},
            }),
        );
    }

    for node in NODES {
        let used_cpu = rng.range(node.cpu as u64 / 8, node.cpu as u64 / 2) as i64;
        let used_mem = rng.range(node.mem as u64 / 5, node.mem as u64 / 2) as i64;
        let mut labels = serde_json::Map::new();
        labels.insert(
            format!("node-role.kubernetes.io/{}", node.role),
            Value::String(String::new()),
        );
        labels.insert("kubernetes.io/hostname".into(), Value::String(node.name.into()));
        let created = rng.range(3_000_000, 9_000_000) as i64;
        push(
            store,
            "Node",
            json!({
                "apiVersion": "v1",
                "kind": "Node",
                "metadata": meta(rng, node.name, None, created, Value::Object(labels)),
                "spec": {
                    "podCIDR": format!("10.244.{}.0/24", rng.range(0, 200)),
                    "providerID": format!("cairn://{}", node.name),
                    "taints": if node.role == "control-plane" {
                        json!([{"key": "node-role.kubernetes.io/control-plane", "effect": "NoSchedule"}])
                    } else {
                        json!([])
                    },
                },
                "status": {
                    "capacity": {
                        "cpu": format!("{}", node.cpu / 1000),
                        "memory": format!("{}Ki", node.mem * 1024),
                        "pods": "110",
                        "ephemeral-storage": "100Gi",
                        "cpu_millis": node.cpu,
                        "memory_mib": node.mem,
                    },
                    "allocatable": {
                        "cpu": format!("{}", (node.cpu - 500) / 1000),
                        "memory": format!("{}Ki", (node.mem - 1024) * 1024),
                        "pods": "110",
                        "ephemeral-storage": "98Gi",
                        "cpu_millis": node.cpu - 500,
                        "memory_mib": node.mem - 1024,
                    },
                    "conditions": [
                        {"type": "Ready", "status": "True", "reason": "KubeletReady", "lastTransitionTime": ts(rng.range(100, 90000) as i64)},
                        {"type": "MemoryPressure", "status": "False"},
                        {"type": "DiskPressure", "status": "False"},
                        {"type": "PIDPressure", "status": "False"},
                    ],
                    "nodeInfo": {
                        "kubeletVersion": "v1.31.2",
                        "osImage": "Ubuntu 24.04.1 LTS",
                        "operatingSystem": "linux",
                        "kernelVersion": "6.8.0-45-generic",
                        "containerRuntimeVersion": "containerd://1.7.22",
                        "architecture": "amd64",
                    },
                    "addresses": [
                        {"type": "InternalIP", "address": format!("10.0.1.{}", rng.range(10, 60))},
                        {"type": "Hostname", "address": node.name},
                    ],
                },
                "metrics": {
                    "cpu_millis": used_cpu,
                    "memory_mib": used_mem,
                    "network_rx_bps": rng.range(200_000, 8_000_000) as i64,
                    "network_tx_bps": rng.range(100_000, 3_000_000) as i64,
                },
            }),
        );
    }

    for app in APPS {
        let rs_suffix = suffix(rng, 9);
        let rs_name = format!("{}-{}", app.name, rs_suffix);
        let created = rng.range(40_000, 2_600_000) as i64;
        let selector = json!({"app": app.name});
        let template_labels = json!({"app": app.name, "version": app.image.rsplit(':').next().unwrap_or("latest")});

        // The pods and the current ReplicaSet must share one UID: the garbage
        // collector's ownerReferences link is the only relation workload logs
        // and the relationship map can trust, even in the simulator.
        let rs_uid = rng.uid();
        let mut pod_statuses: Vec<String> = Vec::new();
        for i in 0..app.replicas {
            let healthy = rng.chance(88);
            let status = if healthy {
                "Running"
            } else if rng.chance(50) {
                "Pending"
            } else {
                "CrashLoopBackOff"
            };
            pod_statuses.push(status.to_string());

            let pod_name = format!("{}-{}-{}", app.name, rs_suffix, suffix(rng, 5));
            let node = NODES[rng.range(1, NODES.len() as u64) as usize].name;
            let restarts = if status == "CrashLoopBackOff" { rng.range(3, 40) } else { rng.range(0, 3) };
            let cpu = rng.range(15, 900) as i64;
            let mem = rng.range(64, 1800) as i64;
            let container_state = match status {
                "Running" => json!({"running": {"startedAt": ts(rng.range(600, 90000) as i64)}}),
                "Pending" => json!({"waiting": {"reason": "ContainerCreating"}}),
                _ => json!({"waiting": {"reason": "CrashLoopBackOff", "message": "back-off 5m0s restarting failed container"}}),
            };
            let ready = status == "Running";
            let last_state = if status == "CrashLoopBackOff" {
                json!({"terminated": {"reason": "Error", "exitCode": 1}})
            } else {
                Value::Null
            };
            let app_cpu = (cpu * 82 / 100).max(1);
            let sidecar_cpu = (cpu - app_cpu).max(1);
            let app_mem = (mem * 86 / 100).max(1);
            let sidecar_mem = (mem - app_mem).max(1);
            let mut container_metrics = serde_json::Map::new();
            container_metrics.insert(
                app.name.to_string(),
                json!({"cpu_millis": app_cpu, "memory_mib": app_mem}),
            );
            container_metrics.insert(
                "log-shipper".to_string(),
                json!({"cpu_millis": sidecar_cpu, "memory_mib": sidecar_mem}),
            );
            push(
                store,
                "Pod",
                json!({
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "metadata": {
                        "name": pod_name,
                        "namespace": app.namespace,
                        "uid": rng.uid(),
                        "creationTimestamp": ts(created + i as i64 * 37),
                        "labels": template_labels.clone(),
                        "ownerReferences": [{
                            "apiVersion": "apps/v1",
                            "kind": "ReplicaSet",
                            "name": rs_name,
                            "uid": rs_uid.clone(),
                            "controller": true,
                        }],
                        "resourceVersion": rng.range(10000, 900000).to_string(),
                    },
                    "spec": {
                        "nodeName": if status == "Pending" { Value::Null } else { Value::String(node.into()) },
                        "serviceAccountName": "default",
                        "containers": [{
                            "name": app.name,
                            "image": app.image,
                            "ports": [{"containerPort": app.port, "protocol": "TCP"}],
                            "resources": {
                                "requests": {"cpu": format!("{}m", 100 + cpu / 4), "memory": format!("{}Mi", 128 + mem / 4)},
                                "limits": {"cpu": "1000m", "memory": "2Gi"},
                            },
                            "env": [
                                {"name": "LOG_LEVEL", "value": "info"},
                                {"name": "POD_NAMESPACE", "valueFrom": {"fieldRef": {"fieldPath": "metadata.namespace"}}},
                            ],
                            "readinessProbe": {"httpGet": {"path": "/healthz", "port": app.port}, "periodSeconds": 10},
                        }, {
                            "name": "log-shipper",
                            "image": "fluent/fluent-bit:3.1",
                            "imagePullPolicy": "IfNotPresent",
                            "ports": [{"containerPort": 2020, "protocol": "TCP"}],
                            "resources": {
                                "requests": {"cpu": "50m", "memory": "64Mi"},
                                "limits": {"cpu": "200m", "memory": "256Mi"},
                            },
                            "volumeMounts": [{"name": "varlog", "mountPath": "/var/log", "readOnly": true}],
                        }],
                        "volumes": [{"name": "varlog", "hostPath": {"path": "/var/log"}}],
                        "restartPolicy": "Always",
                        "dnsPolicy": "ClusterFirst",
                    },
                    "status": {
                        "phase": if status == "Running" { "Running" } else if status == "Pending" { "Pending" } else { "Running" },
                        "podIP": format!("10.244.{}.{}", rng.range(0, 200), rng.range(2, 250)),
                        "hostIP": format!("10.0.1.{}", rng.range(10, 60)),
                        "startTime": ts(created),
                        "conditions": [{"type": "Ready", "status": if ready { "True" } else { "False" }}],
                        "containerStatuses": [{
                            "name": app.name,
                            "image": app.image,
                            "ready": ready,
                            "restartCount": restarts,
                            "state": container_state,
                            "lastState": last_state.clone(),
                            "started": ready,
                            "containerID": format!("containerd://{}", rng.uid()),
                        }, {
                            "name": "log-shipper",
                            "image": "fluent/fluent-bit:3.1",
                            "ready": ready,
                            "restartCount": 0,
                            "state": container_state.clone(),
                            "lastState": last_state.clone(),
                            "started": ready,
                            "containerID": format!("containerd://{}", rng.uid()),
                        }],
                    },
                    "metrics": {
                        "cpu_millis": cpu,
                        "memory_mib": mem,
                        "network_rx_bps": rng.range(4_000, 2_400_000) as i64,
                        "network_tx_bps": rng.range(2_000, 900_000) as i64,
                        "containers": container_metrics,
                    },
                }),
            );
        }

        // The Deployment exists before its ReplicaSets here, because history is
        // linked by owner reference and a rollback can only find it that way.
        let ready = pod_statuses.iter().filter(|s| *s == "Running").count();
        let deployment_uid = rng.uid();
        let mut deployment = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": meta(rng, app.name, Some(app.namespace), created, json!({"app": app.name})),
            "spec": {
                "replicas": app.replicas,
                "selector": {"matchLabels": selector},
                "strategy": {"type": "RollingUpdate", "rollingUpdate": {"maxSurge": "25%", "maxUnavailable": "25%"}},
                "template": {
                    "metadata": {"labels": template_labels},
                    "spec": {"containers": [{"name": app.name, "image": app.image, "ports": [{"containerPort": app.port}]}]},
                },
            },
            "status": {
                "observedGeneration": rng.range(1, 9),
                "replicas": app.replicas,
                "updatedReplicas": app.replicas,
                "readyReplicas": ready,
                "availableReplicas": ready,
                "conditions": [{
                    "type": "Available",
                    "status": if ready as u32 >= app.replicas { "True" } else { "False" },
                    "reason": "MinimumReplicasAvailable",
                }],
            },
        });
        deployment["metadata"]["uid"] = json!(deployment_uid);
        // Revision 3 is live. The controller keeps the two before it as scaled
        // to zero ReplicaSets, which is exactly the history `rollout undo` reads.
        deployment["metadata"]["annotations"] = json!({
            "deployment.kubernetes.io/revision": "3",
        });

        for revision in [1, 2] {
            push(
                store,
                "ReplicaSet",
                json!({
                    "apiVersion": "apps/v1",
                    "kind": "ReplicaSet",
                    "metadata": {
                        "name": format!("{}-{}", app.name, suffix(rng, 9)),
                        "namespace": app.namespace,
                        "uid": rng.uid(),
                        "creationTimestamp": ts(created + (3 - revision) * 86_400),
                        "labels": {"app": app.name},
                        "annotations": {
                            "deployment.kubernetes.io/revision": revision.to_string(),
                        },
                        "ownerReferences": [{
                            "apiVersion": "apps/v1",
                            "kind": "Deployment",
                            "name": app.name,
                            "uid": deployment_uid,
                            "controller": true,
                            "blockOwnerDeletion": true,
                        }],
                        "resourceVersion": rng.range(10000, 900000).to_string(),
                    },
                    "spec": {
                        "replicas": 0,
                        "selector": {"matchLabels": selector},
                        "template": {
                            "metadata": {"labels": {"app": app.name}},
                            "spec": {"containers": [{
                                "name": app.name,
                                "image": earlier_image(app.image, (3 - revision) as u32),
                                "ports": [{"containerPort": app.port}],
                            }]},
                        },
                    },
                    "status": {"replicas": 0, "readyReplicas": 0, "availableReplicas": 0},
                }),
            );
        }

        push(
            store,
            "ReplicaSet",
            json!({
                "apiVersion": "apps/v1",
                "kind": "ReplicaSet",
                "metadata": {
                    "name": rs_name,
                    "namespace": app.namespace,
                    "uid": rs_uid.clone(),
                    "creationTimestamp": ts(created),
                    "labels": {"app": app.name},
                    "annotations": {"deployment.kubernetes.io/revision": "3"},
                    "ownerReferences": [{
                        "apiVersion": "apps/v1",
                        "kind": "Deployment",
                        "name": app.name,
                        "uid": deployment_uid,
                        "controller": true,
                        "blockOwnerDeletion": true,
                    }],
                    "resourceVersion": rng.range(10000, 900000).to_string(),
                },
                "spec": {
                    "replicas": app.replicas,
                    "selector": {"matchLabels": selector},
                    "template": {"spec": {"containers": [{"name": app.name, "image": app.image}]}},
                },
                "status": {
                    "replicas": app.replicas,
                    "readyReplicas": pod_statuses.iter().filter(|s| *s == "Running").count(),
                    "availableReplicas": pod_statuses.iter().filter(|s| *s == "Running").count(),
                },
            }),
        );

        push(store, "Deployment", deployment);

        if rng.chance(70) {
            push(
                store,
                "Service",
                json!({
                    "apiVersion": "v1",
                    "kind": "Service",
                    "metadata": meta(rng, app.name, Some(app.namespace), created, json!({"app": app.name})),
                    "spec": {
                        "type": "ClusterIP",
                        "clusterIP": format!("10.96.{}.{}", rng.range(0, 255), rng.range(2, 250)),
                        "ports": [{"name": "http", "port": app.port, "targetPort": app.port, "protocol": "TCP"}],
                        "selector": selector,
                    },
                    "status": {"loadBalancer": {}},
                }),
            );
        }

        if rng.chance(45) {
            let config_name = format!("{}-config", app.name);
            push(
                store,
                "ConfigMap",
                json!({
                    "apiVersion": "v1",
                    "kind": "ConfigMap",
                    "metadata": meta(rng, &config_name, Some(app.namespace), created, json!({"app": app.name})),
                    "data": {
                        "config.yaml": format!("log_level: info\nport: {}\nmetrics: enabled\ntracing:\n  endpoint: http://tempo.monitoring:4317\n", app.port),
                        "LOG_FORMAT": "json",
                    },
                }),
            );
        }
    }

    // Stateful workloads
    for (name, ns, image, port) in [
        ("postgres", "payments", "postgres:16.4", 5432),
        ("redis", "storefront", "redis:7.4-alpine", 6379),
    ] {
        let created = rng.range(900_000, 3_000_000) as i64;
        push(
            store,
            "StatefulSet",
            json!({
                "apiVersion": "apps/v1",
                "kind": "StatefulSet",
                "metadata": meta(rng, name, Some(ns), created, json!({"app": name})),
                "spec": {
                    "replicas": 3,
                    "serviceName": name,
                    "selector": {"matchLabels": {"app": name}},
                    "template": {
                        "metadata": {"labels": {"app": name}},
                        "spec": {"containers": [{"name": name, "image": image, "ports": [{"containerPort": port}]}]},
                    },
                    "volumeClaimTemplates": [{
                        "metadata": {"name": "data"},
                        "spec": {"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": "20Gi"}}},
                    }],
                },
                "status": {"replicas": 3, "readyReplicas": 3, "availableReplicas": 3, "currentRevision": format!("{name}-7d9f8b6c4")},
            }),
        );
        push(
            store,
            "Service",
            json!({
                "apiVersion": "v1",
                "kind": "Service",
                "metadata": meta(rng, name, Some(ns), created, json!({"app": name})),
                "spec": {
                    "type": "ClusterIP",
                    "clusterIP": "None",
                    "clusterIPs": ["None"],
                    "ports": [{"port": port, "targetPort": port}],
                    "selector": {"app": name},
                },
            }),
        );
    }

    for (name, ns, image) in [
        ("node-exporter", "monitoring", "prom/node-exporter:v1.8.2"),
        ("kube-proxy", "kube-system", "registry.k8s.io/kube-proxy:v1.31.2"),
    ] {
        let created = rng.range(2_000_000, 4_000_000) as i64;
        push(
            store,
            "DaemonSet",
            json!({
                "apiVersion": "apps/v1",
                "kind": "DaemonSet",
                "metadata": meta(rng, name, Some(ns), created, json!({"app": name})),
                "spec": {
                    "selector": {"matchLabels": {"app": name}},
                    "template": {"spec": {"containers": [{"name": name, "image": image}]}},
                },
                "status": {"desiredNumberScheduled": 4, "currentNumberScheduled": 4, "numberReady": 4},
            }),
        );
    }

    // Ingress
    push(
        store,
        "Ingress",
        json!({
            "apiVersion": "networking.k8s.io/v1",
            "kind": "Ingress",
            "metadata": meta(rng, "storefront", Some("storefront"), 640_000, json!({"app": "web"})),
            "spec": {
                "ingressClassName": "nginx",
                "tls": [{"hosts": ["shop.example.com"], "secretName": "shop-tls"}],
                "rules": [{
                    "host": "shop.example.com",
                    "http": {"paths": [{"path": "/", "pathType": "Prefix", "backend": {"service": {"name": "web", "port": {"number": 3000}}}}]},
                }],
            },
            "status": {"loadBalancer": {"ingress": [{"ip": "203.0.113.24"}]}},
        }),
    );

    // Storage
    for (name, ns, size, class) in [
        ("prometheus-data", "monitoring", "100Gi", "fast-ssd"),
        ("grafana-data", "monitoring", "10Gi", "standard"),
        ("argocd-data", "argocd", "20Gi", "standard"),
    ] {
        let created = rng.range(500_000, 3_000_000) as i64;
        push(
            store,
            "PersistentVolumeClaim",
            json!({
                "apiVersion": "v1",
                "kind": "PersistentVolumeClaim",
                "metadata": meta(rng, name, Some(ns), created, json!({})),
                "spec": {"accessModes": ["ReadWriteOnce"], "storageClassName": class, "resources": {"requests": {"storage": size}}},
                "status": {"phase": "Bound", "capacity": {"storage": size}},
            }),
        );
    }

    // Access
    push(
        store,
        "ServiceAccount",
        json!({
            "apiVersion": "v1",
            "kind": "ServiceAccount",
            "metadata": meta(rng, "argocd-application-controller", Some("argocd"), 1_800_000, json!({})),
        }),
    );

    // Jobs & cron
    push(
        store,
        "Job",
        json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": meta(rng, "db-migrate-28471", Some("payments"), 240_000, json!({"app": "ledger"})),
            "spec": {"backoffLimit": 4, "completions": 1, "template": {"spec": {"containers": [{"name": "migrate", "image": "ghcr.io/cairn/ledger:3.1.7"}]}}},
            "status": {"succeeded": 1, "startTime": ts(240_000)},
        }),
    );
    push(
        store,
        "CronJob",
        json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": meta(rng, "nightly-backup", Some("payments"), 3_000_000, json!({})),
            "spec": {
                "schedule": "0 2 * * *",
                "suspend": false,
                "concurrencyPolicy": "Forbid",
                "successfulJobsHistoryLimit": 3,
                "failedJobsHistoryLimit": 1,
                "jobTemplate": {
                    "metadata": {"labels": {"app": "nightly-backup"}},
                    "spec": {
                        "backoffLimit": 2,
                        "template": {
                            "metadata": {"labels": {"app": "nightly-backup"}},
                            "spec": {
                                "restartPolicy": "OnFailure",
                                "containers": [{
                                    "name": "backup",
                                    "image": "ghcr.io/cairn/pg-backup:1.4.0",
                                    "args": ["--database", "ledger", "--to", "s3://cairn-backups"],
                                }],
                            },
                        },
                    },
                },
            },
            "status": {"lastScheduleTime": ts(28_000), "lastSuccessfulTime": ts(28_600), "active": []},
        }),
    );

    // HPA
    push(
        store,
        "HorizontalPodAutoscaler",
        json!({
            "apiVersion": "autoscaling/v2",
            "kind": "HorizontalPodAutoscaler",
            "metadata": meta(rng, "web", Some("storefront"), 600_000, json!({})),
            "spec": {"minReplicas": 3, "maxReplicas": 12, "scaleTargetRef": {"kind": "Deployment", "name": "web"}},
            "status": {"currentReplicas": 6, "desiredReplicas": 6},
        }),
    );

    seed_helm(store, rng);

    for _ in 0..16 {
        add_event(store, rng, false);
    }
}

fn add_event(store: &Store, rng: &mut Rng, recent: bool) {
    let pods = store.list("Pod", None);
    if pods.is_empty() {
        return;
    }
    let pod = &pods[rng.range(0, pods.len() as u64) as usize];
    let (reason, message, kind) = match rng.range(0, 8) {
        0 => ("BackOff", "Back-off restarting failed container", "Warning"),
        1 => ("Unhealthy", "Readiness probe failed: HTTP probe failed with statuscode: 503", "Warning"),
        2 => ("Pulled", "Successfully pulled image in 1.204s", "Normal"),
        3 => ("Created", "Created container app", "Normal"),
        4 => ("Started", "Started container app", "Normal"),
        5 => ("Killing", "Stopping container app", "Normal"),
        6 => ("FailedScheduling", "0/4 nodes are available: 4 Insufficient cpu.", "Warning"),
        _ => ("SuccessfulCreate", "Created pod: workload replica", "Normal"),
    };
    let ago = if recent { rng.range(1, 90) as i64 } else { rng.range(60, 86_000) as i64 };
    let event_name = format!("{}.{:x}", pod.name, rng.next());
    let event_namespace: String = pod.namespace.clone().unwrap_or_default();
    push(
        store,
        "Event",
        json!({
            "apiVersion": "v1",
            "kind": "Event",
            "metadata": meta(rng, &event_name, Some(event_namespace.as_str()), ago, json!({})),
            "type": kind,
            "reason": reason,
            "message": message,
            "involvedObject": {"kind": "Pod", "name": pod.name, "namespace": pod.namespace},
            "lastTimestamp": ts(ago),
            "count": rng.range(1, 12),
        }),
    );
}


/// The Secret Helm writes for one release revision: gzipped JSON, base64'd, in a
/// Secret of type `helm.sh/release.v1`.
fn helm_secret(
    rng: &mut Rng,
    name: &str,
    namespace: &str,
    chart: &str,
    chart_version: &str,
    app_version: &str,
    revision: i64,
    status: &str,
    ago: i64,
) -> Value {
    use std::io::Write;
    let release = json!({
        "name": name,
        "namespace": namespace,
        "version": revision,
        "info": {
            "status": status,
            "first_deployed": ts(ago + 86_400),
            "last_deployed": ts(ago),
            "description": match status {
                "deployed" => "Upgrade complete",
                "failed" => "Upgrade \"ledger\" failed: timed out waiting for the condition",
                _ => "Preparing upgrade",
            },
        },
        "chart": {
            "metadata": {
                "name": chart,
                "version": chart_version,
                "appVersion": app_version,
                "description": format!("{chart} chart"),
            }
        },
    });
    let raw = serde_json::to_vec(&release).unwrap_or_default();
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let _ = encoder.write_all(&raw);
    let gzipped = encoder.finish().unwrap_or_default();
    let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, gzipped);
    let secret_name = format!("sh.helm.release.v1.{name}.v{revision}");
    json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": secret_name,
            "namespace": namespace,
            "uid": rng.uid(),
            "creationTimestamp": ts(ago),
            "labels": {
                "owner": "helm",
                "name": name,
                "status": status,
                "version": revision.to_string(),
            },
        },
        "type": "helm.sh/release.v1",
        "data": {"release": encoded},
    })
}

fn seed_helm(store: &Store, rng: &mut Rng) {
    let releases: &[(&str, &str, &str, &str, &str, i64, &str, i64)] = &[
        ("ledger", "payments", "ledger", "1.4.2", "3.1.7", 7, "deployed", 260_000),
        ("ledger", "payments", "ledger", "1.4.1", "3.1.6", 6, "superseded", 900_000),
        ("web", "storefront", "storefront", "5.2.0", "5.2.0", 12, "deployed", 140_000),
        ("gateway", "platform", "gateway", "1.8.2", "1.8.2", 4, "deployed", 420_000),
        ("risk-engine", "payments", "risk", "1.2.3", "1.2.3", 2, "failed", 90_000),
        ("prometheus", "monitoring", "kube-prometheus-stack", "65.1.0", "v2.55.1", 3, "deployed", 1_200_000),
        ("search", "storefront", "search", "2.0.5", "2.0.5", 8, "pending-upgrade", 400),
    ];
    for (name, namespace, chart, chart_version, app_version, revision, status, ago) in releases {
        push(
            store,
            "Secret",
            helm_secret(
                rng,
                name,
                namespace,
                chart,
                chart_version,
                app_version,
                *revision,
                status,
                *ago,
            ),
        );
    }
    // A plain secret, so the Helm view has something to *not* show.
    push(
        store,
        "Secret",
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": meta(rng, "db-credentials", Some("payments"), 2_000_000, json!({"app": "ledger"})),
            "type": "Opaque",
            "data": {"username": "bGVkZ2Vy", "password": "aHVudGVyMg=="},
        }),
    );
}

fn tick(store: &Store, rng: &mut Rng) {
    let pods = store.list("Pod", None);
    for _ in 0..3 {
        if pods.is_empty() {
            break;
        }
        let pod = &pods[rng.range(0, pods.len() as u64) as usize];
        let mut value = pod.raw.as_ref().clone();
        let cpu = rng.range(20, 950) as i64;
        let mem = rng.range(80, 1900) as i64;
        let app_name = jstr(&value, "spec.containers.0.name")
            .unwrap_or("app")
            .to_string();
        let app_cpu = (cpu * 82 / 100).max(1);
        let sidecar_cpu = (cpu - app_cpu).max(1);
        let app_mem = (mem * 86 / 100).max(1);
        let sidecar_mem = (mem - app_mem).max(1);
        let mut container_metrics = serde_json::Map::new();
        container_metrics.insert(
            app_name,
            json!({"cpu_millis": app_cpu, "memory_mib": app_mem}),
        );
        container_metrics.insert(
            "log-shipper".to_string(),
            json!({"cpu_millis": sidecar_cpu, "memory_mib": sidecar_mem}),
        );
        if let Some(metrics) = value.get_mut("metrics") {
            *metrics = json!({
                "cpu_millis": cpu,
                "memory_mib": mem,
                "network_rx_bps": rng.range(4_000, 2_400_000) as i64,
                "network_tx_bps": rng.range(2_000, 900_000) as i64,
                "containers": container_metrics,
            });
        }
        // Occasionally a pod flips state, the way a real cluster does.
        if rng.chance(12) {
            let flip_back = matches!(pod.severity(), 2 | 1);
            if let Some(status) = value.get_mut("status") {
                let (phase, reason_ok) = if flip_back { ("Running", true) } else { ("Pending", false) };
                status["phase"] = json!(phase);
                if let Some(statuses) = status
                    .get_mut("containerStatuses")
                    .and_then(|value| value.as_array_mut())
                {
                    for cs in statuses {
                        cs["ready"] = json!(reason_ok);
                        if reason_ok {
                            cs["state"] = json!({"running": {"startedAt": ts(0)}});
                        } else {
                            cs["state"] = json!({"waiting": {"reason": "CrashLoopBackOff"}});
                        }
                    }
                }
            }
            if let Some(r) = Resource::parse("Pod", value.clone()) {
                store.upsert(r);
            }
            if rng.chance(40) {
                add_event(store, rng, true);
            }
        } else if let Some(r) = Resource::parse("Pod", value) {
            store.upsert(r);
        }
    }

    // Node metrics drift with the pods.
    for node in store.list("Node", None) {
        let mut value = node.raw.as_ref().clone();
        let capacity = crate::object::jint(&value, "status.capacity.cpu_millis").unwrap_or(16000);
        let mem_cap = crate::object::jint(&value, "status.capacity.memory_mib").unwrap_or(65536);
        let cpu = rng.range((capacity as u64) / 6, (capacity as u64) * 2 / 3) as i64;
        let mem = rng.range((mem_cap as u64) / 5, (mem_cap as u64) * 3 / 4) as i64;
        value["metrics"] = json!({
            "cpu_millis": cpu,
            "memory_mib": mem,
            "network_rx_bps": rng.range(200_000, 8_000_000) as i64,
            "network_tx_bps": rng.range(100_000, 3_000_000) as i64,
        });
        if let Some(r) = Resource::parse("Node", value) {
            store.upsert(r);
        }
    }

    if rng.chance(45) {
        add_event(store, rng, true);
    }
}

/// Start the demo cluster: seed synchronously (so the first frame has data), then
/// keep it moving on a background thread until the handle is dropped.
pub fn spawn() -> ClusterHandle {
    let store = Store::new();
    let mut rng = Rng::new(0x9e37_79b9_7f4a_7c15);
    seed(&store, &mut rng);

    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let thread_store = store.clone();

    let handle = ClusterHandle::new(ClusterInfo::demo(), store, {
        let stop = stop.clone();
        move || stop.store(true, Ordering::Relaxed)
    });

    // Seed one sample immediately so the overview has a curve on the first frame.
    push_sample(&handle, &thread_store);
    handle.record_store_metrics();

    let thread_handle = handle.clone();
    thread::Builder::new()
        .name("cairn-demo-cluster".into())
        .spawn(move || {
            let mut rng = Rng::new(0x2545_f491_4f6c_dd1d);
            while !flag.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(1200));
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                tick(&thread_store, &mut rng);
                push_sample(&thread_handle, &thread_store);
                thread_handle.record_store_metrics();
            }
        })
        .expect("spawn demo cluster thread");

    handle
}

/// Feed one cluster-wide usage sample to the sparklines.
fn push_sample(handle: &ClusterHandle, store: &Store) {
    let summary = store.summary();
    handle.push_metric(
        crate::cluster::MetricPoint {
            cpu: percent(summary.cpu_used, summary.cpu_capacity),
            mem: percent(summary.mem_used, summary.mem_capacity),
        },
        true,
    );
}

fn percent(used: i64, capacity: i64) -> f32 {
    if capacity <= 0 {
        0.0
    } else {
        (used as f32 / capacity as f32) * 100.0
    }
}

#[cfg(test)]
mod history_tests {
    use super::{Rng, Store, seed};

    #[test]
    fn the_demo_deployments_have_rollback_history() {
        let store = Store::new();
        let mut rng = Rng::new(0x9e37_79b9_7f4a_7c15);
        seed(&store, &mut rng);
        let deployment = store
            .get_by("Deployment", Some("platform"), "gateway")
            .expect("gateway deployment");
        assert_eq!(
            crate::rollout::revision_of(&deployment),
            Some(3),
            "the deployment must carry its revision"
        );
        let history = store.list("ReplicaSet", Some("platform"));
        let target = crate::rollout::previous_revision(&deployment, &history);
        assert!(target.is_some(), "replica sets seen: {}", history.len());
    }
}
