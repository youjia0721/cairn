//! Keeping a live cluster in sync.
//!
//! One pass lists every kind the IDE can render and replaces the local snapshot
//! of that kind. A pass takes as long as the API server takes; between passes the
//! loop sleeps. Polling rather than watching is a deliberate simplification: a
//! list is a single request with an exact answer, and a stuck watch on a flaky
//! connection is a failure mode this client does not have to model yet.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use crate::api::{SYNC_KINDS, api_for};
use crate::client::KubeClient;
use crate::cluster::{ClusterHandle, ClusterInfo};
use crate::kubeconfig::KubeContext;
use crate::object::Resource;
use crate::store::Store;

/// How long to wait between full passes.
const INTERVAL: Duration = Duration::from_secs(3);
/// How long to wait when the cluster is unreachable.
const BACKOFF: Duration = Duration::from_secs(6);

/// One full pass over every kind. Returns the object count and the first error.
/// Exposed so tests can drive a pass without starting a thread.
pub fn sync_once(client: &KubeClient, store: &Store) -> (usize, Option<String>) {
    let mut total = 0;
    let mut first_error: Option<String> = None;
    let custom = crate::api::discovered_kinds();
    for kind in SYNC_KINDS.iter().copied().chain(custom.into_iter()) {
        match sync_kind(client, store, kind) {
            Ok(count) => total += count,
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error.to_string());
                }
            }
        }
    }
    (total, first_error)
}

fn sync_kind(client: &KubeClient, store: &Store, kind: &'static str) -> Result<usize, crate::client::ClientError> {
    let api = api_for(kind).ok_or_else(|| {
        crate::client::ClientError::Config(format!("no API path known for `{kind}`"))
    })?;
    let items = client.list(&api.path(None))?;
    let mut fresh = Vec::with_capacity(items.len());
    for item in items {
        if let Some(resource) = Resource::parse(kind, item) {
            fresh.push(resource);
        }
    }
    Ok(store.replace_kind(kind, fresh))
}

/// Fold one round of metrics-server samples onto the objects.
///
/// `None` means the metrics API is not installed (or not permitted): the UI uses
/// that to say "no metrics" instead of drawing a flat line.
fn sync_metrics(client: &KubeClient, store: &Store) -> Option<usize> {
    let nodes = client.get("/apis/metrics.k8s.io/v1beta1/nodes").ok()?;
    let pods = client.get("/apis/metrics.k8s.io/v1beta1/pods").ok()?;
    let mut samples = crate::metrics::node_samples(&nodes);
    samples.extend(crate::metrics::pod_samples(&pods));
    Some(store.apply_metrics(&samples))
}

/// Record a cluster-wide sample for the sparklines.
fn record_sample(handle: &ClusterHandle, store: &Store, available: bool) {
    let summary = store.summary();
    let percent = |used: i64, capacity: i64| {
        if capacity <= 0 {
            0.0
        } else {
            (used as f32 / capacity as f32) * 100.0
        }
    };
    handle.push_metric(
        crate::cluster::MetricPoint {
            cpu: percent(summary.cpu_used, summary.cpu_capacity),
            mem: percent(summary.mem_used, summary.mem_capacity),
        },
        available,
    );
}

/// Connect and start syncing. The returned handle stops the loop when it is
/// dropped, which is what unloading the cluster component does.
pub fn spawn(info: ClusterInfo, context: &KubeContext) -> Result<ClusterHandle, String> {
    let client = Arc::new(KubeClient::from_context(context).map_err(|e| e.to_string())?);

    // Ask the server what it serves before the first pass, so custom resources
    // are part of the very first sync instead of appearing a pass later.
    crate::api::clear_discovered();
    match crate::client::discover(&client) {
        Ok(discovered) => {
            for item in discovered {
                if crate::object::kind_info(&item.kind).is_some() {
                    continue; // a built-in kind, already has a static path
                }
                let kind = crate::object::intern(&item.kind);
                crate::api::register_discovered(
                    kind,
                    crate::api::ApiResource {
                        prefix: crate::object::intern(&item.prefix),
                        plural: crate::object::intern(&item.plural),
                        namespaced: item.namespaced,
                    },
                );
            }
        }
        Err(_) => {
            // Discovery needs cluster-wide read on /api and /apis; a user who
            // cannot read them still gets the built-in kinds.
        }
    }

    // A first pass runs before the handle is returned, so the first frame has
    // data instead of an empty table.
    let probe = client.version();
    let store = Store::new();
    let (synced, error) = sync_once(&client, &store);
    match (&probe, &error) {
        (_, Some(error)) if synced == 0 => {
            return Err(format!("cannot reach {}: {error}", info.server));
        }
        _ => {}
    }

    let mut info = info;
    if let Some(version) = probe {
        info.version = version;
    }

    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let thread_store = store.clone();

    let handle = ClusterHandle::new(info, store.clone(), move || {
        stop.store(true, Ordering::Relaxed);
    });

    handle.attach_client(client.clone());

    let metrics = sync_metrics(&client, &store);
    record_sample(&handle, &store, metrics.is_some());

    if let Some(error) = &error {
        handle.mark_failed(error.clone(), synced);
    } else {
        handle.mark_connected(synced);
    }

    let thread_handle = handle.clone();
    thread::Builder::new()
        .name("cairn-live-cluster".into())
        .spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                thread::sleep(INTERVAL);
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                let (synced, error) = sync_once(&client, &thread_store);
                let metrics = sync_metrics(&client, &thread_store);
                record_sample(&thread_handle, &thread_store, metrics.is_some());
                match error {
                    None => thread_handle.mark_connected(synced),
                    Some(error) => {
                        thread_handle.mark_failed(error, synced);
                        // Back off a little longer when the cluster is unhappy.
                        for _ in 0..(BACKOFF.as_secs() / INTERVAL.as_secs()) {
                            if flag.load(Ordering::Relaxed) {
                                return;
                            }
                            thread::sleep(INTERVAL);
                        }
                    }
                }
            }
        })
        .map_err(|e| format!("cannot start sync thread: {e}"))?;

    Ok(handle)
}
