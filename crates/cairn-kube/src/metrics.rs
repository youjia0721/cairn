//! Usage numbers, from the metrics API that metrics-server serves.
//!
//! Kubernetes does not put CPU and memory usage on the objects themselves; a
//! separate aggregated API (`metrics.k8s.io`) answers with short-lived samples.
//! Cairn reads it and folds the numbers back onto the objects it already has, so
//! the tables, the node bars and the overview read the same fields whether the
//! numbers came from here or from the simulator.
//!
//! Quantities follow Kubernetes' own grammar: `123456789n` nanocores, `150m`
//! millicores, `2` whole cores; memory in `Ki`/`Mi`/`Gi`, or plain bytes.

/// One container's usage inside a pod sample.
#[derive(Clone, Debug, PartialEq)]
pub struct ContainerMetric {
    pub name: String,
    pub cpu_millis: i64,
    pub memory_mib: i64,
}

/// One object's usage.
#[derive(Clone, Debug, PartialEq)]
pub struct MetricSample {
    /// `Node` or `Pod`.
    pub kind: &'static str,
    pub namespace: Option<String>,
    pub name: String,
    pub cpu_millis: i64,
    pub memory_mib: i64,
    /// Network rates in bytes per second. `None` when the provider has no
    /// network series (metrics-server does not expose one).
    pub rx_bps: Option<i64>,
    pub tx_bps: Option<i64>,
    /// Empty for nodes; one entry per container for pods.
    pub containers: Vec<ContainerMetric>,
}

/// `150m` → 150, `123456789n` → 123, `2` → 2000.
pub fn parse_cpu_millis(quantity: &str) -> Option<i64> {
    let quantity = quantity.trim();
    if quantity.is_empty() {
        return None;
    }
    let (number, suffix) = split_suffix(quantity);
    let value: f64 = number.parse().ok()?;
    Some(match suffix {
        "n" => (value / 1_000_000.0).round() as i64,
        "u" => (value / 1_000.0).round() as i64,
        "m" => value.round() as i64,
        "" => (value * 1000.0).round() as i64,
        "k" => (value * 1000.0 * 1000.0).round() as i64,
        _ => return None,
    })
}

/// `512Mi` → 512, `1Gi` → 1024, `131072Ki` → 128, `1073741824` → 1024.
pub fn parse_memory_mib(quantity: &str) -> Option<i64> {
    let quantity = quantity.trim();
    if quantity.is_empty() {
        return None;
    }
    let (number, suffix) = split_suffix(quantity);
    let value: f64 = number.parse().ok()?;
    let bytes = match suffix {
        "Ki" => value * 1024.0,
        "Mi" => value * 1024.0 * 1024.0,
        "Gi" => value * 1024.0 * 1024.0 * 1024.0,
        "Ti" => value * 1024.0f64.powi(4),
        "K" | "k" => value * 1000.0,
        "M" => value * 1_000_000.0,
        "G" => value * 1_000_000_000.0,
        "" => value,
        _ => return None,
    };
    Some((bytes / (1024.0 * 1024.0)).round() as i64)
}

fn split_suffix(quantity: &str) -> (&str, &str) {
    let split = quantity
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+' || c == 'e'))
        .unwrap_or(quantity.len());
    (&quantity[..split], &quantity[split..])
}

/// Parse a `NodeMetricsList`.
pub fn node_samples(document: &serde_json::Value) -> Vec<MetricSample> {
    let Some(items) = document.get("items").and_then(|items| items.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let name = item.get("metadata")?.get("name")?.as_str()?.to_string();
            let usage = item.get("usage")?;
            Some(MetricSample {
                kind: "Node",
                namespace: None,
                name,
                cpu_millis: usage
                    .get("cpu")
                    .and_then(|cpu| cpu.as_str())
                    .and_then(parse_cpu_millis)
                    .unwrap_or(0),
                memory_mib: usage
                    .get("memory")
                    .and_then(|mem| mem.as_str())
                    .and_then(parse_memory_mib)
                    .unwrap_or(0),
                rx_bps: None,
                tx_bps: None,
                containers: Vec::new(),
            })
        })
        .collect()
}

/// Parse a `PodMetricsList`. The pod total is kept for the list/overview, and
/// the per-container samples are kept for the pod drawer's container panels.
pub fn pod_samples(document: &serde_json::Value) -> Vec<MetricSample> {
    let Some(items) = document.get("items").and_then(|items| items.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let metadata = item.get("metadata")?;
            let name = metadata.get("name")?.as_str()?.to_string();
            let namespace = metadata
                .get("namespace")
                .and_then(|ns| ns.as_str())
                .map(|ns| ns.to_string());
            let containers = item
                .get("containers")
                .and_then(|c| c.as_array())
                .cloned()
                .unwrap_or_default();
            let mut cpu_millis = 0;
            let mut memory_mib = 0;
            let mut samples = Vec::new();
            for container in &containers {
                let Some(name) = container.get("name").and_then(|name| name.as_str()) else {
                    continue;
                };
                let Some(usage) = container.get("usage") else {
                    continue;
                };
                let container_cpu = usage
                    .get("cpu")
                    .and_then(|cpu| cpu.as_str())
                    .and_then(parse_cpu_millis)
                    .unwrap_or(0);
                let container_mem = usage
                    .get("memory")
                    .and_then(|mem| mem.as_str())
                    .and_then(parse_memory_mib)
                    .unwrap_or(0);
                cpu_millis += container_cpu;
                memory_mib += container_mem;
                samples.push(ContainerMetric {
                    name: name.to_string(),
                    cpu_millis: container_cpu,
                    memory_mib: container_mem,
                });
            }
            Some(MetricSample {
                kind: "Pod",
                namespace,
                name,
                cpu_millis,
                memory_mib,
                rx_bps: None,
                tx_bps: None,
                containers: samples,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_quantities_follow_the_kubernetes_grammar() {
        assert_eq!(parse_cpu_millis("150m"), Some(150));
        assert_eq!(parse_cpu_millis("2"), Some(2000));
        assert_eq!(parse_cpu_millis("123456789n"), Some(123));
        assert_eq!(parse_cpu_millis("0"), Some(0));
        assert_eq!(parse_cpu_millis("bogus"), None);
    }

    #[test]
    fn memory_quantities_follow_the_kubernetes_grammar() {
        assert_eq!(parse_memory_mib("512Mi"), Some(512));
        assert_eq!(parse_memory_mib("1Gi"), Some(1024));
        assert_eq!(parse_memory_mib("131072Ki"), Some(128));
        assert_eq!(parse_memory_mib("1073741824"), Some(1024));
        assert_eq!(parse_memory_mib("bogus"), None);
    }

    #[test]
    fn a_node_metrics_list_becomes_samples() {
        let document = serde_json::json!({
            "kind": "NodeMetricsList",
            "items": [{
                "metadata": {"name": "worker-1"},
                "timestamp": "2026-11-28T02:00:00Z",
                "window": "20s",
                "usage": {"cpu": "1234m", "memory": "8192Mi"}
            }]
        });
        let samples = node_samples(&document);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].name, "worker-1");
        assert_eq!(samples[0].cpu_millis, 1234);
        assert_eq!(samples[0].memory_mib, 8192);
        assert_eq!(samples[0].namespace, None);
    }

    #[test]
    fn pod_containers_are_summed() {
        let document = serde_json::json!({
            "kind": "PodMetricsList",
            "items": [{
                "metadata": {"name": "ledger-7c9f", "namespace": "payments"},
                "containers": [
                    {"name": "app", "usage": {"cpu": "125m", "memory": "256Mi"}},
                    {"name": "sidecar", "usage": {"cpu": "75m", "memory": "64Mi"}}
                ]
            }]
        });
        let samples = pod_samples(&document);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].namespace.as_deref(), Some("payments"));
        assert_eq!(samples[0].cpu_millis, 200);
        assert_eq!(samples[0].memory_mib, 320);
        assert_eq!(samples[0].containers.len(), 2);
        assert_eq!(samples[0].containers[0].name, "app");
        assert_eq!(samples[0].containers[0].cpu_millis, 125);
        assert_eq!(samples[0].containers[1].name, "sidecar");
        assert_eq!(samples[0].containers[1].memory_mib, 64);
    }
}

/// The name a provider publishes itself under, so a component provides it and
/// consumers can ask which source the numbers came from.
pub const PROVIDER_KEY: &str = "cairn.metrics/provider@1";

/// What one provider is, in the terms a person reading the UI needs.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderInfo {
    /// `metrics-server`, `Prometheus`, or a third party.
    pub name: String,
    /// The endpoint it reads, when it has one.
    pub endpoint: Option<String>,
    /// One line of scope: what this provider covers and what it does not.
    pub detail: String,
}

/// The value the provider component publishes as a coeffect. It describes
/// *identity*, not freshness; freshness lives on the cluster handle so the UI
/// can repaint without the component writing to the context every poll.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderBinding {
    pub name: String,
    pub endpoint: Option<String>,
}

/// The live state shared between a provider component and the views.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderState {
    pub provider: Option<ProviderInfo>,
    pub available: bool,
    /// The last failure, kept so a provider that never answered can say why.
    pub error: Option<String>,
}
