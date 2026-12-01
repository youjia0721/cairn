//! The declarative layer (§5.2): a configuration tree that the loader realizes
//! as fibers and keeps in step with them.
//!
//! An entry records what a fiber needs and nothing else — identity, the
//! component to instantiate, its configuration, whether it is administratively
//! off — which is what makes it a faithful specification (Definition 81). The
//! loader translates changes to that specification into the least disruptive
//! fiber operation: a configuration change is handed to the component, a
//! disabled flag unloads, an identity change rebuilds.

use std::collections::BTreeMap;

use crate::component::{Component, ConfigValue};
use crate::context::Context;
use crate::fiber::{Fiber, State};

/// One node of a configuration tree.
#[derive(Clone)]
pub struct Entry {
    /// Stable identity, used as the reconciliation key.
    pub id: String,
    /// The component this entry instantiates.
    pub component: Component,
    /// The configuration bound into the component.
    pub config: ConfigValue,
    /// Whether the entry is administratively turned off.
    pub disabled: bool,
    /// Nested entries, mounted on this entry's fiber context.
    pub children: Vec<Entry>,
}

impl Entry {
    pub fn new(id: impl Into<String>, component: Component, config: impl Into<ConfigValue>) -> Entry {
        Entry {
            id: id.into(),
            component,
            config: config.into(),
            disabled: false,
            children: Vec::new(),
        }
    }

    pub fn disabled(mut self, disabled: bool) -> Entry {
        self.disabled = disabled;
        self
    }

    pub fn child(mut self, entry: Entry) -> Entry {
        self.children.push(entry);
        self
    }

    pub fn with_children(mut self, entries: impl IntoIterator<Item = Entry>) -> Entry {
        self.children.extend(entries);
        self
    }

    pub fn config(mut self, config: impl Into<ConfigValue>) -> Entry {
        self.config = config.into();
        self
    }
}

/// What a reconciliation did, for the UI and for tests.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub created: usize,
    pub rebuilt: usize,
    pub removed: usize,
    pub kept: usize,
    pub failed: Vec<(String, String)>,
}

impl Report {
    pub fn changed(&self) -> bool {
        self.created + self.rebuilt + self.removed > 0
    }
}

struct Mounted {
    fiber: Fiber,
    fingerprint: (usize, u64),
    /// Kept so a failed hot swap can be rolled back to the configuration that
    /// was running: the backup of Algorithm 10.
    entry: Entry,
}

/// Realizes a configuration tree as fibers.
pub struct Loader {
    ctx: Context,
    mounted: BTreeMap<String, Mounted>,
}

impl Loader {
    pub fn new(ctx: Context) -> Loader {
        Loader {
            ctx,
            mounted: BTreeMap::new(),
        }
    }

    /// A component that only groups children: its fiber contributes nothing, so
    /// it is a pure namespace in the tree.
    pub fn group_component() -> Component {
        Component::builder("group").apply(|_, _| Ok(())).build()
    }

    pub fn ctx(&self) -> &Context {
        &self.ctx
    }

    pub fn fiber(&self, path: &str) -> Option<Fiber> {
        self.mounted.get(path).map(|m| m.fiber.clone())
    }

    pub fn paths(&self) -> Vec<String> {
        self.mounted.keys().cloned().collect()
    }

    pub fn root_ctx(&self) -> Context {
        self.ctx.clone()
    }

    fn flatten<'a>(&self, entries: &'a [Entry], prefix: &str, out: &mut Vec<(String, &'a Entry)>) {
        for entry in entries {
            let path = if prefix.is_empty() {
                entry.id.clone()
            } else {
                format!("{prefix}/{}", entry.id)
            };
            out.push((path.clone(), entry));
            self.flatten(&entry.children, &path, out);
        }
    }

    /// Reconcile the mounted fibers against a desired configuration.
    pub fn render(&mut self, entries: &[Entry]) -> Report {
        let mut desired = Vec::new();
        self.flatten(entries, "", &mut desired);
        let mut report = Report::default();

        let desired_paths: Vec<String> = desired
            .iter()
            .filter(|(_, e)| !e.disabled)
            .map(|(p, _)| p.clone())
            .collect();

        // Remove, deepest first: children before parents, as O-Remove requires.
        let mut stale: Vec<String> = self
            .mounted
            .keys()
            .filter(|p| !desired_paths.iter().any(|d| d == *p))
            .cloned()
            .collect();
        stale.sort_by(|a, b| b.matches('/').count().cmp(&a.matches('/').count()));
        for path in stale {
            if let Some(mounted) = self.mounted.remove(&path) {
                mounted.fiber.retire();
                report.removed += 1;
            }
        }

        // Create or update, parents before children.
        for (path, entry) in &desired {
            if entry.disabled {
                continue;
            }
            let fingerprint = (component_identity(&entry.component), entry.config.fingerprint());
            match self.mounted.get(path) {
                Some(mounted) if mounted.fingerprint == fingerprint && !mounted.fiber.data().is_retired() => {
                    report.kept += 1;
                }
                Some(_) => {
                    if let Some(mounted) = self.mounted.remove(path) {
                        mounted.fiber.retire();
                    }
                    let fiber = self.instantiate(path, entry);
                    if let State::Failed(err) = fiber.state() {
                        report.failed.push((path.clone(), err));
                    }
                    self.mounted.insert(
                        path.clone(),
                        Mounted {
                            fiber,
                            fingerprint,
                            entry: Entry::clone(entry),
                        },
                    );
                    report.rebuilt += 1;
                }
                None => {
                    let fiber = self.instantiate(path, entry);
                    if let State::Failed(err) = fiber.state() {
                        report.failed.push((path.clone(), err));
                    }
                    self.mounted.insert(
                        path.clone(),
                        Mounted {
                            fiber,
                            fingerprint,
                            entry: Entry::clone(entry),
                        },
                    );
                    report.created += 1;
                }
            }
        }

        report
    }

    fn instantiate(&self, path: &str, entry: &Entry) -> Fiber {
        let parent_ctx = match path.rsplit_once('/') {
            Some((parent, _)) => self
                .mounted
                .get(parent)
                .map(|m| m.fiber.ctx())
                .unwrap_or_else(|| self.ctx.clone()),
            None => self.ctx.clone(),
        };
        let fiber = parent_ctx.use_with(entry.component.clone(), entry.config.clone());
        fiber.ctx().set_label(path.to_string());
        fiber
    }

    /// Mount a single entry under a parent context without going through the
    /// configured tree. Used for transient panes the user opens directly.
    pub fn mount_adhoc(&self, parent: &Context, component: Component, config: ConfigValue) -> Fiber {
        parent.use_with(component, config)
    }

    /// Hot module replacement for an in-process component: rebuild the entry and
    /// everything beneath it from the current definitions, transactionally.
    ///
    /// If the new instantiation fails, the previous configuration is restored and
    /// the failure is reported — the system never stays half-reloaded
    /// (Algorithm 10).
    pub fn hot_swap(&mut self, entries: &[Entry], path: &str) -> Result<(), String> {
        let mut flat = Vec::new();
        self.flatten(entries, "", &mut flat);
        let Some((_, entry)) = flat.into_iter().find(|(p, _)| p == path) else {
            return Err(format!("no entry at `{path}`"));
        };

        let previous = self.mounted.remove(path);
        if let Some(mounted) = &previous {
            mounted.fiber.retire();
        }
        let fiber = self.instantiate(path, entry);
        match fiber.state() {
            State::Failed(err) => {
                fiber.retire();
                // Restore the previous configuration: the system never stays
                // half-reloaded.
                if let Some(previous) = previous {
                    let restored = self.instantiate(path, &previous.entry);
                    if let State::Failed(again) = restored.state() {
                        // The old version cannot come back either; report both.
                        restored.retire();
                        return Err(format!("{err} (rollback failed: {again})"));
                    }
                    self.mounted.insert(
                        path.to_string(),
                        Mounted {
                            fiber: restored,
                            fingerprint: previous.fingerprint,
                            entry: previous.entry,
                        },
                    );
                }
                Err(err)
            }
            _ => {
                self.mounted.insert(
                    path.to_string(),
                    Mounted {
                        fiber,
                        fingerprint: (
                            component_identity(&entry.component),
                            entry.config.fingerprint(),
                        ),
                        entry: Entry::clone(entry),
                    },
                );
                Ok(())
            }
        }
    }

    /// Retire every mounted fiber, children first.
    pub fn unload_all(&mut self) {
        let mut paths: Vec<String> = self.mounted.keys().cloned().collect();
        paths.sort_by(|a, b| b.matches('/').count().cmp(&a.matches('/').count()));
        for path in paths {
            if let Some(mounted) = self.mounted.remove(&path) {
                mounted.fiber.retire();
            }
        }
    }
}

fn component_identity(component: &Component) -> usize {
    // Identity of the instantiation target: the effect function's address plus
    // the component name. Two entries naming the same function share it.
    component.identity()
}
