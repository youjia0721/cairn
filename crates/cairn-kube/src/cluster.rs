//! The cluster handle every view depends on.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;

use crate::store::Store;

/// Identity and address of a cluster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterInfo {
    pub id: String,
    pub name: String,
    pub server: String,
    pub version: String,
    /// `demo` for the built-in simulated cluster, `kubeconfig` for a real one.
    pub provider: String,
    pub user: String,
    pub namespace: String,
}

impl ClusterInfo {
    pub fn demo() -> ClusterInfo {
        ClusterInfo {
            id: "cairn-demo".into(),
            name: "cairn-demo".into(),
            server: "https://demo.cairn.local:6443".into(),
            version: "v1.31.2".into(),
            provider: "demo".into(),
            user: "demo".into(),
            namespace: "default".into(),
        }
    }
}

/// What the connection is doing right now, for the status bar and the cluster
/// pill. A client that cannot reach its cluster should say so, not look empty.
#[derive(Clone, Debug, Default)]
pub struct ConnectionStatus {
    pub connected: bool,
    /// Objects the last full sync landed.
    pub synced: usize,
    /// The last error, kept until a sync succeeds again.
    pub error: Option<String>,
}

impl ConnectionStatus {
    /// A handle that exists but has neither connected nor failed is still
    /// connecting: the first pass runs off the UI thread, and saying
    /// "disconnected" during it would be a lie in the other direction.
    pub fn is_connecting(&self) -> bool {
        !self.connected && self.error.is_none()
    }
}

/// One sample of cluster-wide usage, in percent.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MetricPoint {
    pub cpu: f32,
    pub mem: f32,
}

/// A short rolling window of usage, for the sparklines on the overview.
#[derive(Clone, Debug, Default)]
pub struct MetricsHistory {
    pub points: Vec<MetricPoint>,
    /// False until the first real sample arrives; the UI says so instead of
    /// drawing a flat line that looks like an idle cluster.
    pub available: bool,
}

impl MetricsHistory {
    const CAPACITY: usize = 60;
}

pub struct HandleInner {
    /// Mutable only for the server version, which arrives from the first
    /// background probe rather than from the kubeconfig.
    pub info: Mutex<ClusterInfo>,
    pub store: Arc<Store>,
    status: Mutex<ConnectionStatus>,
    /// Bumped on every status change so the window can repaint when a
    /// connection succeeds or fails without any object having moved.
    status_rev: AtomicU64,
    /// Present for live clusters: the actions that write need a real endpoint.
    client: Mutex<Option<Arc<crate::client::KubeClient>>>,
    history: Mutex<MetricsHistory>,
    stop: Mutex<Option<Box<dyn FnOnce() + Send + Sync>>>,
}

impl Drop for HandleInner {
    fn drop(&mut self) {
        // Unloading the cluster component drops the last handle, which stops the
        // watch loop: temporal composability, at the level of a connection.
        if let Some(stop) = self.stop.lock().take() {
            stop();
        }
    }
}

/// The coeffect a cluster component provides. Views depend on this, never on the
/// transport: a demo cluster and a real one are interchangeable.
#[derive(Clone)]
pub struct ClusterHandle(Arc<HandleInner>);

impl ClusterHandle {
    pub fn new(info: ClusterInfo, store: Arc<Store>, stop: impl FnOnce() + Send + Sync + 'static) -> ClusterHandle {
        ClusterHandle(Arc::new(HandleInner {
            info: Mutex::new(info),
            store,
            status: Mutex::new(ConnectionStatus::default()),
            status_rev: AtomicU64::new(0),
            client: Mutex::new(None),
            history: Mutex::new(MetricsHistory::default()),
            stop: Mutex::new(Some(Box::new(stop))),
        }))
    }

    pub fn info(&self) -> ClusterInfo {
        self.0.info.lock().clone()
    }

    /// Fill in the server version once the first probe answered. Separate from
    /// `info` because it is the only field learned after the handle exists.
    pub fn set_version(&self, version: String) {
        self.0.info.lock().version = version;
        self.0.status_rev.fetch_add(1, Ordering::Relaxed);
    }

    pub fn store(&self) -> Arc<Store> {
        self.0.store.clone()
    }

    pub fn version(&self) -> u64 {
        self.0.store.version()
    }

    /// Give this handle a live client, which is what makes delete/scale/restart
    /// reach the API server instead of the local store.
    pub fn attach_client(&self, client: Arc<crate::client::KubeClient>) {
        *self.0.client.lock() = Some(client);
    }

    pub fn client(&self) -> Option<Arc<crate::client::KubeClient>> {
        self.0.client.lock().clone()
    }

    /// Record a usage sample for the sparklines.
    pub fn push_metric(&self, point: MetricPoint, available: bool) {
        let mut history = self.0.history.lock();
        history.available = available;
        history.points.push(point);
        if history.points.len() > MetricsHistory::CAPACITY {
            let excess = history.points.len() - MetricsHistory::CAPACITY;
            history.points.drain(0..excess);
        }
    }

    pub fn metrics_history(&self) -> MetricsHistory {
        self.0.history.lock().clone()
    }

    pub fn status(&self) -> ConnectionStatus {
        self.0.status.lock().clone()
    }

    /// Monotonic counter over status changes, cheap enough to poll at the
    /// window's 220 ms tick.
    pub fn status_rev(&self) -> u64 {
        self.0.status_rev.load(Ordering::Relaxed)
    }

    pub fn set_status(&self, status: ConnectionStatus) {
        *self.0.status.lock() = status;
        self.0.status_rev.fetch_add(1, Ordering::Relaxed);
    }

    /// Mark the connection as ready with `synced` objects.
    pub fn mark_connected(&self, synced: usize) {
        *self.0.status.lock() = ConnectionStatus {
            connected: true,
            synced,
            error: None,
        };
        self.0.status_rev.fetch_add(1, Ordering::Relaxed);
    }

    /// Mark the connection as broken, keeping the reason.
    pub fn mark_failed(&self, error: impl Into<String>, synced: usize) {
        *self.0.status.lock() = ConnectionStatus {
            connected: false,
            synced,
            error: Some(error.into()),
        };
        self.0.status_rev.fetch_add(1, Ordering::Relaxed);
    }

    pub fn shutdown(&self) {
        if let Some(stop) = self.0.stop.lock().take() {
            stop();
        }
    }
}
