//! Prometheus as a metrics provider.
//!
//! `metrics-server` answers "right now, per object" from a one-minute window.
//! Prometheus answers the same question from whatever retention and recording
//! rules the cluster has, which is why a cluster with the Prometheus Operator
//! installed usually wants this source instead.
//!
//! The queries are deliberately standard cAdvisor ones rather than
//! kube-prometheus recording rules: `container_cpu_usage_seconds_total` and
//! `container_memory_working_set_bytes` exist wherever a kubelet exposes
//! cAdvisor metrics, and they need no recording rules to be enabled. Node usage
//! is summed from the pods on that node — an approximation, and the provider
//! says so in its `detail` line rather than presenting it as node-exporter data.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;

use crate::metrics::MetricSample;
use crate::store::Store;

/// Cores used per pod, in a form that multiplies cleanly to millicores.
pub const CPU_QUERY: &str =
    r#"sum by (namespace, pod) (rate(container_cpu_usage_seconds_total{container!="",container!="POD"}[5m]))"#;
/// Working set per pod, in bytes.
pub const MEMORY_QUERY: &str = r#"sum by (namespace, pod) (container_memory_working_set_bytes{container!="",container!="POD"})"#;

pub struct PrometheusClient {
    base: String,
    token: Option<String>,
    agent: ureq::Agent,
}

impl PrometheusClient {
    pub fn new(url: &str, token: Option<String>) -> Result<PrometheusClient, String> {
        let base = url.trim().trim_end_matches('/').to_string();
        if base.is_empty() {
            return Err("Prometheus: no endpoint configured".into());
        }
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            return Err(format!(
                "Prometheus endpoint must be an http(s) URL, not `{base}`"
            ));
        }
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(8))
            .timeout_read(Duration::from_secs(10))
            .user_agent("cairn/0.1 (+prometheus)")
            .build();
        Ok(PrometheusClient {
            base,
            token: token.filter(|token| !token.trim().is_empty()),
            agent,
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.base
    }

    /// One round: both queries, merged by `(namespace, pod)`.
    pub fn pod_samples(&self) -> Result<Vec<MetricSample>, String> {
        let cpu = self.query(CPU_QUERY)?;
        let memory = self.query(MEMORY_QUERY)?;
        Ok(merge_by_pod(&cpu, &memory))
    }

    fn query(&self, expression: &str) -> Result<Vec<VectorPoint>, String> {
        let url = format!("{}/api/v1/query", self.base);
        let mut request = self
            .agent
            .get(&url)
            .query("query", expression);
        if let Some(token) = &self.token {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        let response = request
            .call()
            .map_err(|error| format!("Prometheus query failed: {error}"))?;
        let text = response
            .into_string()
            .map_err(|error| format!("Prometheus answered unreadably: {error}"))?;
        let body: Value = serde_json::from_str(&text)
            .map_err(|error| format!("Prometheus answered with invalid JSON: {error}"))?;
        parse_vector(&body)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VectorPoint {
    pub namespace: String,
    pub pod: String,
    pub value: f64,
}

/// `{"status":"success","data":{"resultType":"vector","result":[…]}}`
pub fn parse_vector(body: &Value) -> Result<Vec<VectorPoint>, String> {
    if body.get("status").and_then(|s| s.as_str()) != Some("success") {
        let message = body
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or("query rejected");
        return Err(format!("Prometheus: {message}"));
    }
    let result = body
        .get("data")
        .and_then(|data| data.get("result"))
        .and_then(|result| result.as_array())
        .ok_or_else(|| "Prometheus: response has no data.result".to_string())?;

    let mut points = Vec::new();
    for item in result {
        let labels = item.get("metric");
        let namespace = labels
            .and_then(|metric| metric.get("namespace"))
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let pod = labels
            .and_then(|metric| metric.get("pod"))
            .and_then(|value| value.as_str())
            .unwrap_or("");
        if namespace.is_empty() || pod.is_empty() {
            continue;
        }
        let Some(value) = item
            .get("value")
            .and_then(|value| value.get(1))
            .and_then(|value| value.as_str())
            .and_then(|value| value.parse::<f64>().ok())
        else {
            continue;
        };
        points.push(VectorPoint {
            namespace: namespace.to_string(),
            pod: pod.to_string(),
            value,
        });
    }
    Ok(points)
}

/// Join the CPU and memory vectors. A pod that appears in only one query still
/// contributes that half rather than being dropped.
pub fn merge_by_pod(cpu: &[VectorPoint], memory: &[VectorPoint]) -> Vec<MetricSample> {
    let mut merged: BTreeMap<(String, String), (f64, f64)> = BTreeMap::new();
    for point in cpu {
        merged
            .entry((point.namespace.clone(), point.pod.clone()))
            .or_insert((0.0, 0.0))
            .0 = point.value;
    }
    for point in memory {
        merged
            .entry((point.namespace.clone(), point.pod.clone()))
            .or_insert((0.0, 0.0))
            .1 = point.value;
    }
    merged
        .into_iter()
        .map(|((namespace, pod), (cpu, memory))| MetricSample {
            kind: "Pod",
            namespace: Some(namespace),
            name: pod,
            // Prometheus reports cores and bytes; the store speaks millicores
            // and MiB, like the metrics-server parser does.
            cpu_millis: (cpu * 1000.0).round() as i64,
            memory_mib: (memory / (1024.0 * 1024.0)).round() as i64,
            containers: Vec::new(),
        })
        .collect()
}

/// Sum pod usage onto the node each pod runs on. `node_of` resolves a pod to a
/// node name; the store-backed wrapper is [`node_samples`].
pub fn node_samples_with(
    pods: &[MetricSample],
    node_of: impl Fn(&str, &str) -> Option<String>,
) -> Vec<MetricSample> {
    let mut nodes: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    for pod in pods {
        let Some(namespace) = pod.namespace.as_deref() else {
            continue;
        };
        let Some(node) = node_of(namespace, &pod.name) else {
            continue;
        };
        let entry = nodes.entry(node).or_insert((0, 0));
        entry.0 += pod.cpu_millis;
        entry.1 += pod.memory_mib;
    }
    nodes
        .into_iter()
        .map(|(name, (cpu, memory))| MetricSample {
            kind: "Node",
            namespace: None,
            name,
            cpu_millis: cpu,
            memory_mib: memory,
            containers: Vec::new(),
        })
        .collect()
}

/// The same aggregation, reading each pod's `spec.nodeName` from the store.
pub fn node_samples(store: &Store, pods: &[MetricSample]) -> Vec<MetricSample> {
    node_samples_with(pods, |namespace, pod| {
        store
            .get_by("Pod", Some(namespace), pod)
            .and_then(|resource| {
                resource
                    .raw
                    .get("spec")
                    .and_then(|spec| spec.get("nodeName"))
                    .and_then(|node| node.as_str())
                    .map(str::to_string)
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_vector_response_becomes_points() {
        let body = json!({
            "status": "success",
            "data": {
                "resultType": "vector",
                "result": [
                    {"metric": {"namespace": "payments", "pod": "ledger-0"}, "value": [1765000000, "0.125"]},
                    {"metric": {"namespace": "payments", "pod": "ledger-1"}, "value": [1765000000, "0.25"]}
                ]
            }
        });
        let points = parse_vector(&body).expect("points");
        assert_eq!(points.len(), 2);
        assert_eq!(points[0].pod, "ledger-0");
        assert!((points[0].value - 0.125).abs() < f64::EPSILON);
    }

    #[test]
    fn an_error_response_is_an_error_not_an_empty_result() {
        let body = json!({"status": "error", "error": "parse error"});
        assert!(parse_vector(&body).is_err());
    }

    #[test]
    fn cpu_and_memory_merge_by_pod_in_store_units() {
        let cpu = vec![VectorPoint {
            namespace: "payments".into(),
            pod: "ledger-0".into(),
            value: 0.125,
        }];
        let memory = vec![VectorPoint {
            namespace: "payments".into(),
            pod: "ledger-0".into(),
            value: 128.0 * 1024.0 * 1024.0,
        }];
        let samples = merge_by_pod(&cpu, &memory);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].cpu_millis, 125);
        assert_eq!(samples[0].memory_mib, 128);
    }

    #[test]
    fn node_usage_is_summed_from_the_pods_on_it() {
        let pods = vec![
            MetricSample {
                kind: "Pod",
                namespace: Some("payments".into()),
                name: "ledger-0".into(),
                cpu_millis: 100,
                memory_mib: 256,
                containers: Vec::new(),
            },
            MetricSample {
                kind: "Pod",
                namespace: Some("payments".into()),
                name: "ledger-1".into(),
                cpu_millis: 50,
                memory_mib: 128,
                containers: Vec::new(),
            },
        ];
        let nodes = node_samples_with(&pods, |_, pod| {
            if pod.starts_with("ledger") {
                Some("worker-1".to_string())
            } else {
                None
            }
        });
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, "worker-1");
        assert_eq!(nodes[0].cpu_millis, 150);
        assert_eq!(nodes[0].memory_mib, 384);
    }
}
