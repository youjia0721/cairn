//! Application state: the core context, the declarative configuration, the panes.
//!
//! This is where the paper meets the product. The cluster and the catalog are
//! fibers of the root context; every open pane is a fiber too, with `cluster` and
//! `catalog` declared as coeffects. Closing a pane retires its fiber, which
//! withdraws everything the pane installed. Disabling the cluster component
//! deactivates every pane at once, and re-enabling it brings them back — with no
//! restart, because nothing was ever torn down at the process level.
//!
//! Third-party components join the same configuration tree: `configured_entries`
//! appends the host's schema-ified cluster snapshot and every discovered
//! extension. Enabling or disabling one only flips that entry's `disabled` flag,
//! so `Loader::render` keeps every unrelated fiber where it is.

use std::sync::{Arc, OnceLock};

use cairn_core::loader::{Entry, Loader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cairn_core::{Component, ConfigValue, Context, Fiber, Runtime};
use cairn_ext::ExtensionSet;
use cairn_kube::cluster::ClusterHandle;
use cairn_kube::component::{ClusterConfig, ClusterSource};
use cairn_kube::object::Summary;
use cairn_kube::{catalog_component, cluster_component};
use gpui_kit::{AnyView, App};

/// What a pane shows.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum TabKind {
    Overview,
    Catalog,
    Resources {
        kind: &'static str,
        namespace: Option<String>,
    },
    Logs {
        namespace: String,
        pod: String,
        container: Option<String>,
    },
    Terminal {
        namespace: String,
        pod: String,
    },
    /// Create one object from a YAML manifest (LIVE: POST, DEMO: store).
    Create,
    /// Local port forwards managed as fibers with a rollback effect.
    PortForwards,
    Events,
    Helm,
    Composition,
    Extensions,
    /// A panel contributed by an installed extension. The renderer is a host
    /// capability (`cairn.chat` today); the extension only declares it.
    ExtensionPanel {
        extension: String,
        panel: String,
        title: String,
        renderer: String,
    },
    Settings,
}

impl TabKind {
    /// Panes are identified by what they show, so opening the same thing twice
    /// focuses the existing pane instead of duplicating it.
    pub fn key(&self) -> String {
        match self {
            TabKind::Overview => "overview".into(),
            TabKind::Catalog => "catalog".into(),
            TabKind::Resources { kind, namespace } => {
                format!("res:{kind}:{}", namespace.clone().unwrap_or_default())
            }
            TabKind::Logs { namespace, pod, .. } => format!("logs:{namespace}:{pod}"),
            TabKind::Terminal { namespace, pod } => format!("term:{namespace}:{pod}"),
            TabKind::Create => "create".into(),
            TabKind::PortForwards => "port-forwards".into(),
            TabKind::Events => "events".into(),
            TabKind::Helm => "helm".into(),
            TabKind::Composition => "composition".into(),
            TabKind::Extensions => "extensions".into(),
            TabKind::ExtensionPanel {
                extension, panel, ..
            } => format!("extpanel:{extension}:{panel}"),
            TabKind::Settings => "settings".into(),
        }
    }

    /// Parse a pane spec such as `Pod`, `Pod:payments`, `logs:ns/pod`,
    /// `composition`, `catalog`, `settings`.
    pub fn parse(spec: &str) -> Option<TabKind> {
        let spec = spec.trim();
        match spec.to_ascii_lowercase().as_str() {
            "overview" | "cluster" => return Some(TabKind::Overview),
            "catalog" => return Some(TabKind::Catalog),
            "composition" => return Some(TabKind::Composition),
            "extensions" | "ext" => return Some(TabKind::Extensions),
            "ai" | "assistant" => {
                return Some(TabKind::ExtensionPanel {
                    extension: "cairn.ai.assistant".into(),
                    panel: "assistant".into(),
                    title: "AI Assistant".into(),
                    renderer: "cairn.chat".into(),
                });
            }
            "settings" => return Some(TabKind::Settings),
            "events" => return Some(TabKind::Events),
            "helm" => return Some(TabKind::Helm),
            "create" | "new" | "new resource" => return Some(TabKind::Create),
            "port-forward" | "portforwards" | "forwards" => {
                return Some(TabKind::PortForwards)
            }
            _ => {}
        }
        // `panel:<extension>/<panel-id>` opens a declarative extension panel
        // directly. Deep links and screenshot scripts need a way to name a
        // panel without going through the navigator, and the manifest remains
        // the only place the title and the view key are defined.
        if let Some(rest) = spec.strip_prefix("panel:") {
            let (extension, panel) = rest.split_once('/')?;
            return Some(TabKind::ExtensionPanel {
                extension: extension.to_string(),
                panel: panel.to_string(),
                title: panel.to_string(),
                renderer: cairn_ext::VIEW_RENDERER.to_string(),
            });
        }
        if let Some(rest) = spec.strip_prefix("logs:") {
            let (namespace, pod) = rest.split_once('/')?;
            return Some(TabKind::Logs {
                namespace: namespace.to_string(),
                pod: pod.to_string(),
                container: None,
            });
        }
        if let Some(rest) = spec.strip_prefix("term:") {
            let (namespace, pod) = rest.split_once('/')?;
            return Some(TabKind::Terminal {
                namespace: namespace.to_string(),
                pod: pod.to_string(),
            });
        }
        let (kind, namespace) = match spec.split_once(':') {
            Some((k, ns)) => (k, Some(ns.to_string())),
            None => (spec, None),
        };
        let canonical = crate::state::canonical_kind(kind)?;
        Some(TabKind::Resources {
            kind: canonical,
            namespace,
        })
    }

    pub fn title(&self) -> String {
        match self {
            TabKind::Overview => "Cluster".into(),
            TabKind::Catalog => "Catalog".into(),
            TabKind::Resources { kind, .. } => plural(kind),
            TabKind::Logs { pod, .. } => format!("Logs · {pod}"),
            TabKind::Terminal { pod, .. } => format!("Terminal · {}", short_pod(pod)),
            TabKind::Create => "Create resource".into(),
            TabKind::PortForwards => "Port forwards".into(),
            TabKind::Events => "Events".into(),
            TabKind::Helm => "Helm".into(),
            TabKind::Composition => "Composition".into(),
            TabKind::Extensions => "Extensions".into(),
            TabKind::ExtensionPanel { title, .. } => title.clone(),
            TabKind::Settings => "Settings".into(),
        }
    }
}

/// Map a kind name as typed by a human ("pods", "deploy", "svc") to the
/// canonical kind the store uses.
pub fn canonical_kind(input: &str) -> Option<&'static str> {
    let lower = input.trim().to_ascii_lowercase();
    let table: &[(&[&str], &'static str)] = &[
        (&["pod", "pods", "po"], "Pod"),
        (&["deployment", "deployments", "deploy"], "Deployment"),
        (&["statefulset", "statefulsets", "sts"], "StatefulSet"),
        (&["daemonset", "daemonsets", "ds"], "DaemonSet"),
        (&["replicaset", "replicasets", "rs"], "ReplicaSet"),
        (&["job", "jobs"], "Job"),
        (&["cronjob", "cronjobs", "cj"], "CronJob"),
        (&["service", "services", "svc"], "Service"),
        (&["ingress", "ingresses", "ing"], "Ingress"),
        (&["endpointslice", "endpointslices"], "EndpointSlice"),
        (&["configmap", "configmaps", "cm"], "ConfigMap"),
        (&["secret", "secrets"], "Secret"),
        (&["node", "nodes", "no"], "Node"),
        (&["namespace", "namespaces", "ns"], "Namespace"),
        (&["event", "events", "ev"], "Event"),
        (&["persistentvolumeclaim", "pvc", "pvcs"], "PersistentVolumeClaim"),
        (&["persistentvolume", "pv", "pvs"], "PersistentVolume"),
        (&["storageclass", "sc"], "StorageClass"),
        (&["serviceaccount", "sa"], "ServiceAccount"),
        (&["role", "roles"], "Role"),
        (&["clusterrole", "clusterroles"], "ClusterRole"),
        (&["rolebinding", "rolebindings"], "RoleBinding"),
        (&["horizontalpodautoscaler", "hpa"], "HorizontalPodAutoscaler"),
    ];
    table
        .iter()
        .find(|(aliases, _)| aliases.contains(&lower.as_str()))
        .map(|(_, kind)| *kind)
        .or_else(|| {
            cairn_kube::KINDS
                .iter()
                .find(|info| info.kind.eq_ignore_ascii_case(input.trim()))
                .map(|info| info.kind)
        })
}

/// Pod names carry two generated suffixes; the tab strip only needs the part a
/// human recognises.
fn short_pod(pod: &str) -> String {
    let mut parts = pod.split('-');
    match (parts.next(), parts.next()) {
        (Some(name), Some(_)) if pod.len() > 24 => format!("{name}-…"),
        _ => pod.to_string(),
    }
}

pub fn plural(kind: &str) -> String {
    match kind {
        "Pod" => "Pods".into(),
        "Deployment" => "Deployments".into(),
        "StatefulSet" => "Stateful Sets".into(),
        "DaemonSet" => "Daemon Sets".into(),
        "ReplicaSet" => "Replica Sets".into(),
        "Service" => "Services".into(),
        "Ingress" => "Ingresses".into(),
        "ConfigMap" => "Config Maps".into(),
        "Secret" => "Secrets".into(),
        "PersistentVolumeClaim" => "Persistent Volume Claims".into(),
        "PersistentVolume" => "Persistent Volumes".into(),
        "StorageClass" => "Storage Classes".into(),
        "ServiceAccount" => "Service Accounts".into(),
        "ClusterRole" => "Cluster Roles".into(),
        "RoleBinding" => "Role Bindings".into(),
        "Node" => "Nodes".into(),
        "Namespace" => "Namespaces".into(),
        "Event" => "Events".into(),
        "HorizontalPodAutoscaler" => "Horizontal Pod Autoscalers".into(),
        "CronJob" => "Cron Jobs".into(),
        other => format!("{other}s"),
    }
}

pub struct Tab {
    pub id: String,
    pub kind: TabKind,
    pub title: String,
    pub view: AnyView,
    /// The pane's fiber: retiring it is what "close" means.
    pub fiber: Option<Fiber>,
    pub pinned: bool,
}

pub struct Workspace {
    pub runtime: Arc<Runtime>,
    pub ctx: Context,
    pub loader: Loader,
    pub entries: Vec<Entry>,
    pub tabs: Vec<Tab>,
    pub active: Option<String>,
    pub cluster_source: ClusterSource,
    /// Set when the user disables the cluster component from the inspector.
    pub cluster_disabled: bool,
    pub namespace: Option<String>,
    pub notifications: Vec<Notification>,
    /// Discovered third-party components and their enabled flags.
    pub extensions: ExtensionSet,
}

#[derive(Clone)]
pub struct Notification {
    pub title: String,
    pub body: String,
    pub level: u8,
}

impl Workspace {
    /// Build the workbench around one cluster source. Startup decides which
    /// (see `Cairn::new`): a kubeconfig context when there is one, otherwise
    /// `ClusterSource::None` — a normal build never opens on a simulator.
    pub fn new(source: ClusterSource) -> Workspace {
        let runtime = Runtime::new();
        let ctx = Context::root(runtime.clone());
        let (factories, _) = cairn_ext::default_factories();
        // The AI assistant is a first-party component: it ships a real manifest
        // and is reconciled like any extension, but its code is compiled in
        // (P1). `load_default_with` lets the manifest on disk be validated while
        // the host's component is the one that actually loads.
        let extensions =
            ExtensionSet::load_default_with(&factories, cairn_ai::builtin_specs());
        let entries = configured_entries(&source, &extensions, crate::prefs::prometheus_url());
        let mut loader = Loader::new(ctx.clone());
        loader.render(&entries);

        let mut notifications = Vec::new();
        for error in &extensions.report.errors {
            eprintln!("cairn: extension: {error}");
            notifications.push(Notification {
                title: "Extension".into(),
                body: error.clone(),
                level: 2,
            });
        }

        Workspace {
            runtime,
            ctx,
            loader,
            entries,
            tabs: Vec::new(),
            active: None,
            cluster_source: source,
            cluster_disabled: false,
            namespace: None,
            notifications,
            extensions,
        }
    }

    pub fn cluster(&self) -> Option<ClusterHandle> {
        self.ctx
            .get::<ClusterHandle>("cluster")
            .map(|handle| (*handle).clone())
    }

    /// The error the cluster component failed with, if it failed.
    pub fn cluster_failure(&self) -> Option<String> {
        match self.loader.fiber("cluster").map(|fiber| fiber.state()) {
            Some(cairn_core::State::Failed(error)) => Some(error),
            _ => None,
        }
    }

    /// What to say when there is no cluster data. Two different situations
    /// look alike from the outside and must not share one sentence: nothing is
    /// configured at all, or a configured context has not produced data yet.
    pub fn disconnected_message(&self) -> (String, String) {
        match &self.cluster_source {
            ClusterSource::None => (
                "No cluster connected".to_string(),
                "Cairn uses your kubeconfig's current context. Point it at a cluster with \
                 `kubectl config use-context`, or pick one — including the simulated \
                 cluster — from the menu in the title bar."
                    .to_string(),
            ),
            source => {
                let status = self.connection_status().unwrap_or_default();
                if status.is_connecting() {
                    // A handle exists and the first pass is in flight: this is
                    // not a failure, and showing an error here would teach the
                    // operator to ignore the real one.
                    return (
                        format!("Connecting to {}", source.label()),
                        "The first request is on its way; the window stays responsive while it \
                         is answered."
                            .to_string(),
                    );
                }
                (
                    format!("Cannot reach {}", source.label()),
                    status
                        .error
                        .or_else(|| self.cluster_failure())
                        .unwrap_or_else(|| "the connection failed, and no reason was reported".into()),
                )
            }
        }
    }

    /// What the connection is doing: connected, syncing, or broken.
    pub fn connection_status(&self) -> Option<cairn_kube::ConnectionStatus> {
        self.cluster().map(|handle| handle.status())
    }

    pub fn summary(&self) -> Option<Summary> {
        self.cluster().map(|c| c.store().summary())
    }

    /// The AI session binding, if the assistant component is loaded.
    pub fn ai(&self) -> Option<cairn_ai::AiHandle> {
        self.ctx
            .get::<cairn_ai::AiHandle>(cairn_ai::handle_key())
            .map(|handle| (*handle).clone())
    }

    /// Panels declared by installed extensions, host renderers resolved later.
    pub fn panels(&self) -> Vec<cairn_ext::PanelEntry> {
        self.extensions.panels()
    }

    pub fn store_version(&self) -> u64 {
        self.cluster().map(|c| c.version()).unwrap_or(0)
    }

    pub fn has_tab(&self, key: &str) -> Option<usize> {
        self.tabs.iter().position(|t| t.kind.key() == key)
    }

    pub fn active_tab(&self) -> Option<&Tab> {
        let active = self.active.as_ref()?;
        self.tabs.iter().find(|t| &t.id == active)
    }

    /// Switch the cluster component's configuration through the loader. Only
    /// the cluster entry's `config` changes; its fingerprint change rebuilds
    /// that one fiber and its dependents react, while every extension is kept.
    pub fn set_cluster_source(&mut self, source: ClusterSource) {
        self.cluster_source = source.clone();
        self.cluster_disabled = false;
        if let Some(entry) = self.entries.iter_mut().find(|e| e.id == "cluster") {
            entry.config = ConfigValue::new(ClusterConfig {
                source: source.clone(),
            });
            entry.disabled = false;
        }
        self.loader.render(&self.entries);
        self.runtime.refresh_all();
    }

    /// Turn the cluster component off and on again — the inspector's demo of
    /// reactive coeffects, and a real administrative control.
    pub fn set_cluster_enabled(&mut self, enabled: bool) {
        self.cluster_disabled = !enabled;
        if let Some(entry) = self.entries.iter_mut().find(|e| e.id == "cluster") {
            entry.disabled = !enabled;
        }
        self.loader.render(&self.entries);
        self.runtime.refresh_all();
    }

    /// Enable or disable one third-party component. Flipping the flag in place
    /// keeps component identities stable, so the loader retires/rebuilds only
    /// that fiber and notifies only its dependents.
    pub fn set_extension_enabled(&mut self, name: &str, enabled: bool) -> bool {
        let id = format!("ext/{name}");
        if !self.extensions.set_enabled(name, enabled) {
            return false;
        }
        let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) else {
            return false;
        };
        entry.disabled = !enabled;
        self.loader.render(&self.entries);
        self.runtime.refresh_all();
        true
    }

    pub fn notify(&mut self, title: impl Into<String>, body: impl Into<String>, level: u8) {
        self.notifications.push(Notification {
            title: title.into(),
            body: body.into(),
            level,
        });
    }

    /// Tear a session down when it is closed. Panes are retired first, then the
    /// loader is rendered against an empty configuration (which unloads the
    /// cluster, catalog and every extension through their own inverses), and
    /// only then is the root context disposed. Nothing is left watching or
    /// polling a cluster nobody is looking at.
    pub fn shutdown(&mut self) {
        for tab in self.tabs.drain(..) {
            if let Some(fiber) = tab.fiber {
                fiber.retire();
            }
        }
        self.loader.render(&[]);
        self.ctx.dispose();
    }
}

pub fn base_entries(source: &ClusterSource, prometheus_url: Option<String>) -> Vec<Entry> {
    let url = prometheus_url.unwrap_or_default();
    let mut prometheus = Entry::new(
        "prometheus",
        prometheus_component(),
        ConfigValue::new(PrometheusConfig {
            url: url.clone(),
            token: std::env::var("CAIRN_PROMETHEUS_TOKEN").ok(),
        }),
    );
    // An empty endpoint means "no external provider": the component exists in
    // the configuration (so the inspector can show it) but is not loaded.
    prometheus.disabled = url.trim().is_empty();
    vec![
        Entry::new(
            "cluster",
            cluster_component(),
            ConfigValue::new(ClusterConfig {
                source: source.clone(),
            }),
        ),
        Entry::new("catalog", catalog_component(), ()),
        prometheus,
    ]
}

#[derive(Clone, Debug)]
pub struct PrometheusConfig {
    pub url: String,
    pub token: Option<String>,
}

static PROMETHEUS: OnceLock<Component> = OnceLock::new();

/// The first external metrics provider: an ordinary component that injects the
/// cluster and publishes the same numbers the built-in source does.
fn prometheus_component() -> Component {
    PROMETHEUS
        .get_or_init(|| {
            Component::builder("cairn.prometheus/metrics@1")
                .inject(["cluster"])
                .apply(|ctx, config| {
                    let Some(cfg) = config.with::<PrometheusConfig, _>(Clone::clone) else {
                        return Err("prometheus: invalid component configuration".into());
                    };
                    if cfg.url.trim().is_empty() {
                        return Err("prometheus: no endpoint configured".into());
                    }
                    let client = cairn_kube::prometheus::PrometheusClient::new(
                        &cfg.url,
                        cfg.token.clone(),
                    )?;
                    let cluster = ctx
                        .resolve::<cairn_kube::ClusterHandle>("cluster")
                        .map_err(|error| error.to_string())?;
                    let info = cairn_kube::metrics::ProviderInfo {
                        name: "Prometheus".into(),
                        endpoint: Some(client.endpoint().to_string()),
                        detail: "pod usage · nodes summed from pods".into(),
                    };
                    // The component becomes the source: the cluster stops its own
                    // metrics-server poll so the two cannot overwrite each other.
                    let generation = cluster.claim_external_metrics();
                    cluster.set_metrics_provider(info.clone());
                    let _ = ctx.set(
                        cairn_kube::metrics::PROVIDER_KEY,
                        cairn_kube::metrics::ProviderBinding {
                            name: info.name.clone(),
                            endpoint: info.endpoint.clone(),
                        },
                    );

                    let stop = Arc::new(AtomicBool::new(false));
                    let thread_stop = stop.clone();
                    let handle = cluster.clone();
                    let spawned = std::thread::Builder::new()
                        .name("cairn-prometheus".into())
                        .spawn(move || {
                            let mut last_error: Option<String> = None;
                            // The first round can land before the cluster's first
                            // snapshot, when the store has no objects to match.
                            // Retry quickly until at least one sample applies,
                            // then settle into the normal interval.
                            let mut interval = Duration::from_secs(2);
                            loop {
                                match client.pod_samples() {
                                    Ok(pods) => {
                                        let nodes = cairn_kube::prometheus::node_samples(
                                            &handle.store(),
                                            &pods,
                                        );
                                        let mut samples = pods;
                                        samples.extend(nodes);
                                        let applied = handle.store().apply_metrics(&samples);
                                        handle.set_metrics_available(applied > 0);
                                        handle.set_metrics_error(None);
                                        if last_error.take().is_some() {
                                            crate::startup::note(
                                                "metrics provider: prometheus recovered",
                                            );
                                        }
                                        interval = if applied > 0 {
                                            Duration::from_secs(15)
                                        } else {
                                            Duration::from_secs(1)
                                        };
                                    }
                                    Err(error) => {
                                        handle.set_metrics_available(false);
                                        handle.set_metrics_error(Some(error.clone()));
                                        if last_error.as_deref() != Some(error.as_str()) {
                                            crate::startup::note(format!(
                                                "metrics provider: {error}"
                                            ));
                                            last_error = Some(error);
                                        }
                                        interval = Duration::from_secs(15);
                                    }
                                }
                                handle.record_usage_sample();
                                let steps =
                                    (interval.as_millis() / 150).max(1) as u32;
                                for _ in 0..steps {
                                    if thread_stop.load(Ordering::Relaxed) {
                                        return;
                                    }
                                    std::thread::sleep(Duration::from_millis(150));
                                }
                            }
                        });
                    let thread = match spawned {
                        Ok(thread) => thread,
                        Err(error) => {
                            cluster.release_external_metrics(generation);
                            return Err(format!("prometheus: cannot start the poll thread: {error}").into());
                        }
                    };

                    let cleanup_cluster = cluster.clone();
                    let _ = ctx.effect(move |scope| {
                        scope.on_dispose(move || {
                            stop.store(true, Ordering::Relaxed);
                            let _ = thread.join();
                            cleanup_cluster.release_external_metrics(generation);
                        });
                    });
                    Ok(())
                })
                .build()
        })
        .clone()
}

impl Workspace {
    /// Reconfigure the Prometheus provider in place. Only its entry changes, so
    /// the cluster and every extension keep their identity.
    pub fn set_prometheus_url(&mut self, url: Option<String>) {
        crate::prefs::set_prometheus_url(url.clone());
        let url = url.unwrap_or_default();
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == "prometheus") {
            entry.config = ConfigValue::new(PrometheusConfig {
                url: url.clone(),
                token: std::env::var("CAIRN_PROMETHEUS_TOKEN").ok(),
            });
            entry.disabled = url.trim().is_empty();
            self.loader.render(&self.entries);
            self.runtime.refresh_all();
        }
    }
}

static HOST_SNAPSHOT: OnceLock<Component> = OnceLock::new();

/// The host publishes its own capability through the *same* schema protocol a
/// third-party component uses. It is an ordinary component that injects
/// `cluster`; there is no privileged host API and no special extension point.
fn host_snapshot_component() -> Component {
    HOST_SNAPSHOT
        .get_or_init(|| {
            Component::builder("host:cluster-snapshot")
                .inject(["cluster"])
                .apply(|ctx, _| {
                    let cluster = ctx
                        .resolve::<ClusterHandle>("cluster")
                        .map_err(|e| e.to_string())?;
                    let objects = cluster.store().list_all().len();
                    let connected = cluster.status().connected;
                    let key = cairn_ext::intern_key(cairn_ext::HOST_SNAPSHOT_KEY);
                    let _ = ctx.set(
                        key,
                        cairn_ext::HostBinding::new(
                            key,
                            cairn_ext::HOST_SNAPSHOT_SCHEMA,
                            serde_json::json!({
                                "objects": objects,
                                "connected": connected,
                            }),
                            "cairn.host",
                        ),
                    );
                    Ok(())
                })
                .build()
        })
        .clone()
}

/// The full declarative configuration: built-in components, the host's
/// schema-ified snapshot, and every discovered extension.
pub fn configured_entries(
    source: &ClusterSource,
    extensions: &ExtensionSet,
    prometheus_url: Option<String>,
) -> Vec<Entry> {
    let mut entries = base_entries(source, prometheus_url);
    entries.push(Entry::new("host", host_snapshot_component(), ()));
    entries.extend(extensions.entries());
    entries
}

/// A pane of the workbench, as a component: it declares what it needs and
/// installs a marker binding, so the inspector can show it and the runtime can
/// deactivate it when the cluster goes away.
pub fn pane_component() -> cairn_core::Component {
    use cairn_core::Component;
    Component::builder("ui:pane")
        .inject(["cluster", "catalog"])
        .apply(|ctx, config| {
            let id = config
                .with::<PaneConfig, _>(|c| c.id.clone())
                .unwrap_or_default();
            // Each pane isolates the key, so panes never contend for one
            // binding: two panes are two independent realm symbols (§3.2.3).
            let _ = ctx.isolate("ui/pane").set("ui/pane", PaneMarker { id });
            Ok(())
        })
        .build()
}

#[derive(Clone, Debug)]
pub struct PaneConfig {
    pub id: String,
}

#[derive(Clone)]
pub struct PaneMarker {
    pub id: String,
}

/// Create the pane fiber for a tab. Called by the workbench after the view entity
/// exists.
pub fn mount_pane(workspace: &Workspace, id: &str) -> Option<Fiber> {
    if workspace.ctx.get::<ClusterHandle>("cluster").is_none() {
        // Still instantiate: the fiber waits at its L-Begin until the cluster is
        // provided, which is exactly the behaviour we want to demonstrate.
    }
    Some(workspace.ctx.use_component(
        pane_component(),
        ConfigValue::new(PaneConfig { id: id.to_string() }),
    ))
}

pub fn app_context(_cx: &mut App) {}
