//! The components Cairn's own workbench is assembled from.

use std::sync::Arc;

use cairn_core::{Component, ConfigValue, Context, Key};

use crate::cluster::{ClusterHandle, ClusterInfo};
use crate::kubeconfig::{self, KubeContext};
use crate::live;
use crate::mock;
use crate::object::{KINDS, KindInfo, kind_info};
use crate::store::Store;

/// The coeffect every view depends on: the connection to a cluster.
pub const CLUSTER: Key = "cluster";
/// The set of resource kinds this cluster serves.
pub const CATALOG: Key = "catalog";

/// Where a cluster comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClusterSource {
    /// Nothing to connect to: the machine has no kubeconfig context and none
    /// was named. The component fails with a reason rather than standing up a
    /// simulated cluster, so a shipped build never shows imagined objects.
    None,
    /// The built-in simulated cluster.
    Demo,
    /// A context from the machine's kubeconfig.
    Kubeconfig {
        path: String,
        context: String,
        server: String,
        namespace: String,
    },
    /// A local cluster described by an explicit server URL.
    Url { server: String },
}

impl Default for ClusterSource {
    fn default() -> Self {
        Self::Demo
    }
}

impl ClusterSource {
    pub fn default_source() -> ClusterSource {
        ClusterSource::Demo
    }

    pub fn from_context(ctx: &KubeContext) -> ClusterSource {
        ClusterSource::Kubeconfig {
            path: ctx
                .file
                .as_ref()
                .map(|file| file.display().to_string())
                .unwrap_or_default(),
            context: ctx.name.clone(),
            server: ctx.server.clone(),
            namespace: ctx.namespace.clone(),
        }
    }

    pub fn label(&self) -> String {
        match self {
            ClusterSource::None => "no cluster".into(),
            ClusterSource::Demo => "cairn-demo".into(),
            ClusterSource::Kubeconfig { context, .. } => context.clone(),
            ClusterSource::Url { server } => server.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ClusterConfig {
    pub source: ClusterSource,
}

/// One entry of the resource catalog.
#[derive(Clone, Debug)]
pub struct CatalogEntry {
    pub kind: &'static str,
    pub api: &'static str,
    pub namespaced: bool,
    pub category: &'static str,
    pub summary: &'static str,
}

#[derive(Clone)]
pub struct Catalog {
    pub entries: Arc<Vec<CatalogEntry>>,
}

impl Catalog {
    pub fn all(&self) -> &[CatalogEntry] {
        &self.entries
    }

    pub fn get(&self, kind: &str) -> Option<&CatalogEntry> {
        self.entries.iter().find(|e| e.kind == kind)
    }

    pub fn by_category(&self) -> Vec<(&'static str, Vec<&CatalogEntry>)> {
        let mut out: Vec<(&'static str, Vec<&CatalogEntry>)> = Vec::new();
        for entry in self.entries.iter() {
            match out.iter_mut().find(|(category, _)| *category == entry.category) {
                Some((_, items)) => items.push(entry),
                None => out.push((entry.category, vec![entry])),
            }
        }
        out
    }
}

fn catalog_entries(store: &Store) -> Vec<CatalogEntry> {
    let mut entries: Vec<CatalogEntry> = KINDS
        .iter()
        .map(|info: &KindInfo| CatalogEntry {
            kind: info.kind,
            api: info.api,
            namespaced: info.namespaced,
            category: info.category.label(),
            summary: info.summary,
        })
        .collect();
    // Custom resources discovered from the API server join the catalog under
    // their own heading; the kind names were interned by the live client.
    for kind in crate::api::discovered_kinds() {
        if KINDS.iter().any(|info| info.kind == kind) {
            continue;
        }
        let api = crate::api::api_for(kind)
            .map(|resource| resource.prefix)
            .unwrap_or("apis/…");
        let namespaced = crate::api::api_for(kind)
            .map(|resource| resource.namespaced)
            .unwrap_or(true);
        entries.push(CatalogEntry {
            kind,
            api,
            namespaced,
            category: "Custom Resources",
            summary: "served by this cluster",
        });
    }

    // Resource kinds the cluster actually serves are ordered first; kinds with
    // no objects yet stay in the catalog, greyed by count.
    let present = store.kinds_present();
    entries.sort_by_key(|e| {
        (
            present.iter().position(|k| *k == e.kind).map(|p| p as i32).unwrap_or(1000),
            e.kind,
        )
    });
    entries
}

/// The cluster component: connects, and provides `cluster`.
pub fn cluster_component() -> Component {
    Component::builder("kube:cluster")
        .apply(|ctx: &Context, config: &ConfigValue| {
            let source = config
                .with::<ClusterConfig, _>(|c| c.source.clone())
                .unwrap_or_default();
            let handle = match &source {
                // Honest failure, not a fallback: with no context there is
                // nothing to list, and inventing objects would make every pane
                // below lie about a cluster that does not exist.
                ClusterSource::None => {
                    return Err("no Kubernetes cluster configured: add a kubeconfig context, \
                         or pick the simulated cluster from the title bar"
                        .into());
                }
                ClusterSource::Demo => {
                    let handle = mock::spawn();
                    handle.mark_connected(handle.store().list_all().len());
                    handle
                }
                ClusterSource::Kubeconfig { context, namespace, .. } => {
                    let found = kubeconfig::discover()
                        .into_iter()
                        .find(|candidate| &candidate.name == context)
                        .ok_or_else(|| {
                            format!("context `{context}` is no longer in any kubeconfig")
                        })?;
                    let info = ClusterInfo {
                        id: format!("ctx-{context}"),
                        name: context.clone(),
                        server: found.server.clone(),
                        version: String::new(),
                        provider: "kubeconfig".into(),
                        user: found.user.clone(),
                        namespace: namespace.clone(),
                        kubeconfig: found
                            .file
                            .as_ref()
                            .map(|path| path.display().to_string()),
                    };
                    live::spawn(info, found)
                }
                ClusterSource::Url { server } => {
                    return Err(format!(
                        "`{server}` needs a kubeconfig context: certificate and identity come from it"
                    )
                    .into());
                }
            };
            let _ = ctx.set(CLUSTER, handle.clone());
            // The connection is an effect: unloading the component really does
            // shut the watch loop down. The handle is deliberately not kept —
            // a Disposer only *reverts* when used, and this one must live until
            // the context is disposed, which is exactly what dropping it does.
            let cleanup = handle.clone();
            let _ = ctx.effect(move |scope| {
                scope.on_dispose(move || cleanup.shutdown());
            });
            Ok(())
        })
        .build()
}

/// The catalog component: derives the served resource kinds from the cluster.
pub fn catalog_component() -> Component {
    Component::builder("kube:catalog")
        .inject([CLUSTER])
        .apply(|ctx: &Context, _config: &ConfigValue| {
            let cluster = ctx
                .resolve::<ClusterHandle>(CLUSTER)
                .map_err(|e| e.to_string())?;
            let catalog = Catalog {
                entries: Arc::new(catalog_entries(&cluster.store())),
            };
            let _ = ctx.set(CATALOG, catalog);
            Ok(())
        })
        .build()
}

/// Resolve the columns for a kind, falling back to generic ones for CRDs.
pub fn columns_for(kind: &str) -> &'static [crate::object::Column] {
    kind_info(kind)
        .map(|k| k.columns)
        .unwrap_or_else(|| crate::object::columns_for(kind))
}
