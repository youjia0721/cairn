//! The log pane.
//!
//! A real stream in a real cluster is a follow-watch on
//! `/api/v1/namespaces/{ns}/pods/{pod}/log`. Against the simulator the stream is
//! synthesised, but the pane — filters, levels, follow mode, virtualised rows —
//! is the pane that a live stream would feed.
use cairn_ui::theme::px;

use std::time::{Duration, Instant};

use cairn_core::Context as CoreContext;
use cairn_kube::object::Resource;
use cairn_kube::store::Store;
use cairn_ui::theme::{FONT_MONO, palette};
use cairn_ui::widget::code::{LogLevel, LogLine, log_view};
use cairn_ui::widget::{badge, dot, icon, icon_button};
use gpui_kit::{
    AnyElement, App, ClipboardItem, Entity, FocusHandle, MouseButton, Render, ScrollStrategy,
    UniformListScrollHandle, WeakEntity, Window, div, prelude::*, };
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

pub struct LogsView {
    workbench: WeakEntity<Cairn>,
    #[allow(dead_code)]
    core: CoreContext,
    namespace: String,
    pod: String,
    container: Option<String>,
    containers: Vec<String>,
    /// `(kind, name)` when this pane merges every pod of a workload.
    workload: Option<(String, String)>,
    /// Number of pods behind the current combined view, for the header.
    workload_pods: usize,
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
        // Both values come from the coeffects injected by `open`. Reading the
        // workbench entity here would be a double-lease panic.
        let LogSource {
            namespace,
            pod,
            container,
            workload,
        } = source;
        let containers = if workload.is_none() {
            seed.pod_containers(&namespace, &pod)
        } else {
            Vec::new()
        };
        let container = if workload.is_none() {
            container.or_else(|| containers.first().cloned())
        } else {
            None
        };
        let live = seed.is_live();
        let mut view = LogsView {
            workbench,
            core,
            namespace,
            pod,
            container,
            containers,
            workload,
            workload_pods: 0,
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
            let targets: Vec<(String, Option<String>)> = pods
                .iter()
                .take(MAX_WORKLOAD_PODS)
                .map(|pod| (pod.name.clone(), default_container(pod)))
                .collect();
            self.workload_pods = pods.len();
            if targets.is_empty() {
                self.loading = false;
                self.lines.clear();
                self.error = Some(format!(
                    "No pods found for {kind} {namespace}/{name} in the current cluster snapshot."
                ));
                cx.notify();
                return;
            }
            self.loading = true;
            self.error = None;
            let weak = cx.entity().downgrade();
            cx.spawn(async move |_, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        let mut entries: Vec<(String, LogLine)> = Vec::new();
                        let mut failures: Vec<String> = Vec::new();
                        for (pod, container) in targets {
                            match client.pod_logs(
                                &namespace,
                                &pod,
                                container.as_deref(),
                                previous,
                                150,
                            ) {
                                Ok(text) => entries.extend(parse_workload_lines(&pod, &text)),
                                Err(error) => failures.push(format!("{pod}: {error}")),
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
                            "pods/log failed for {} of the workload's pods: {}",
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
        let container = self.container.clone();
        self.loading = true;
        self.error = None;
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    client.pod_logs(&namespace, &pod, container.as_deref(), previous, 500)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.fetch_seq != seq {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(text) => {
                        this.lines = parse_live_lines(&text);
                        this.auto_scroll = true;
                        this.error = None;
                    }
                    Err(error) => {
                        this.error = Some(format!("pods/log request failed: {error}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn select_container(&mut self, name: String, cx: &mut gpui_kit::Context<Self>) {
        if self.workload.is_some() || self.container.as_deref() == Some(name.as_str()) {
            return;
        }
        self.container = Some(name);
        self.lines.clear();
        self.error = None;
        self.fetch_seq = self.fetch_seq.wrapping_add(1);
        self.loading = false;
        self.fetch(cx, true);
        cx.notify();
    }

    fn toggle_previous(&mut self, cx: &mut gpui_kit::Context<Self>) {
        if self.workload.is_some() {
            return;
        }
        self.previous = !self.previous;
        self.lines.clear();
        self.error = None;
        self.fetch_seq = self.fetch_seq.wrapping_add(1);
        self.loading = false;
        self.fetch(cx, true);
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
                self.shown
            };
            let pods = self
                .workbench
                .upgrade()
                .and_then(|workbench| workbench.read(cx).cluster())
                .map(|cluster| {
                    workload_pods(&cluster.store(), &kind, &self.namespace, &name)
                })
                .unwrap_or_default();
            self.workload_pods = pods.len();
            if target != self.shown || self.lines.is_empty() {
                self.shown = target;
                if pods.is_empty() {
                    self.lines.clear();
                    return;
                }
                let per_pod = (target / pods.len()).max(8);
                let mut entries: Vec<(String, LogLine)> = Vec::new();
                for pod in pods.iter().take(MAX_WORKLOAD_PODS) {
                    for line in synth_logs(&pod.name, per_pod) {
                        let (stamp, rest) = split_timestamp(&line.text);
                        let text = match stamp {
                            Some(stamp) => format!("{stamp} [{}] {rest}", pod.name),
                            None => format!("[{}] {}", pod.name, line.text),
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
            self.shown
        };
        if target != self.shown || self.lines.is_empty() {
            self.shown = target;
            self.lines = synth_logs(&self.pod, target);
            self.auto_scroll = self.following;
        }
        let _ = cx;
    }
}

impl Render for LogsView {
    fn render(&mut self, _window: &mut Window, cx: &mut gpui_kit::Context<Self>) -> AnyElement {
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
            .child(header)
            .child(status);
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
        root.child(body).into_any_element()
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
        let subtitle = match &workload {
            Some(_) => format!(
                "{} · {} pod{} (combined, by timestamp)",
                self.namespace,
                self.workload_pods,
                if self.workload_pods == 1 { "" } else { "s" }
            ),
            None => format!(
                "{} / {}",
                self.namespace,
                self.container
                    .clone()
                    .unwrap_or_else(|| "all containers".to_string())
            ),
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

    fn status_bar(
        &self,
        p: &cairn_ui::theme::Palette,
        cx: &mut gpui_kit::Context<Self>,
    ) -> AnyElement {
        let mut chips: Vec<AnyElement> = Vec::new();
        for name in &self.containers {
            let selected = self.container.as_deref() == Some(name.as_str());
            let target = name.clone();
            chips.push(
                div()
                    .id(gpui_kit::SharedString::from(format!("log-container-{name}")))
                    .flex()
                    .items_center()
                    .h(px(18.0))
                    .px(px(6.0))
                    .rounded(px(4.0))
                    .when(selected, |el| el.bg(p.accent_soft))
                    .when(!selected, |el| el.hover(|s| s.bg(p.hover)))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.select_container(target.clone(), cx)
                        }),
                    )
                    .child(
                        div()
                            .font_family(FONT_MONO)
                            .text_size(px(9.0))
                            .text_color(if selected { p.accent } else { p.text_muted })
                            .child(name.clone()),
                    )
                    .into_any_element(),
            );
        }
        let previous = self.previous;
        let live = self.live;
        let following = self.following;
        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .h(px(24.0))
            .px(px(12.0))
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
            .when(!chips.is_empty(), |el| {
                el.child(
                    div()
                        .ml(px(4.0))
                        .text_size(px(9.0))
                        .text_color(p.text_faint)
                        .child("container"),
                )
                .children(chips)
            })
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
            } else if self.live {
                "No log lines returned. The container may be idle, or the API may have denied pods/log."
            } else {
                "No log lines."
            })
            .into_any_element()
    }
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

/// Split an RFC3339 timestamp off a `timestamps=true` log line.
pub fn split_timestamp(line: &str) -> (Option<&str>, &str) {
    let Some((first, rest)) = line.split_once(' ') else {
        return (None, line);
    };
    let timestamp = first.len() >= 19
        && first.contains('T')
        && first.starts_with(|c: char| c.is_ascii_digit());
    if timestamp {
        (Some(first), rest)
    } else {
        (None, line)
    }
}

/// Parse one pod's timestamped log output into merged-view entries prefixed
/// with `[pod]`, keeping the timestamp as the sort key.
pub fn parse_workload_lines(pod: &str, text: &str) -> Vec<(String, LogLine)> {
    text.lines()
        .filter(|line| !line.is_empty())
        .take(MAX_LINES)
        .map(|line| {
            let line = line.trim_end_matches('\r');
            let (stamp, rest) = split_timestamp(line);
            let (key, body) = match stamp {
                Some(stamp) => (stamp.to_string(), format!("{stamp} [{pod}] {rest}")),
                None => (String::new(), format!("[{pod}] {line}")),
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

    use super::{merge_workload_logs, parse_workload_lines, split_timestamp, workload_pods, write_log_export};
    use cairn_kube::object::Resource;
    use cairn_kube::store::Store;
    use serde_json::json;

    #[test]
    fn workload_log_lines_are_prefixed_and_merged_by_timestamp() {
        let a = parse_workload_lines(
            "api-1",
            "2026-12-30T10:00:02Z INFO second\n2026-12-30T10:00:00Z ERROR first\n",
        );
        let b = parse_workload_lines("api-2", "2026-12-30T10:00:01Z WARN middle\n");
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
