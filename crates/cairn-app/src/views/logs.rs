//! The log pane.
//!
//! A real stream in a real cluster is a follow-watch on
//! `/api/v1/namespaces/{ns}/pods/{pod}/log`. Against the simulator the stream is
//! synthesised, but the pane — filters, levels, follow mode, virtualised rows —
//! is the pane that a live stream would feed.
use cairn_ui::theme::px;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use cairn_core::Context as CoreContext;
use cairn_kube::object::Resource;
use cairn_kube::store::Store;
use cairn_ui::theme::{FONT_MONO, palette};
use cairn_ui::widget::code::{LogLevel, LogLine, log_view};
use cairn_ui::widget::{badge, dot, icon, icon_button};
use gpui_kit::{
    AnyElement, App, ClipboardItem, Entity, FocusHandle, MouseButton, MouseDownEvent, Pixels,
    Point, Render, ScrollStrategy, SharedString, UniformListScrollHandle, WeakEntity, Window,
    div, point, prelude::*,
};
use gpui_kit::assets::IconName;

use crate::app::Cairn;
use crate::views::PaneSeed;

/// What a log pane is reading: one pod/container, or every pod of a
/// workload merged by timestamp.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogSource {
    pub namespace: String,
    pub pod: String,
    pub container: Option<String>,
    /// `Some((kind, name))` for a combined workload log.
    pub workload: Option<(String, String)>,
}

impl LogSource {
    pub fn pod(namespace: String, pod: String, container: Option<String>) -> LogSource {
        LogSource {
            namespace,
            pod,
            container,
            workload: None,
        }
    }

    pub fn workload(namespace: String, kind: &str, name: String) -> LogSource {
        LogSource {
            namespace,
            pod: name.clone(),
            container: None,
            workload: Some((kind.to_string(), name)),
        }
    }
}

/// One `pods/log` request: which pod, which container (None only when the
/// server can choose) and the label shown in front of its lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogTarget {
    pub pod: String,
    pub container: Option<String>,
    /// Empty for an unlabelled single-container pod stream.
    pub label: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScopeMenuKind {
    Pods,
    Containers,
}

#[derive(Clone, Debug)]
struct ScopeMenuState {
    kind: ScopeMenuKind,
    /// Window-space position of the click that opened the menu.
    position: Point<Pixels>,
}

pub struct LogsView {
    workbench: WeakEntity<Cairn>,
    #[allow(dead_code)]
    core: CoreContext,
    namespace: String,
    pod: String,
    /// Container choices: the pod's containers, or the union across a
    /// workload's pods.
    containers: Vec<String>,
    /// `None` selects every container; `Some(set)` limits the pane to the
    /// selected container names (each selected container is its own stream).
    container_filter: Option<BTreeSet<String>>,
    /// `(kind, name)` when this pane merges every pod of a workload.
    workload: Option<(String, String)>,
    /// Total pods behind the current combined view, for the header.
    workload_pods: usize,
    /// Pod names of the workload in snapshot order, for the pod picker.
    workload_pod_names: Vec<String>,
    /// `None` includes every pod; `Some(set)` limits the combined view to the
    /// selected pod names.
    pod_filter: Option<BTreeSet<String>>,
    /// Filter text typed into the open scope dropdowns.
    pod_menu_query: String,
    container_menu_query: String,
    pod_menu_filter: Entity<cairn_ui::widget::TextBox>,
    container_menu_filter: Entity<cairn_ui::widget::TextBox>,
    scope_menu: Option<ScopeMenuState>,
    following: bool,
    previous: bool,
    live: bool,
    loading: bool,
    error: Option<String>,
    fetch_seq: u64,
    /// The first `pods/log` request happens on the first frame. Starting it in
    /// `new` would read the workbench while it is still leased by `open`.
    pending_first_fetch: bool,
    started: Instant,
    shown: usize,
    /// Scroll to the newest line after the next batch. Set by fetches and by
    /// demo growth; cleared once the list has been asked to scroll.
    auto_scroll: bool,
    lines: Vec<LogLine>,
    filter: Entity<cairn_ui::widget::TextBox>,
    scroll: UniformListScrollHandle,
    /// Focus for the log body, so `Ctrl+C` on a selection reaches the root
    /// copy action instead of whatever text field was focused before.
    focus: FocusHandle,
    _poll: Option<gpui_kit::Task<()>>,
}

const MAX_LINES: usize = 600;

impl LogsView {
    pub fn new(
        workbench: WeakEntity<Cairn>,
        core: CoreContext,
        source: LogSource,
        seed: PaneSeed,
        cx: &mut gpui_kit::Context<Self>,
    ) -> LogsView {
        let filter = cx.new(|cx| cairn_ui::widget::TextBox::new("Filter lines", cx));
        let weak = cx.entity().downgrade();
        filter.update(cx, |text_box, _| {
            text_box.set_on_change(Box::new(move |_, _, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.auto_scroll = true;
                    cx.notify();
                });
            }));
        });
        let pod_menu_filter =
            cx.new(|cx| cairn_ui::widget::TextBox::new("Filter pods…", cx));
        let weak = cx.entity().downgrade();
        pod_menu_filter.update(cx, |text_box, _| {
            text_box.set_on_change(Box::new(move |text: &str, _, cx| {
                let query = text.to_string();
                let _ = weak.update(cx, |this, cx| {
                    if this.pod_menu_query != query {
                        this.pod_menu_query = query;
                        cx.notify();
                    }
                });
            }));
        });
        let container_menu_filter =
            cx.new(|cx| cairn_ui::widget::TextBox::new("Filter containers…", cx));
        let weak = cx.entity().downgrade();
        container_menu_filter.update(cx, |text_box, _| {
            text_box.set_on_change(Box::new(move |text: &str, _, cx| {
                let query = text.to_string();
                let _ = weak.update(cx, |this, cx| {
                    if this.container_menu_query != query {
                        this.container_menu_query = query;
                        cx.notify();
                    }
                });
            }));
        });
        // Both values come from the coeffects injected by `open`. Reading the
        // workbench entity here would be a double-lease panic.
        let LogSource {
            namespace,
            pod,
            container,
            workload,
        } = source;
        let (containers, workload_pod_names, workload_pods) = if let Some((kind, name)) = &workload {
            let pods = seed
                .cluster
                .as_ref()
                .map(|cluster| workload_pods(&cluster.store(), kind, &namespace, name))
                .unwrap_or_default();
            let names = pods.iter().map(|pod| pod.name.clone()).collect();
            (workload_container_union(&pods), names, pods.len())
        } else {
            (seed.pod_containers(&namespace, &pod), Vec::new(), 0)
        };
        let container_filter = if workload.is_none() {
            container.map(|name| BTreeSet::from([name]))
        } else {
            None
        };
        let live = seed.is_live();
        let mut view = LogsView {
            workbench,
            core,
            namespace,
            pod,
            containers,
            container_filter,
            workload,
            workload_pods,
            workload_pod_names,
            pod_filter: None,
            pod_menu_query: String::new(),
            container_menu_query: String::new(),
            pod_menu_filter,
            container_menu_filter,
            scope_menu: None,
            following: true,
            previous: false,
            live,
            loading: false,
            error: None,
            fetch_seq: 0,
            pending_first_fetch: live,
            started: Instant::now(),
            shown: 40,
            auto_scroll: true,
            lines: Vec::new(),
            filter,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            _poll: None,
        };
        let weak = cx.entity().downgrade();
        let poll = cx.spawn(async move |_, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(1))
                    .await;
                let alive = weak
                    .update(cx, |this, cx| {
                        if this.live && this.following {
                            this.fetch(cx, false);
                        }
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        });
        view._poll = Some(poll);
        view
    }

    fn fetch(&mut self, cx: &mut gpui_kit::Context<Self>, force: bool) {
        if !self.live || (!self.following && !force) || self.loading {
            return;
        }
        let Some(cluster) = self
            .workbench
            .upgrade()
            .and_then(|workbench| workbench.read(cx).cluster())
        else {
            self.error = Some("No live cluster is attached.".into());
            return;
        };
        let Some(client) = cluster.client() else {
            self.error = Some("This cluster has no HTTP client.".into());
            return;
        };
        let namespace = self.namespace.clone();
        let previous = self.previous;
        let seq = self.fetch_seq + 1;
        self.fetch_seq = seq;
        if let Some((kind, name)) = self.workload.clone() {
            let pods = workload_pods(&cluster.store(), &kind, &namespace, &name);
            self.workload_pods = pods.len();
            self.workload_pod_names = pods.iter().map(|pod| pod.name.clone()).collect();
            let union = workload_container_union(&pods);
            if !union.is_empty() {
                self.containers = union;
            }
            let targets =
                workload_targets(&pods, self.pod_filter.as_ref(), self.container_filter.as_ref());
            if pods.is_empty() {
                self.loading = false;
                self.lines.clear();
                self.error = Some(format!(
                    "No pods found for {kind} {namespace}/{name} in the current cluster snapshot."
                ));
                cx.notify();
                return;
            }
            if targets.is_empty() {
                self.loading = false;
                self.lines.clear();
                self.error = None;
                cx.notify();
                return;
            }
            let total = targets.len();
            self.loading = true;
            self.error = None;
            let weak = cx.entity().downgrade();
            cx.spawn(async move |_, cx| {
                let result: (Vec<LogLine>, Vec<String>) = cx
                    .background_executor()
                    .spawn(async move {
                        let mut entries: Vec<(String, LogLine)> = Vec::new();
                        let mut failures: Vec<String> = Vec::new();
                        for target in targets {
                            match client.pod_logs(
                                &namespace,
                                &target.pod,
                                target.container.as_deref(),
                                previous,
                                150,
                            ) {
                                Ok(text) => {
                                    entries.extend(parse_labeled_lines(&target.label, &text))
                                }
                                Err(error) => failures.push(format!("{}: {error}", target.label)),
                            }
                        }
                        (merge_workload_logs(entries, MAX_LINES), failures)
                    })
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    if this.fetch_seq != seq {
                        return;
                    }
                    this.loading = false;
                    let (lines, failures) = result;
                    this.lines = lines;
                    this.auto_scroll = true;
                    this.error = if failures.is_empty() {
                        None
                    } else {
                        Some(format!(
                            "pods/log failed for {} of {total} streams: {}",
                            failures.len(),
                            failures.join("; ")
                        ))
                    };
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        let pod = self.pod.clone();
        if let Some(object) = cluster.store().get_by("Pod", Some(&namespace), &pod) {
            let known = containers_of(&object);
            if !known.is_empty() {
                self.containers = known;
            }
        }
        let targets = pod_targets(&pod, &self.containers, self.container_filter.as_ref());
        let multi = targets.len() > 1;
        self.loading = true;
        self.error = None;
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let outcome: Result<(Vec<LogLine>, Vec<String>, usize), String> = cx
                .background_executor()
                .spawn(async move {
                    if !multi {
                        let container = targets.first().and_then(|target| target.container.clone());
                        return client
                            .pod_logs(&namespace, &pod, container.as_deref(), previous, 500)
                            .map(|text| (parse_live_lines(&text), Vec::new(), 1))
                            .map_err(|error| format!("pods/log request failed: {error}"));
                    }
                    let total = targets.len();
                    let mut entries: Vec<(String, LogLine)> = Vec::new();
                    let mut failures: Vec<String> = Vec::new();
                    for target in targets {
                        match client.pod_logs(
                            &namespace,
                            &target.pod,
                            target.container.as_deref(),
                            previous,
                            500,
                        ) {
                            Ok(text) => entries.extend(parse_labeled_lines(&target.label, &text)),
                            Err(error) => failures.push(format!(
                                "{}: {error}",
                                target
                                    .container
                                    .clone()
                                    .unwrap_or_else(|| target.pod.clone())
                            )),
                        }
                    }
                    Ok((merge_workload_logs(entries, MAX_LINES), failures, total))
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.fetch_seq != seq {
                    return;
                }
                this.loading = false;
                match outcome {
                    Ok((lines, failures, total)) => {
                        this.lines = lines;
                        this.auto_scroll = true;
                        this.error = if failures.is_empty() {
                            None
                        } else {
                            Some(format!(
                                "pods/log failed for {} of {total} streams: {}",
                                failures.len(),
                                failures.join("; ")
                            ))
                        };
                    }
                    Err(error) => {
                        this.error = Some(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn select_all_pods(&mut self, cx: &mut gpui_kit::Context<Self>) {
        if self.pod_filter.take().is_some() {
            self.reload(cx);
        }
    }

    fn clear_pods(&mut self, cx: &mut gpui_kit::Context<Self>) {
        let already_empty = matches!(&self.pod_filter, Some(set) if set.is_empty());
        if !already_empty {
            self.pod_filter = Some(BTreeSet::new());
            self.reload(cx);
        }
    }

    fn invert_pods(&mut self, cx: &mut gpui_kit::Context<Self>) {
        let options = self.workload_pod_names.clone();
        let next = inverted_selection(&options, self.pod_filter.as_ref());
        if next != self.pod_filter {
            self.pod_filter = next;
            self.reload(cx);
        }
    }

    /// Toggle one pod in a workload's combined view. Selecting every pod
    /// collapses back to `None`, so a workload whose pods scale later keeps
    /// including the new pods.
    fn toggle_pod(&mut self, pod: &str, cx: &mut gpui_kit::Context<Self>) {
        if self.workload.is_none() {
            return;
        }
        let options = self.workload_pod_names.clone();
        let next = toggled_selection(&options, self.pod_filter.as_ref(), pod);
        if next != self.pod_filter {
            self.pod_filter = next;
            self.reload(cx);
        }
    }

    fn select_all_containers(&mut self, cx: &mut gpui_kit::Context<Self>) {
        if self.container_filter.take().is_some() {
            self.reload(cx);
        }
    }

    fn clear_containers(&mut self, cx: &mut gpui_kit::Context<Self>) {
        let already_empty = matches!(&self.container_filter, Some(set) if set.is_empty());
        if !already_empty {
            self.container_filter = Some(BTreeSet::new());
            self.reload(cx);
        }
    }

    fn invert_containers(&mut self, cx: &mut gpui_kit::Context<Self>) {
        let options = self.containers.clone();
        let next = inverted_selection(&options, self.container_filter.as_ref());
        if next != self.container_filter {
            self.container_filter = next;
            self.reload(cx);
        }
    }

    fn toggle_container(&mut self, name: &str, cx: &mut gpui_kit::Context<Self>) {
        let options = self.containers.clone();
        let next = toggled_selection(&options, self.container_filter.as_ref(), name);
        if next != self.container_filter {
            self.container_filter = next;
            self.reload(cx);
        }
    }

    fn open_scope_menu(
        &mut self,
        kind: ScopeMenuKind,
        position: Point<Pixels>,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        self.scope_menu = Some(ScopeMenuState { kind, position });
        match kind {
            ScopeMenuKind::Pods => {
                self.pod_menu_query.clear();
                self.pod_menu_filter
                    .update(cx, |input, cx| input.set_text("", cx));
            }
            ScopeMenuKind::Containers => {
                self.container_menu_query.clear();
                self.container_menu_filter
                    .update(cx, |input, cx| input.set_text("", cx));
            }
        }
        cx.notify();
    }

    fn close_scope_menu(&mut self, cx: &mut gpui_kit::Context<Self>) {
        if self.scope_menu.take().is_some() {
            cx.notify();
        }
    }

    fn toggle_previous(&mut self, cx: &mut gpui_kit::Context<Self>) {
        if self.workload.is_some() {
            return;
        }
        self.previous = !self.previous;
        self.reload(cx);
    }

    /// Drop the current lines and start over with the new scope. Live panes
    /// issue a fresh request; demo panes regenerate on the next repaint.
    fn reload(&mut self, cx: &mut gpui_kit::Context<Self>) {
        self.lines.clear();
        self.error = None;
        self.fetch_seq = self.fetch_seq.wrapping_add(1);
        self.loading = false;
        self.shown = 0;
        if self.live {
            self.fetch(cx, true);
        }
        cx.notify();
    }

    fn refresh_lines(&mut self, cx: &App) {
        if self.live {
            return;
        }
        if let Some((kind, name)) = self.workload.clone() {
            let elapsed = self.started.elapsed().as_millis() as usize;
            let target = if self.following {
                (40 + elapsed / 320).min(MAX_LINES)
            } else {
                self.shown.max(40)
            };
            let pods = self
                .workbench
                .upgrade()
                .and_then(|workbench| workbench.read(cx).cluster())
                .map(|cluster| workload_pods(&cluster.store(), &kind, &self.namespace, &name))
                .unwrap_or_default();
            self.workload_pods = pods.len();
            self.workload_pod_names = pods.iter().map(|pod| pod.name.clone()).collect();
            let union = workload_container_union(&pods);
            if !union.is_empty() {
                self.containers = union;
            }
            if target != self.shown || self.lines.is_empty() {
                self.shown = target;
                let targets =
                    workload_targets(&pods, self.pod_filter.as_ref(), self.container_filter.as_ref());
                if targets.is_empty() {
                    self.lines.clear();
                    return;
                }
                let per_pod = (target / targets.len()).max(8);
                let mut entries: Vec<(String, LogLine)> = Vec::new();
                for target in &targets {
                    let seed_name = if target.label.contains('/') {
                        target.label.clone()
                    } else {
                        target.pod.clone()
                    };
                    for line in synth_logs(&seed_name, per_pod) {
                        let (stamp, rest) = split_timestamp(&line.text);
                        let text = match stamp {
                            Some(stamp) => format!("{stamp} [{}] {rest}", target.label),
                            None => format!("[{}] {}", target.label, line.text),
                        };
                        entries.push((
                            stamp.unwrap_or_default().to_string(),
                            LogLine {
                                text,
                                level: line.level,
                            },
                        ));
                    }
                }
                self.lines = merge_workload_logs(entries, target);
                self.auto_scroll = self.following;
            }
            return;
        }
        let elapsed = self.started.elapsed().as_millis() as usize;
        let target = if self.following {
            (40 + elapsed / 320).min(MAX_LINES)
        } else {
            self.shown.max(40)
        };
        if target != self.shown || self.lines.is_empty() {
            self.shown = target;
            let targets = pod_targets(&self.pod, &self.containers, self.container_filter.as_ref());
            if targets.len() > 1 {
                let per = (target / targets.len()).max(8);
                let mut entries: Vec<(String, LogLine)> = Vec::new();
                for target in &targets {
                    let container = target.container.clone().unwrap_or_default();
                    let seed_name = format!("{}/{}", self.pod, container);
                    for line in synth_logs(&seed_name, per) {
                        let (stamp, rest) = split_timestamp(&line.text);
                        let text = match stamp {
                            Some(stamp) => format!("{stamp} [{}] {rest}", target.label),
                            None => format!("[{}] {}", target.label, line.text),
                        };
                        entries.push((
                            stamp.unwrap_or_default().to_string(),
                            LogLine {
                                text,
                                level: line.level,
                            },
                        ));
                    }
                }
                self.lines = merge_workload_logs(entries, target);
            } else {
                let seed_name = match targets.first().and_then(|target| target.container.as_deref()) {
                    Some(container) if self.containers.len() > 1 => {
                        format!("{}/{}", self.pod, container)
                    }
                    _ => self.pod.clone(),
                };
                self.lines = synth_logs(&seed_name, target);
            }
            self.auto_scroll = self.following;
        }
    }
}

impl Render for LogsView {
    fn render(&mut self, window: &mut Window, cx: &mut gpui_kit::Context<Self>) -> AnyElement {
        // The first fetch is a request to the API server, and it resolves the
        // cluster through the workbench. It must wait until this pane is a real
        // entity in a frame, not run inside `Cairn::open`'s constructor.
        if self.pending_first_fetch {
            self.pending_first_fetch = false;
            self.fetch(cx, true);
        }
        let p = palette(cx);
        self.refresh_lines(cx);
        let raw_query = self.filter.read(cx).text().to_string();
        let query = raw_query.to_lowercase();
        let visible: Vec<LogLine> = if query.is_empty() {
            self.lines.clone()
        } else {
            self.lines
                .iter()
                .filter(|line| line.text.to_lowercase().contains(&query))
                .cloned()
                .collect()
        };
        let errors = visible
            .iter()
            .filter(|line| line.level == LogLevel::Error)
            .count();
        let warnings = visible
            .iter()
            .filter(|line| line.level == LogLevel::Warn)
            .count();
        let copy_text = visible
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let header = self.header(&p, visible.len(), errors, warnings, copy_text, cx);
        let scope = self.scope_bar(&p, cx);
        let status = self.status_bar(&p, cx);
        // Opening the pane lands on the newest line, and follow mode keeps
        // landing there. The flag is one-shot, so scrolling up is not undone
        // on the next repaint.
        if self.auto_scroll && self.following && !visible.is_empty() {
            self.scroll
                .scroll_to_item(visible.len() - 1, ScrollStrategy::Bottom);
            self.auto_scroll = false;
        }
        let body = if visible.is_empty() {
            self.empty_body(&p)
        } else {
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .track_focus(&self.focus)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        this.focus.focus(window, cx);
                    }),
                )
                .child(log_view(
                    cx,
                    "logs-body",
                    &visible,
                    self.scroll.clone(),
                    &raw_query,
                ))
                .into_any_element()
        };
        let mut root = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(header);
        if let Some(scope) = scope {
            root = root.child(scope);
        }
        root = root.child(status);
        if let Some(error) = self.error.clone() {
            root = root.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .px(px(12.0))
                    .py(px(4.0))
                    .bg(p.danger.opacity(0.12))
                    .border_b_1()
                    .border_color(p.danger.opacity(0.3))
                    .child(icon(IconName::TriangleAlert, 11.0, p.danger))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(9.5))
                            .text_color(p.danger)
                            .child(error),
                    ),
            );
        }
        root = root.child(body);
        if self.scope_menu.is_some() {
            // A window-sized click catcher sits behind the open dropdown.
            // `on_mouse_down_out` on an anchored popup compares against its
            // pre-offset bounds in this GPUI version, which closes the menu
            // on the first click inside it; an explicit backdrop is exact.
            let viewport = window.viewport_size();
            let backdrop = gpui_kit::anchored()
                .position(point(px(0.0), px(0.0)))
                .child(
                    div()
                        .id("logs-scope-backdrop")
                        .occlude()
                        .w(viewport.width)
                        .h(viewport.height)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.close_scope_menu(cx)),
                        ),
                )
                .into_any_element();
            root = root.child(backdrop);
            if let Some(menu) = self.scope_menu_overlay(&p, cx) {
                root = root.child(menu);
            }
        }
        root.into_any_element()
    }
}

impl LogsView {
    fn header(
        &self,
        p: &cairn_ui::theme::Palette,
        lines: usize,
        errors: usize,
        warnings: usize,
        copy_text: String,
        cx: &mut gpui_kit::Context<Self>,
    ) -> AnyElement {
        let following = self.following;
        let workload = self.workload.clone();
        let title = match &workload {
            Some((kind, name)) => format!("{kind} · {name}"),
            None => self.pod.clone(),
        };
        let container_label = scope_selection_label(
            &self.containers,
            self.container_filter.as_ref(),
            "all containers",
            "no containers",
            "containers",
        );
        let subtitle = match &workload {
            Some(_) => {
                let total = self.workload_pod_names.len();
                let selected = selection_count(&self.workload_pod_names, self.pod_filter.as_ref());
                let pods = if selected == total && total > 0 {
                    format!("{total} pod{}", if total == 1 { "" } else { "s" })
                } else {
                    format!("{selected} of {total} pods")
                };
                format!(
                    "{} · {} · {} (combined, by timestamp)",
                    self.namespace, pods, container_label
                )
            }
            None => format!("{} / {}", self.namespace, container_label),
        };
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .h(px(42.0))
            .px(px(12.0))
            .flex_shrink_0()
            .border_b_1()
            .border_color(p.border_soft)
            .child(icon(IconName::ScrollText, 14.0, p.cyan))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(0.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(9.5))
                            .font_family(FONT_MONO)
                            .text_color(p.text_faint)
                            .child(subtitle),
                    ),
            )
            .child(badge(
                if self.live { "LIVE" } else { "DEMO" },
                if self.live { p.success } else { p.cyan },
                None,
            ))
            .child(badge(format!("{lines} lines"), p.text_muted, Some(p.elevated)))
            .when(errors > 0, |el| el.child(badge(format!("{errors} errors"), p.danger, None)))
            .when(warnings > 0, |el| {
                el.child(badge(format!("{warnings} warnings"), p.warning, None))
            })
            .child(div().flex_1())
            .child(div().w(px(220.0)).child(self.filter.clone()))
            .child(icon_button(
                "logs-copy-all",
                IconName::Copy,
                "Copy visible logs",
                p.text_muted,
                {
                    let copy_for_clipboard = copy_text.clone();
                    move |_, _, app| {
                        if !copy_for_clipboard.is_empty() {
                            app.write_to_clipboard(ClipboardItem::new_string(
                                copy_for_clipboard.clone(),
                            ));
                        }
                    }
                },
            ))
            .child(icon_button(
                "logs-export",
                IconName::Save,
                "Export visible logs to a file",
                p.text_muted,
                {
                    let export_text = copy_text.clone();
                    cx.listener(move |this, _, _, cx| {
                        this.export_logs(export_text.clone(), cx);
                    })
                },
            ))
            .child(icon_button(
                "toggle-follow",
                if following {
                    IconName::Pause
                } else {
                    IconName::Play
                },
                if following { "Pause" } else { "Follow" },
                if following { p.success } else { p.text_muted },
                cx.listener(|this, _, _, cx| {
                    this.following = !this.following;
                    if this.following {
                        this.started = Instant::now();
                        this.fetch(cx, true);
                    }
                    cx.notify();
                }),
            ))
            .into_any_element()
    }

    /// Dropdown triggers for the pane scope. A single pod shows its container
    /// dropdown; a workload shows a Pod dropdown (multi-select) and a container
    /// dropdown for the workload's container union. The menus themselves are
    /// rendered by `scope_menu_overlay`.
    fn scope_bar(
        &self,
        p: &cairn_ui::theme::Palette,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Option<AnyElement> {
        let show_pods = self.workload.is_some() && !self.workload_pod_names.is_empty();
        let show_containers = !self.containers.is_empty();
        if !show_pods && !show_containers {
            return None;
        }
        let open = self.scope_menu.as_ref().map(|menu| menu.kind);
        let mut row = div()
            .id("logs-scope")
            .flex()
            .items_center()
            .gap(px(8.0))
            .h(px(32.0))
            .px(px(12.0))
            .flex_shrink_0()
            .border_b_1()
            .border_color(p.border_soft);
        if show_pods {
            row = row.child(scope_trigger(
                "logs-scope-pods",
                "Pods",
                &scope_count_label(&self.workload_pod_names, self.pod_filter.as_ref()),
                open == Some(ScopeMenuKind::Pods),
                p,
                ScopeMenuKind::Pods,
                cx,
            ));
        }
        if show_containers {
            row = row.child(scope_trigger(
                "logs-scope-containers",
                "Containers",
                &scope_count_label(&self.containers, self.container_filter.as_ref()),
                open == Some(ScopeMenuKind::Containers),
                p,
                ScopeMenuKind::Containers,
                cx,
            ));
        }
        Some(row.into_any_element())
    }

    /// The open scope dropdown: a filter box, All / None / Invert actions and
    /// a scrolling list of checkbox items. Selecting an item keeps the menu
    /// open so several options can be toggled in one go.
    fn scope_menu_overlay(
        &self,
        p: &cairn_ui::theme::Palette,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Option<AnyElement> {
        let state = self.scope_menu.clone()?;
        let (title, options, query, input, selected, is_pods) = match state.kind {
            ScopeMenuKind::Pods => (
                "Pods",
                self.workload_pod_names.clone(),
                self.pod_menu_query.clone(),
                self.pod_menu_filter.clone(),
                self.pod_filter.clone(),
                true,
            ),
            ScopeMenuKind::Containers => (
                "Containers",
                self.containers.clone(),
                self.container_menu_query.clone(),
                self.container_menu_filter.clone(),
                self.container_filter.clone(),
                false,
            ),
        };
        let visible = filter_scope_options(&options, &query);
        let total = options.len();
        let selected_count = selection_count(&options, selected.as_ref());
        let all_selected = total > 0 && selected_count == total;
        let none_selected = selected_count == 0;
        let prefix = if is_pods { "logs-pods-menu" } else { "logs-containers-menu" };

        let menu = div()
            .id("logs-scope-menu")
            .occlude()
            .w(px(286.0))
            .p(px(6.0))
            .rounded(px(8.0))
            .bg(p.elevated)
            .border_1()
            .border_color(p.border)
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(5.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(2.0))
                    .child(
                        div()
                            .text_size(px(9.0))
                            .text_color(p.text_faint)
                            .child(title),
                    )
                    .child(
                        div()
                            .font_family(FONT_MONO)
                            .text_size(px(9.0))
                            .text_color(p.text_faint)
                            .child(format!("{selected_count} of {total} selected")),
                    ),
            )
            .child(div().w_full().child(input));

        let all_id = format!("{prefix}-all");
        let none_id = format!("{prefix}-none");
        let invert_id = format!("{prefix}-invert");
        let actions = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .child(scope_menu_action(
                all_id,
                "All",
                all_selected,
                p,
                cx,
                move |this, cx| {
                    if is_pods {
                        this.select_all_pods(cx);
                    } else {
                        this.select_all_containers(cx);
                    }
                },
            ))
            .child(scope_menu_action(
                none_id,
                "None",
                none_selected,
                p,
                cx,
                move |this, cx| {
                    if is_pods {
                        this.clear_pods(cx);
                    } else {
                        this.clear_containers(cx);
                    }
                },
            ))
            .child(scope_menu_action(
                invert_id,
                "Invert",
                false,
                p,
                cx,
                move |this, cx| {
                    if is_pods {
                        this.invert_pods(cx);
                    } else {
                        this.invert_containers(cx);
                    }
                },
            ));

        let mut list = div()
            .id("logs-scope-menu-list")
            .flex()
            .flex_col()
            .gap(px(1.0))
            .max_h(px(220.0))
            .overflow_y_scroll();
        if visible.is_empty() {
            list = list.child(
                div()
                    .px(px(8.0))
                    .py(px(6.0))
                    .text_size(px(9.5))
                    .text_color(p.text_faint)
                    .child(if options.is_empty() {
                        "No options"
                    } else {
                        "No matches"
                    }),
            );
        } else {
            for name in visible {
                let checked = match &selected {
                    None => true,
                    Some(set) => set.contains(&name),
                };
                let target = name.clone();
                let id = format!("{prefix}-item-{name}");
                list = list.child(scope_check_item(
                    id,
                    name,
                    checked,
                    p,
                    cx,
                    move |this, cx| {
                        if is_pods {
                            this.toggle_pod(&target, cx);
                        } else {
                            this.toggle_container(&target, cx);
                        }
                    },
                ));
            }
        }

        Some(
            gpui_kit::anchored()
                .position(state.position)
                .snap_to_window()
                .child(menu.child(actions).child(list))
                .into_any_element(),
        )
    }

    fn status_bar(
        &self,
        p: &cairn_ui::theme::Palette,
        cx: &mut gpui_kit::Context<Self>,
    ) -> AnyElement {
        let previous = self.previous;
        let live = self.live;
        let following = self.following;
        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .h(px(24.0))
            .px(px(12.0))
            .flex_shrink_0()
            .border_b_1()
            .border_color(p.border_soft)
            .child(dot(if following { p.success } else { p.text_faint }, 5.0))
            .child(
                div()
                    .text_size(px(9.5))
                    .text_color(p.text_faint)
                    .child(if following {
                        if live {
                            "following · pods/log · 1s tail"
                        } else {
                            "following · demo stream"
                        }
                    } else {
                        "paused"
                    }),
            )
            .when(live && self.workload.is_none(), |el| {
                el.child(div().flex_1()).child(
                    div()
                        .id("log-previous")
                        .flex()
                        .items_center()
                        .h(px(18.0))
                        .px(px(6.0))
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(if previous { p.warning } else { p.border })
                        .bg(if previous {
                            p.warning.opacity(0.12)
                        } else {
                            p.elevated
                        })
                        .cursor_pointer()
                        .hover(|s| s.bg(p.hover))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.toggle_previous(cx)),
                        )
                        .child(
                            div()
                                .text_size(px(9.0))
                                .text_color(if previous { p.warning } else { p.text_muted })
                                .child("Previous"),
                        ),
                )
            })
            .into_any_element()
    }

    fn empty_body(&self, p: &cairn_ui::theme::Palette) -> AnyElement {
        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(12.0))
            .py(px(10.0))
            .text_size(px(10.0))
            .text_color(p.text_faint)
            .child(if self.loading {
                "Loading logs from the API server…"
            } else if self.workload.is_some() && self.workload_pods == 0 {
                "No pods found for this workload in the current cluster snapshot."
            } else if self
                .pod_filter
                .as_ref()
                .is_some_and(|selected| selected.is_empty())
            {
                "No pods selected. Pick one or more pods above, or All."
            } else if self
                .container_filter
                .as_ref()
                .is_some_and(|selected| selected.is_empty())
            {
                "No containers selected. Pick one or more containers above, or All."
            } else if self.live {
                "No log lines returned for this selection. The container may be idle, or the API may have denied pods/log."
            } else {
                "No log lines."
            })
            .into_any_element()
    }
}

fn scope_trigger(
    id: &'static str,
    label: &'static str,
    value: &str,
    active: bool,
    p: &cairn_ui::theme::Palette,
    kind: ScopeMenuKind,
    cx: &mut gpui_kit::Context<LogsView>,
) -> AnyElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(6.0))
        .h(px(24.0))
        .px(px(8.0))
        .rounded(px(5.0))
        .border_1()
        .border_color(if active { p.accent.opacity(0.55) } else { p.border })
        .bg(if active { p.accent_soft } else { p.panel })
        .cursor_pointer()
        .hover(|s| s.bg(p.hover))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.open_scope_menu(kind, event.position, cx);
            }),
        )
        .child(
            div()
                .text_size(px(9.0))
                .text_color(p.text_faint)
                .child(label),
        )
        .child(
            div()
                .font_family(FONT_MONO)
                .text_size(px(9.5))
                .text_color(if active { p.accent } else { p.text })
                .child(value.to_string()),
        )
        .child(icon(
            IconName::ChevronDown,
            10.0,
            if active { p.accent } else { p.text_faint },
        ))
        .into_any_element()
}

fn scope_menu_action(
    id: String,
    label: &'static str,
    active: bool,
    p: &cairn_ui::theme::Palette,
    cx: &mut gpui_kit::Context<LogsView>,
    on_click: impl Fn(&mut LogsView, &mut gpui_kit::Context<LogsView>) + 'static,
) -> AnyElement {
    div()
        .id(SharedString::from(id))
        .flex()
        .items_center()
        .h(px(20.0))
        .px(px(7.0))
        .rounded(px(4.0))
        .border_1()
        .border_color(if active {
            p.accent.opacity(0.45)
        } else {
            p.border
        })
        .when(active, |el| el.bg(p.accent_soft))
        .hover(|s| s.bg(p.hover))
        .cursor_pointer()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| on_click(this, cx)),
        )
        .child(
            div()
                .text_size(px(9.0))
                .text_color(if active { p.accent } else { p.text_muted })
                .child(label),
        )
        .into_any_element()
}

fn scope_check_item(
    id: String,
    label: String,
    checked: bool,
    p: &cairn_ui::theme::Palette,
    cx: &mut gpui_kit::Context<LogsView>,
    on_click: impl Fn(&mut LogsView, &mut gpui_kit::Context<LogsView>) + 'static,
) -> AnyElement {
    div()
        .id(SharedString::from(id))
        .flex()
        .items_center()
        .gap(px(7.0))
        .h(px(24.0))
        .px(px(6.0))
        .rounded(px(4.0))
        .cursor_pointer()
        .hover(|s| s.bg(p.hover))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| on_click(this, cx)),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .w(px(13.0))
                .h(px(13.0))
                .rounded(px(3.0))
                .border_1()
                .border_color(if checked { p.accent } else { p.border })
                .when(checked, |el| {
                    el.bg(p.accent)
                        .child(icon(IconName::Check, 9.0, p.bg))
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(FONT_MONO)
                .text_size(px(9.5))
                .text_color(if checked { p.text } else { p.text_muted })
                .child(label),
        )
        .into_any_element()
}

fn parse_live_lines(text: &str) -> Vec<LogLine> {
    text.lines()
        .filter(|line| !line.is_empty())
        .take(MAX_LINES)
        .map(|line| {
            let text = line.trim_end_matches('\r').to_string();
            let level = LogLevel::parse(&text);
            LogLine { text, level }
        })
        .collect()
}

/// Deterministic, plausible container logs for a pod.
pub fn synth_logs(pod: &str, count: usize) -> Vec<LogLine> {
    let seed = pod.bytes().fold(7u64, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u64));
    let mut lines = Vec::with_capacity(count);
    let start = 1_799_000_000u64 + seed % 100_000;
    for index in 0..count {
        let r = mix(seed ^ (index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let level = match r % 100 {
            0..=3 => LogLevel::Error,
            4..=10 => LogLevel::Warn,
            11..=24 => LogLevel::Debug,
            _ => LogLevel::Info,
        };
        let secs = start + index as u64 / 3;
        let stamp = format_hms(secs);
        let body = match level {
            LogLevel::Error => pick(
                r,
                &[
                    "upstream request failed: connection reset by peer",
                    "failed to commit transaction: deadlock detected",
                    "panic: runtime error: invalid memory address or nil pointer dereference",
                    "context deadline exceeded after 5s",
                ],
            ),
            LogLevel::Warn => pick(
                r,
                &[
                    "retrying request in 250ms (attempt 2/5)",
                    "cache miss ratio above threshold (0.42)",
                    "slow query took 1.284s",
                    "client disconnected before response was written",
                ],
            ),
            LogLevel::Debug => pick(
                r,
                &[
                    "pool stats: idle=8 active=3 waiting=0",
                    "resolved peer 10.244.3.19:9090",
                    "otel span exported",
                ],
            ),
            LogLevel::Info => pick(
                r,
                &[
                    "GET /healthz 200 1.2ms",
                    "POST /v1/payments 201 42.8ms",
                    "GET /v1/catalog?page=2 200 18.4ms",
                    "flushed 128 spans to collector",
                    "reconcile loop finished in 12ms",
                    "serving on 0.0.0.0:8080",
                    "worker heartbeat ok",
                ],
            ),
        };
        let line = format!(
            "{stamp} {} {}",
            match level {
                LogLevel::Error => "ERROR",
                LogLevel::Warn => " WARN",
                LogLevel::Debug => "DEBUG",
                LogLevel::Info => " INFO",
            },
            body
        );
        lines.push(LogLine { text: line, level });
    }
    lines
}

fn mix(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^ (x >> 33)
}

fn pick(r: u64, options: &'static [&'static str]) -> &'static str {
    options[(r as usize / 7) % options.len()]
}

fn format_hms(secs: u64) -> String {
    let s = secs % 86_400;
    format!("{:02}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
}


/// At most this many pods of one workload are queried in a combined log pane;
/// the header still reports the workload's full pod count.
pub const MAX_WORKLOAD_PODS: usize = 30;
/// Cap on `pods/log` requests for one combined view (pods x containers).
pub const MAX_WORKLOAD_TARGETS: usize = 60;

/// Resolve the pods belonging to a workload through `ownerReferences` alone
/// (the same link the garbage collector trusts): Deployment -> ReplicaSet ->
/// Pod, CronJob -> Job -> Pod, or a direct StatefulSet/DaemonSet/Job/ReplicaSet
/// owner. Sorted by name so the merged view is deterministic.
pub fn workload_pods(store: &Store, kind: &str, namespace: &str, name: &str) -> Vec<Resource> {
    let Some(root) = store.get_by(kind, Some(namespace), name) else {
        return Vec::new();
    };
    let mut pods: Vec<Resource> = Vec::new();
    let mut seen_pods: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut frontier: Vec<String> = vec![root.uid.clone()];
    for _ in 0..3 {
        if frontier.is_empty() {
            break;
        }
        let mut next: Vec<String> = Vec::new();
        for object in store.list_all() {
            if object.kind == "Pod" {
                continue;
            }
            let owned = object
                .raw
                .pointer("/metadata/ownerReferences")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|owners| {
                    owners.iter().any(|owner| {
                        owner
                            .get("uid")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|uid| frontier.iter().any(|f| f == uid))
                    })
                });
            if owned && !next.contains(&object.uid) {
                next.push(object.uid);
            }
        }
        for uid in &frontier {
            for pod in store.pods_by_owner(uid) {
                if seen_pods.insert(pod.uid.clone()) {
                    pods.push(pod);
                }
            }
        }
        frontier = next;
    }
    pods.sort_by(|a, b| a.name.cmp(&b.name));
    pods
}

/// Container names declared by a pod's `spec.containers`.
pub fn containers_of(pod: &Resource) -> Vec<String> {
    pod.raw
        .pointer("/spec/containers")
        .and_then(serde_json::Value::as_array)
        .map(|containers| {
            containers
                .iter()
                .filter_map(|container| {
                    container
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Sorted union of container names across a workload's pods.
pub fn workload_container_union(pods: &[Resource]) -> Vec<String> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    for pod in pods {
        names.extend(containers_of(pod));
    }
    names.into_iter().collect()
}

/// Requests for a combined workload view: one entry per selected pod and
/// selected container. `selected_pods` limits the pods (None means every pod);
/// `selected_containers` limits the containers (None means every container of
/// each pod). When a pod has more than one selected container its lines are
/// labelled `pod/container` so the merged view stays readable.
pub fn workload_targets(
    pods: &[Resource],
    selected_pods: Option<&BTreeSet<String>>,
    selected_containers: Option<&BTreeSet<String>>,
) -> Vec<LogTarget> {
    let mut targets = Vec::new();
    let mut pods_seen = 0usize;
    for pod in pods {
        if targets.len() >= MAX_WORKLOAD_TARGETS {
            break;
        }
        if let Some(selected) = selected_pods {
            if !selected.contains(&pod.name) {
                continue;
            }
        }
        if pods_seen >= MAX_WORKLOAD_PODS {
            break;
        }
        pods_seen += 1;
        let all_names = containers_of(pod);
        if all_names.is_empty() {
            if selected_containers.is_none() {
                targets.push(LogTarget {
                    pod: pod.name.clone(),
                    container: default_container(pod),
                    label: pod.name.clone(),
                });
            }
            continue;
        }
        let chosen: Vec<String> = match selected_containers {
            None => all_names.clone(),
            Some(selected) => all_names
                .iter()
                .filter(|name| selected.contains(*name))
                .cloned()
                .collect(),
        };
        let multi = chosen.len() > 1;
        for name in chosen {
            let label = if multi {
                format!("{}/{}", pod.name, name)
            } else {
                pod.name.clone()
            };
            targets.push(LogTarget {
                pod: pod.name.clone(),
                container: Some(name),
                label,
            });
        }
    }
    targets
}

/// Requests for one pod's log pane. `selected_containers` limits the streams
/// (None means every container). A multi-container selection labels each
/// stream with its container; a single stream stays unprefixed.
pub fn pod_targets(
    pod: &str,
    containers: &[String],
    selected_containers: Option<&BTreeSet<String>>,
) -> Vec<LogTarget> {
    let chosen: Vec<String> = match selected_containers {
        None => containers.to_vec(),
        Some(selected) => containers
            .iter()
            .filter(|name| selected.contains(*name))
            .cloned()
            .collect(),
    };
    if chosen.is_empty() {
        if containers.is_empty() && selected_containers.is_none() {
            return vec![LogTarget {
                pod: pod.to_string(),
                container: None,
                label: String::new(),
            }];
        }
        return Vec::new();
    }
    if chosen.len() == 1 {
        return vec![LogTarget {
            pod: pod.to_string(),
            container: Some(chosen[0].clone()),
            label: String::new(),
        }];
    }
    chosen
        .into_iter()
        .map(|name| LogTarget {
            pod: pod.to_string(),
            container: Some(name.clone()),
            label: name,
        })
        .collect()
}

/// Selected options expanded against the current option list. `None` means
/// every option; names no longer present are ignored.
pub fn resolved_selection(options: &[String], selection: Option<&BTreeSet<String>>) -> BTreeSet<String> {
    match selection {
        None => options.iter().cloned().collect(),
        Some(selected) => options
            .iter()
            .filter(|name| selected.contains(*name))
            .cloned()
            .collect(),
    }
}

/// Keep "all selected" represented as `None` so the view keeps following
/// options that appear later (for example new pods of a scaling workload).
fn normalized_selection(
    options: &[String],
    next: BTreeSet<String>,
) -> Option<BTreeSet<String>> {
    if !options.is_empty() && options.iter().all(|name| next.contains(name)) {
        None
    } else {
        Some(next)
    }
}

/// Toggle one option. None means "all" before the toggle; toggling the last
/// remaining option off yields `Some(empty)`.
pub fn toggled_selection(
    options: &[String],
    selection: Option<&BTreeSet<String>>,
    target: &str,
) -> Option<BTreeSet<String>> {
    let mut next = resolved_selection(options, selection);
    if !next.remove(target) {
        next.insert(target.to_string());
    }
    normalized_selection(options, next)
}

/// Invert every option in the list (`None` becomes none selected and an empty
/// selection becomes all, which normalizes back to `None`).
pub fn inverted_selection(
    options: &[String],
    selection: Option<&BTreeSet<String>>,
) -> Option<BTreeSet<String>> {
    let current = resolved_selection(options, selection);
    let next: BTreeSet<String> = options
        .iter()
        .filter(|name| !current.contains(*name))
        .cloned()
        .collect();
    normalized_selection(options, next)
}

/// Number of currently selected options, ignoring stale names.
pub fn selection_count(options: &[String], selection: Option<&BTreeSet<String>>) -> usize {
    match selection {
        None => options.len(),
        Some(selected) => options
            .iter()
            .filter(|name| selected.contains(*name))
            .count(),
    }
}

/// Compact "All (N)" / "2 of 3" label for a scope dropdown trigger.
pub fn scope_count_label(options: &[String], selection: Option<&BTreeSet<String>>) -> String {
    let total = options.len();
    let selected = selection_count(options, selection);
    if total > 0 && selected == total {
        format!("All ({total})")
    } else {
        format!("{selected} of {total}")
    }
}

/// Header wording: "all containers", a single container name, "2 of 3
/// containers" or "no containers".
pub fn scope_selection_label(
    options: &[String],
    selection: Option<&BTreeSet<String>>,
    all_label: &str,
    none_label: &str,
    plural: &str,
) -> String {
    match selection {
        None => all_label.to_string(),
        Some(selected) => {
            let chosen: Vec<&String> = options
                .iter()
                .filter(|name| selected.contains(*name))
                .collect();
            match chosen.len() {
                0 => none_label.to_string(),
                1 => chosen[0].clone(),
                count => format!("{count} of {} {plural}", options.len()),
            }
        }
    }
}

/// Case-insensitive substring filter for the dropdown's search box.
pub fn filter_scope_options(options: &[String], query: &str) -> Vec<String> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return options.to_vec();
    }
    options
        .iter()
        .filter(|name| name.to_lowercase().contains(&query))
        .cloned()
        .collect()
}

fn default_container(pod: &Resource) -> Option<String> {
    if let Some(name) = pod
        .raw
        .get("metadata")
        .and_then(|metadata| metadata.get("annotations"))
        .and_then(|annotations| {
            annotations.get("kubectl.kubernetes.io/default-container")
        })
        .and_then(serde_json::Value::as_str)
        .filter(|name| !name.is_empty())
    {
        return Some(name.to_string());
    }
    pod.raw
        .pointer("/spec/containers")
        .and_then(serde_json::Value::as_array)
        .and_then(|containers| {
            if containers.len() == 1 {
                containers
                    .first()
                    .and_then(|c| c.get("name"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            } else {
                containers
                    .first()
                    .and_then(|c| c.get("name"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            }
        })
}

/// Split a timestamp off a log line. Live `timestamps=true` lines start with
/// RFC3339 (`2026-12-30T10:00:01.5Z`); the simulator writes `HH:MM:SS`.
pub fn split_timestamp(line: &str) -> (Option<&str>, &str) {
    let Some((first, rest)) = line.split_once(' ') else {
        return (None, line);
    };
    let rfc3339 = first.len() >= 19
        && first.contains('T')
        && first.starts_with(|c: char| c.is_ascii_digit());
    let clock = first.len() == 8
        && first.as_bytes().get(2) == Some(&b':')
        && first.as_bytes().get(5) == Some(&b':')
        && first
            .chars()
            .all(|c| c.is_ascii_digit() || c == ':');
    if rfc3339 || clock {
        (Some(first), rest)
    } else {
        (None, line)
    }
}

/// Parse one timestamped log stream into merged-view entries prefixed with
/// `[label]`, keeping the timestamp as the sort key.
pub fn parse_labeled_lines(label: &str, text: &str) -> Vec<(String, LogLine)> {
    text.lines()
        .filter(|line| !line.is_empty())
        .take(MAX_LINES)
        .map(|line| {
            let line = line.trim_end_matches('\r');
            let (stamp, rest) = split_timestamp(line);
            let (key, body) = match stamp {
                Some(stamp) => (stamp.to_string(), format!("{stamp} [{label}] {rest}")),
                None => (String::new(), format!("[{label}] {line}")),
            };
            let level = LogLevel::parse(&body);
            (key, LogLine { text: body, level })
        })
        .collect()
}

/// Stable merge by timestamp key, keeping the newest `max` lines. Entries
/// without a timestamp (plain log lines) keep their relative order after the
/// timestamped ones.
pub fn merge_workload_logs(
    mut entries: Vec<(String, LogLine)>,
    max: usize,
) -> Vec<LogLine> {
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let skip = entries.len().saturating_sub(max);
    entries.into_iter().skip(skip).map(|(_, line)| line).collect()
}

/// Where exports are written: `CAIRN_EXPORT_DIR`, else the user's Downloads
/// folder, else the temp directory.
pub fn export_dir() -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("CAIRN_EXPORT_DIR") {
        if !dir.is_empty() {
            return std::path::PathBuf::from(dir);
        }
    }
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    if let Some(home) = home {
        let downloads = std::path::PathBuf::from(home).join("Downloads");
        if downloads.is_dir() {
            return downloads;
        }
    }
    std::env::temp_dir()
}

/// Build a filesystem-safe log export name.
pub fn export_file_name(namespace: &str, label: &str, stamp: &str) -> String {
    let safe = |text: &str| {
        text.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '-'
                }
            })
            .collect::<String>()
    };
    format!(
        "cairn-logs-{}-{}-{stamp}.log",
        safe(namespace),
        safe(label)
    )
}

/// Write visible log lines to `dir/name`. Refuses empty content so a click
/// with no matching lines does not create a misleading empty file.
pub fn write_log_export(
    dir: &std::path::Path,
    name: &str,
    lines: &[LogLine],
) -> Result<std::path::PathBuf, String> {
    if lines.is_empty() {
        return Err("nothing to export".into());
    }
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    let path = dir.join(name);
    let body = lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&path, body + "\n")
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    Ok(path)
}

impl LogsView {
    fn export_logs(&mut self, text: String, cx: &mut gpui_kit::Context<Self>) {
        let lines: Vec<LogLine> = text
            .lines()
            .map(|line| LogLine {
                text: line.to_string(),
                level: LogLevel::parse(line),
            })
            .collect();
        let label = match &self.workload {
            Some((kind, name)) => format!("{kind}-{name}"),
            None => self.pod.clone(),
        };
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let name = export_file_name(&self.namespace, &label, &stamp);
        let result = write_log_export(&export_dir(), &name, &lines);
        let (message, level) = match &result {
            Ok(path) => (
                format!("Exported {} line(s) to {}", lines.len(), path.display()),
                1,
            ),
            Err(error) => (format!("Log export failed: {error}"), 2),
        };
        if let Some(workbench) = self.workbench.upgrade() {
            let _ = workbench.update(cx, |this, cx| this.toast(message.clone(), level, cx));
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::parse_live_lines;
    use cairn_ui::widget::code::{LogLevel, LogLine};

    use super::{
        filter_scope_options, inverted_selection, merge_workload_logs, parse_labeled_lines,
        pod_targets, resolved_selection, scope_count_label,
        scope_selection_label, selection_count, split_timestamp, toggled_selection,
        workload_container_union, workload_pods, workload_targets, write_log_export,
    };
    use std::collections::BTreeSet;
    use cairn_kube::object::Resource;
    use cairn_kube::store::Store;
    use serde_json::json;

    #[test]
    fn workload_log_lines_are_prefixed_and_merged_by_timestamp() {
        let a = parse_labeled_lines(
            "api-1",
            "2026-12-30T10:00:02Z INFO second\n2026-12-30T10:00:00Z ERROR first\n",
        );
        let b = parse_labeled_lines("api-2", "2026-12-30T10:00:01Z WARN middle\n");
        let mut all = a;
        all.extend(b);
        let merged = merge_workload_logs(all, 10);
        assert_eq!(merged.len(), 3);
        assert!(merged[0].text.contains("[api-1] ERROR first"));
        assert!(merged[1].text.contains("[api-2] WARN middle"));
        assert!(merged[2].text.contains("[api-1] INFO second"));
        assert!(matches!(merged[0].level, LogLevel::Error));
        let capped = merge_workload_logs(
            vec![
                ("a".into(), LogLine { text: "one".into(), level: LogLevel::Info }),
                ("b".into(), LogLine { text: "two".into(), level: LogLevel::Info }),
            ],
            1,
        );
        assert_eq!(capped.len(), 1);
        assert_eq!(capped[0].text, "two");
    }

    #[test]
    fn workload_pods_follow_owner_references_two_levels() {
        let store = Store::new();
        let add = |kind: &'static str, value: serde_json::Value| {
            store.upsert(Resource::parse(kind, value).expect("resource"));
        };
        add("Deployment", json!({"apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"api","namespace":"payments","uid":"d1"},"spec":{"template":{"metadata":{"labels":{"app":"api"}}}},"status":{"readyReplicas":1}}));
        add("ReplicaSet", json!({"apiVersion":"apps/v1","kind":"ReplicaSet","metadata":{"name":"api-rs","namespace":"payments","uid":"rs1","ownerReferences":[{"kind":"Deployment","name":"api","uid":"d1"}]}}));
        add("Pod", json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":"api-rs-a","namespace":"payments","uid":"p1","ownerReferences":[{"kind":"ReplicaSet","name":"api-rs","uid":"rs1"}]},"spec":{"containers":[{"name":"api"}]}}));
        add("Pod", json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":"api-rs-b","namespace":"payments","uid":"p2","ownerReferences":[{"kind":"ReplicaSet","name":"api-rs","uid":"rs1"}]},"spec":{"containers":[{"name":"api"}]}}));
        add("Pod", json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":"unrelated","namespace":"payments","uid":"p3"}}));
        let pods = workload_pods(&store, "Deployment", "payments", "api");
        assert_eq!(pods.len(), 2);
        assert_eq!(pods[0].name, "api-rs-a");
        assert_eq!(pods[1].name, "api-rs-b");
        assert!(workload_pods(&store, "Deployment", "payments", "missing").is_empty());
    }

    #[test]
    fn workload_targets_filter_pods_and_containers_and_label_multi_container_streams() {
        let pods = vec![
            Resource::parse(
                "Pod",
                json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":"api-a","namespace":"payments","uid":"p1"},"spec":{"containers":[{"name":"api"},{"name":"log-shipper"}]}}),
            )
            .unwrap(),
            Resource::parse(
                "Pod",
                json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":"api-b","namespace":"payments","uid":"p2"},"spec":{"containers":[{"name":"api"}]}}),
            )
            .unwrap(),
        ];
        assert_eq!(workload_container_union(&pods), vec!["api", "log-shipper"]);

        let all = workload_targets(&pods, None, None);
        let labels: Vec<&str> = all.iter().map(|target| target.label.as_str()).collect();
        assert_eq!(labels, vec!["api-a/api", "api-a/log-shipper", "api-b"]);
        assert_eq!(all[0].container.as_deref(), Some("api"));
        assert_eq!(all[2].container.as_deref(), Some("api"));

        let only_b: BTreeSet<String> = ["api-b".to_string()].into_iter().collect();
        let selected = workload_targets(&pods, Some(&only_b), None);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].pod, "api-b");
        assert_eq!(selected[0].label, "api-b");

        let only_shipper: BTreeSet<String> = ["log-shipper".to_string()].into_iter().collect();
        let shipper = workload_targets(&pods, None, Some(&only_shipper));
        assert_eq!(shipper.len(), 1);
        assert_eq!(shipper[0].label, "api-a");
        assert_eq!(shipper[0].container.as_deref(), Some("log-shipper"));

        let both_containers: BTreeSet<String> = ["api".to_string(), "log-shipper".to_string()]
            .into_iter()
            .collect();
        let selected_both = workload_targets(&pods, None, Some(&both_containers));
        assert_eq!(selected_both.len(), 3);
        assert_eq!(selected_both[0].label, "api-a/api");
        assert_eq!(selected_both[1].label, "api-a/log-shipper");

        let missing: BTreeSet<String> = ["missing".to_string()].into_iter().collect();
        assert!(workload_targets(&pods, None, Some(&missing)).is_empty());
        let none_selected: BTreeSet<String> = BTreeSet::new();
        assert!(workload_targets(&pods, Some(&none_selected), None).is_empty());
    }

    #[test]
    fn pod_targets_cover_all_single_and_named_containers() {
        let names = vec!["api".to_string(), "log-shipper".to_string()];
        let all = pod_targets("api-1", &names, None);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].label, "api");
        assert_eq!(all[1].container.as_deref(), Some("log-shipper"));
        let only_shipper: BTreeSet<String> = ["log-shipper".to_string()].into_iter().collect();
        let one = pod_targets("api-1", &names, Some(&only_shipper));
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].container.as_deref(), Some("log-shipper"));
        assert!(one[0].label.is_empty());
        let single = pod_targets("api-1", &["api".to_string()], None);
        assert_eq!(single.len(), 1);
        assert!(single[0].label.is_empty());
        let none_selected: BTreeSet<String> = BTreeSet::new();
        assert!(pod_targets("api-1", &names, Some(&none_selected)).is_empty());
    }

    #[test]
    fn scope_selection_toggles_all_inverts_filters_and_labels() {
        let options: Vec<String> = ["api", "gateway", "log-shipper"]
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(selection_count(&options, None), 3);
        assert_eq!(scope_count_label(&options, None), "All (3)");

        let without_api = toggled_selection(&options, None, "api").expect("subset");
        assert_eq!(selection_count(&options, Some(&without_api)), 2);
        assert_eq!(scope_count_label(&options, Some(&without_api)), "2 of 3");
        assert_eq!(scope_selection_label(&options, Some(&without_api), "all", "none", "containers"), "2 of 3 containers");
        assert!(!resolved_selection(&options, Some(&without_api)).contains("api"));

        assert_eq!(toggled_selection(&options, Some(&without_api), "api"), None);
        let empty: Option<BTreeSet<String>> = Some(BTreeSet::new());
        assert_eq!(selection_count(&options, empty.as_ref()), 0);
        assert_eq!(scope_selection_label(&options, empty.as_ref(), "all", "none", "containers"), "none");
        assert_eq!(inverted_selection(&options, empty.as_ref()), None);

        let only_api = toggled_selection(&options, empty.as_ref(), "api").expect("one");
        assert_eq!(scope_selection_label(&options, Some(&only_api), "all", "none", "containers"), "api");
        let inverted = inverted_selection(&options, Some(&only_api)).expect("inverted");
        assert_eq!(selection_count(&options, Some(&inverted)), 2);
        assert!(!inverted.contains("api"));
        assert!(inverted.contains("gateway"));

        assert_eq!(filter_scope_options(&options, "GATE"), vec!["gateway"]);
        assert_eq!(filter_scope_options(&options, "  "), options);
        assert!(filter_scope_options(&options, "zzz").is_empty());
        let stale: BTreeSet<String> = ["gone".to_string()].into_iter().collect();
        assert_eq!(resolved_selection(&options, Some(&stale)).len(), 0);
    }

    #[test]
    fn clock_timestamps_are_recognized_and_sort_demo_streams() {
        assert_eq!(
            split_timestamp("17:19:59 INFO ready"),
            (Some("17:19:59"), "INFO ready")
        );
        let parsed = parse_labeled_lines("api-a/api", "17:19:59 INFO ready\n");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, "17:19:59");
        assert_eq!(parsed[0].1.text, "17:19:59 [api-a/api] INFO ready");
        assert_eq!(split_timestamp("plain message"), (None, "plain message"));
    }

    #[test]
    fn timestamp_split_handles_plain_lines() {
        assert_eq!(
            split_timestamp("2026-12-30T10:00:01.5Z hello"),
            (Some("2026-12-30T10:00:01.5Z"), "hello")
        );
        assert_eq!(split_timestamp("plain message"), (None, "plain message"));
    }

    #[test]
    fn export_writes_visible_lines_and_refuses_empty() {
        let dir = std::env::temp_dir().join(format!("cairn-logs-export-{}", std::process::id()));
        let lines = vec![
            LogLine { text: "one".into(), level: LogLevel::Info },
            LogLine { text: "two".into(), level: LogLevel::Warn },
        ];
        let path = write_log_export(&dir, "cairn-logs-test.log", &lines).expect("export");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(write_log_export(&dir, "empty.log", &[]).is_err());
    }

    #[test]
    fn api_log_lines_keep_timestamps_and_infer_levels() {
        let lines = parse_live_lines(
            "2026-11-30T10:00:00Z INFO ready\r\n2026-11-30T10:00:01Z ERROR boom\n\n",
        );
        assert_eq!(lines.len(), 2);
        assert!(lines[0].text.starts_with("2026-11-30T10:00:00Z"));
        assert!(matches!(lines[0].level, LogLevel::Info));
        assert!(matches!(lines[1].level, LogLevel::Error));
    }
}
