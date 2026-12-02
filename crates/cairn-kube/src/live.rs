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

/// Start a connection and return at once.
///
/// Everything expensive happens on the worker: resolving credentials (which can
/// mean running an `exec` plugin and waiting for a cloud token), discovery, and
/// the first full pass over every kind. Doing that on the caller's thread — as
/// this function used to — meant the window stopped painting for as long as the
/// API server took, and forever if the server never answered, because each
/// request carries its own 30 s read timeout. Progress and failure land on the
/// handle's status, which the status bar already renders.
pub fn spawn(info: ClusterInfo, context: KubeContext) -> ClusterHandle {
    let store = Store::new();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let handle = ClusterHandle::new(info, store.clone(), move || {
        stop.store(true, Ordering::Relaxed);
    });
    let thread_handle = handle.clone();
    let spawned = thread::Builder::new()
        .name("cairn-live-cluster".into())
        .spawn(move || connect(thread_handle, context, store, flag));
    if let Err(error) = spawned {
        handle.mark_failed(format!("cannot start the connection thread: {error}"), 0);
    }
    handle
}

fn connect(handle: ClusterHandle, context: KubeContext, store: Arc<Store>, stop: Arc<AtomicBool>) {
    let client = match KubeClient::from_context(&context) {
        Ok(client) => Arc::new(client),
        Err(error) => {
            // A local failure: no credential, a certificate that will not parse,
            // a plugin that refused. Retrying cannot change it, so the thread
            // ends here and the reason stays on the handle.
            handle.mark_failed(error.to_string(), 0);
            return;
        }
    };
    handle.attach_client(client.clone());
    if stop.load(Ordering::Relaxed) {
        return;
    }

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
    if stop.load(Ordering::Relaxed) {
        return;
    }

    let probe = client.version();
    let (synced, error) = sync_once(&client, &store);
    if stop.load(Ordering::Relaxed) {
        return;
    }
    if let Some(version) = probe {
        handle.set_version(version);
    }
    let metrics = sync_metrics(&client, &store);
    record_sample(&handle, &store, metrics.is_some());
    match &error {
        Some(error) if synced == 0 => {
            handle.mark_failed(format!("cannot reach {}: {error}", handle.info().server), 0);
        }
        Some(error) => handle.mark_failed(error.clone(), synced),
        None => handle.mark_connected(synced),
    }

    while !stop.load(Ordering::Relaxed) {
        thread::sleep(INTERVAL);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let (synced, error) = sync_once(&client, &store);
        let metrics = sync_metrics(&client, &store);
        record_sample(&handle, &store, metrics.is_some());
        match error {
            None => handle.mark_connected(synced),
            Some(error) => {
                handle.mark_failed(error, synced);
                // Back off a little longer when the cluster is unhappy.
                for _ in 0..(BACKOFF.as_secs() / INTERVAL.as_secs()) {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    thread::sleep(INTERVAL);
                }
            }
        }
    }
}
