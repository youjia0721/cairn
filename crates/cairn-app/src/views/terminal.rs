//! An interactive shell inside a pod.
//!
//! The transport is `cairn_kube::terminal` — the Kubernetes v4 channel protocol
//! over a WebSocket, with a real pty on the remote side. This module is the
//! other half: a VT parser (`vt100`) holds the screen, and this view paints its
//! cells and turns keystrokes back into bytes. That split is why `vim`, `top`
//! and `less` work: the remote program addresses a cursor, and something here
//! interprets it, instead of appending lines to a log.
//!
//! The pane is the fiber. Its teardown drops this view, which drops the
//! [`TerminalSession`], which closes the socket and joins the reader thread —
//! the inverse of the connection the pane created, in the same place the rest
//! of the workbench keeps it.
use cairn_ui::theme::px;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cairn_core::Context as CoreContext;
use cairn_kube::terminal::{TerminalEvent, TerminalInput, TerminalSession};
use cairn_ui::theme::{FONT_MONO, palette};
use cairn_ui::widget::{badge, icon};
use gpui_kit::assets::IconName;
use gpui_kit::base::{SelectableText, TextSelection};
use gpui_kit::{
    AnyElement, App, ClipboardItem, FocusHandle, Font, HighlightStyle, KeyDownEvent, MouseButton,
    Render, Rgba, SharedString, TextStyleRefinement, WeakEntity, Window, canvas, div, prelude::*,
    rgb,
};
use vt100::{Color, Parser};

use crate::app::Cairn;
use crate::state::TerminalTarget;
use crate::views::PaneSeed;

const DEFAULT_FONT_SIZE: f32 = 12.0;
const MIN_FONT_SIZE: f32 = 8.0;
const MAX_FONT_SIZE: f32 = 24.0;

/// Row clip and line height follow the font, so zoom keeps the cell grid and
/// the cursor in step: 12 px text gets the historical 16 px row.
fn row_height(font_size: f32) -> f32 {
    font_size * 4.0 / 3.0
}

/// Which font size a zoom shortcut asks for; `None` is not a zoom key.
fn zoom_font_size(current: f32, key: &str) -> Option<f32> {
    match key {
        "=" | "+" => Some((current + 1.0).min(MAX_FONT_SIZE)),
        "-" | "_" => Some((current - 1.0).max(MIN_FONT_SIZE)),
        "0" => Some(DEFAULT_FONT_SIZE),
        _ => None,
    }
}
const PADDING_X: f32 = 8.0;
const PADDING_Y: f32 = 6.0;
/// Selection document-order range for terminal rows, disjoint from logs, the
/// detail drawer and GPUI paint-ordered rich-text views.
const SELECTION_BASE: u64 = 2_000_000;
const SCROLLBACK: usize = 4_000;
const MIN_COLS: u16 = 20;
const MAX_COLS: u16 = 400;
const MIN_ROWS: u16 = 4;
const MAX_ROWS: u16 = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    Connecting,
    Ready,
    Closed,
    Failed(String),
}

/// Owns a short-lived node-shell pod. Dropping it deletes the pod on a worker
/// thread, so closing the terminal pane is the inverse of opening it.
struct NodeShellCleanup {
    client: Arc<cairn_kube::client::KubeClient>,
    namespace: String,
    pod: String,
}

impl Drop for NodeShellCleanup {
    fn drop(&mut self) {
        let client = self.client.clone();
        let namespace = self.namespace.clone();
        let pod = self.pod.clone();
        std::thread::spawn(move || {
            let _ = client.delete_pod(&namespace, &pod);
        });
    }
}

pub struct TerminalView {
    #[allow(dead_code)]
    workbench: WeakEntity<Cairn>,
    #[allow(dead_code)]
    core: CoreContext,
    namespace: String,
    pod: String,
    container: Option<String>,
    /// Set for a node shell: the node whose pod this pane created and owns.
    node: Option<String>,
    /// Deletes the node-shell pod when the pane goes away.
    cleanup: Option<NodeShellCleanup>,
    /// Signals a background node-shell startup to stop waiting.
    cancelled: Arc<AtomicBool>,
    /// Node-shell image resolved for this cluster (per-cluster override or
    /// the global default) at pane creation.
    node_shell_image: String,
    /// Every container the pod currently declares, for the header switch.
    containers: Vec<String>,
    /// Bumped whenever the target container changes, so a late connection for
    /// the previous container cannot take over the pane.
    generation: u64,
    /// Transport of the live session (`websocket` or `spdy`), shown in the header.
    transport: &'static str,
    live: bool,
    client: Option<Arc<cairn_kube::client::KubeClient>>,
    focus: FocusHandle,
    session: Option<TerminalSession>,
    parser: Parser,
    state: State,
    note: Option<String>,
    started: bool,
    polling: bool,
    cols: u16,
    rows: u16,
    cell_width: f32,
    /// Terminal text size in logical pixels; zoomed with Ctrl+= / Ctrl+- / Ctrl+0.
    font_size: f32,
    bounds: Rc<Cell<Option<(f32, f32)>>>,
    scrolled: usize,
    cursor_on: bool,
}

impl TerminalView {
    pub fn new(
        workbench: WeakEntity<Cairn>,
        core: CoreContext,
        target: TerminalTarget,
        seed: PaneSeed,
        cx: &mut gpui_kit::Context<Self>,
    ) -> TerminalView {
        let (namespace, pod, container, node, containers) = match target {
            TerminalTarget::Pod {
                namespace,
                pod,
                container,
            } => {
                let containers = seed.pod_containers(&namespace, &pod);
                // An explicit container wins; otherwise default to the pod's
                // first declared container, as `kubectl exec` does.
                let container = container.or_else(|| containers.first().cloned());
                (namespace, pod, container, None, containers)
            }
            TerminalTarget::Node { node } => (
                cairn_kube::debug::NODE_SHELL_NAMESPACE.to_string(),
                cairn_kube::debug::node_shell_name(&node),
                Some(cairn_kube::debug::NODE_SHELL_CONTAINER.to_string()),
                Some(node),
                Vec::new(),
            ),
        };
        let client = seed
            .cluster
            .as_ref()
            .and_then(|cluster| cluster.client());
        let has_node = node.is_some();
        let node_shell_image = seed
            .cluster
            .as_ref()
            .map(|cluster| crate::prefs::cluster_node_shell_image(&cluster.info().name))
            .unwrap_or_else(crate::prefs::node_shell_image);
        let live = seed.is_live() && client.is_some();
        let parser = Parser::new(24, 80, SCROLLBACK);
        let view = TerminalView {
            workbench,
            core,
            namespace,
            pod,
            container,
            node,
            cleanup: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            node_shell_image,
            containers,
            generation: 0,
            transport: "websocket",
            live,
            client,
            focus: cx.focus_handle(),
            session: None,
            parser,
            state: if live {
                State::Connecting
            } else if has_node {
                State::Failed(
                    "A node shell needs a real cluster: the simulator has no nodes to schedule onto."
                        .into(),
                )
            } else {
                State::Failed(
                    "An interactive shell needs a real cluster: the simulated one has no exec endpoint."
                        .into(),
                )
            },
            note: None,
            started: false,
            polling: false,
            cols: 80,
            rows: 24,
            cell_width: 7.2,
            font_size: DEFAULT_FONT_SIZE,
            bounds: Rc::new(Cell::new(None)),
            scrolled: 0,
            cursor_on: true,
        };
        view.start_blink(cx);
        view.start_size_watch(cx);
        view
    }

    /// Connect once, on a worker: credential resolution, TLS and the WebSocket
    /// handshake all block.
    fn start(&mut self, cx: &mut gpui_kit::Context<Self>) {
        if !self.live {
            return;
        }
        let Some(client) = self.client.clone() else {
            self.state = State::Failed("This cluster has no HTTP client.".into());
            return;
        };
        let namespace = self.namespace.clone();
        let pod = self.pod.clone();
        let container = self.container.clone();
        let cols = self.cols;
        let rows = self.rows;
        self.state = State::Connecting;
        let generation = self.generation;
        let node = self.node.clone();
        let node_shell_image = self.node_shell_image.clone();
        let cancelled = self.cancelled.clone();
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if let Some(node) = node {
                        open_node_shell(
                            client,
                            &namespace,
                            &pod,
                            &node,
                            &node_shell_image,
                            cols,
                            rows,
                            &cancelled,
                        )
                    } else {
                        client
                            .open_terminal(&namespace, &pod, container.as_deref(), cols, rows)
                            .map(|session| (session, None))
                            .map_err(|error| format!("cannot open a shell: {error}"))
                    }
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.generation != generation {
                    // The operator picked another container while this
                    // handshake was in flight; drop the stale session.
                    return;
                }
                match result {
                    Ok((session, cleanup)) => {
                        this.transport = session.transport();
                        this.session = Some(session);
                        this.cleanup = cleanup;
                        this.state = State::Ready;
                        this.start_poll(cx);
                    }
                    Err(error) => {
                        this.state = State::Failed(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Reconnect to another container of the same pod. Dropping the old
    /// session closes its socket and joins the reader thread.
    fn select_container(&mut self, name: String, cx: &mut gpui_kit::Context<Self>) {
        if self.container.as_deref() == Some(name.as_str()) {
            return;
        }
        self.container = Some(name);
        self.session = None;
        self.parser = Parser::new(self.rows, self.cols, SCROLLBACK);
        self.scrolled = 0;
        self.cursor_on = true;
        self.note = None;
        self.generation = self.generation.wrapping_add(1);
        self.state = State::Connecting;
        self.start(cx);
        cx.notify();
    }

    /// Drain the session once per frame. A closed session is dropped here,
    /// which joins its reader thread.
    fn start_poll(&mut self, cx: &mut gpui_kit::Context<Self>) {
        if self.polling {
            return;
        }
        self.polling = true;
        cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                let alive = weak.update(cx, |this, cx| this.drain(cx));
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn drain(&mut self, cx: &mut gpui_kit::Context<Self>) -> bool {
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        let events = session.drain();
        if events.is_empty() {
            return true;
        }
        let mut closed = false;
        for event in events {
            match event {
                TerminalEvent::Output(bytes) => self.parser.process(&bytes),
                TerminalEvent::Status(text) => self.note = Some(text),
                TerminalEvent::Closed => closed = true,
            }
        }
        if closed {
            self.session = None;
            // A node shell exists only for this pane: once the session ends,
            // drop the cleanup guard so the pod is deleted.
            if self.node.is_some() {
                self.cleanup = None;
            }
            self.state = State::Closed;
        }
        cx.notify();
        !closed
    }

    fn start_blink(&self, cx: &mut gpui_kit::Context<Self>) {
        cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(530))
                    .await;
                let alive = weak.update(cx, |this, cx| {
                    if !matches!(this.state, State::Connecting | State::Ready) {
                        return false;
                    }
                    if this.session.is_some() {
                        this.cursor_on = !this.cursor_on;
                        cx.notify();
                    }
                    true
                });
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Apply the size the canvas reported. Runs on a timer rather than during
    /// paint: mutating the parser there would touch the entity being rendered.
    fn start_size_watch(&self, cx: &mut gpui_kit::Context<Self>) {
        cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let alive = weak.update(cx, |this, cx| this.resize_from_bounds(cx));
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Measure the grid from the painted bounds.
    fn resize_from_bounds(&mut self, cx: &mut gpui_kit::Context<Self>) {
        let Some((width, height)) = self.bounds.take() else {
            return;
        };
        let cell = self.cell_width.max(1.0);
        let cols = (((width - PADDING_X * 2.0) / cell).floor() as i64).clamp(
            i64::from(MIN_COLS),
            i64::from(MAX_COLS),
        ) as u16;
        let rows = (((height - PADDING_Y * 2.0) / row_height(self.font_size)).floor() as i64).clamp(
            i64::from(MIN_ROWS),
            i64::from(MAX_ROWS),
        ) as u16;
        if cols == self.cols && rows == self.rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.parser.set_size(rows, cols);
        if let Some(session) = &self.session {
            session.send(TerminalInput::Resize { cols, rows });
        }
        cx.notify();
    }

    fn key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        let keystroke = &event.keystroke;
        let modifiers = keystroke.modifiers;

        if (modifiers.control || modifiers.platform) && !modifiers.alt {
            if let Some(next) = zoom_font_size(self.font_size, keystroke.key.as_str()) {
                if (next - self.font_size).abs() > f32::EPSILON {
                    self.font_size = next;
                    cx.notify();
                }
                return;
            }
        }

        // Scrollback first: these never reach the remote program.
        if modifiers.shift && matches!(keystroke.key.as_str(), "pageup" | "pagedown") {
            let step = usize::from(self.rows / 2).max(1);
            if keystroke.key == "pageup" {
                // `set_scrollback` clamps to what actually exists.
                self.scrolled = self.scrolled.saturating_add(step);
            } else {
                self.scrolled = self.scrolled.saturating_sub(step);
            }
            self.parser.set_scrollback(self.scrolled);
            self.scrolled = self.parser.screen().scrollback();
            cx.notify();
            return;
        }

        // Copy the mouse selection. Plain Ctrl+C / Cmd+C belongs to the remote
        // program (SIGINT), so copying uses Ctrl+Shift+C on Windows/Linux and
        // Cmd+Shift+C on macOS.
        let copy = modifiers.shift && keystroke.key.eq_ignore_ascii_case("c")
            && (modifiers.control || modifiers.platform);
        if copy {
            self.copy_selection(window, cx);
            return;
        }

        // Paste. Ctrl+Shift+V everywhere, plus Cmd+V on macOS; plain Ctrl+V
        // stays available to the remote program.
        let paste = (modifiers.control && modifiers.shift && keystroke.key.eq_ignore_ascii_case("v"))
            || (modifiers.platform && keystroke.key.eq_ignore_ascii_case("v"));
        if paste {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let payload = encode_paste(&text, self.parser.screen().bracketed_paste());
                if !payload.is_empty() {
                    self.send_input(&payload, cx);
                }
            }
            return;
        }

        let application_cursor = self.parser.screen().application_cursor();
        let Some(bytes) = encode_key(
            &keystroke.key,
            keystroke.key_char.as_deref(),
            modifiers.control,
            modifiers.alt,
            modifiers.shift,
            application_cursor,
        ) else {
            return;
        };
        self.send_input(&bytes, cx);
    }

    /// Copy the current mouse selection, trimming the terminal's trailing
    /// cell padding from each line.
    fn copy_selection(&self, window: &mut Window, cx: &mut App) {
        let text = TextSelection::selected_text(window, cx);
        if text.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(clean_selection(&text)));
    }

    fn send_input(&mut self, bytes: &[u8], cx: &mut gpui_kit::Context<Self>) {
        if let Some(session) = &self.session {
            session.send(TerminalInput::Stdin(bytes.to_vec()));
            if self.scrolled != 0 {
                self.scrolled = 0;
                self.parser.set_scrollback(0);
            }
            self.cursor_on = true;
            cx.notify();
        }
    }

    fn state_label(&self, p: &cairn_ui::theme::Palette) -> (&'static str, Rgba) {
        match &self.state {
            State::Connecting => ("connecting", p.warning),
            State::Ready => ("live", p.success),
            State::Closed => ("closed", p.text_faint),
            State::Failed(_) => ("error", p.danger),
        }
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut gpui_kit::Context<Self>) -> AnyElement {
        if !self.started {
            self.started = true;
            self.start(cx);
        }

        let p = palette(cx);
        let font = Font {
            family: FONT_MONO.into(),
            ..Default::default()
        };
        let font_id = window.text_system().resolve_font(&font);
        self.cell_width = window
            .text_system()
            .em_advance(font_id, px(self.font_size))
            .map(f32::from)
            .unwrap_or(self.font_size * 0.6);

        self.parser.set_scrollback(self.scrolled);
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let cursor = screen.cursor_position();
        let cursor_visible =
            self.cursor_on && !screen.hide_cursor() && self.scrolled == 0 && self.session.is_some();

        let lines = render_terminal_lines(
            &self.parser,
            &p,
            cursor_visible,
            cursor,
            self.font_size,
        );

        let bounds = self.bounds.clone();
        // The canvas writes its bounds here; a small timer applied them in
        // `resize_from_bounds`. Neither `render` nor `cx.defer` can: at render
        // time the canvas has no size yet, and after the first paint there is no
        // second frame to read it in.

        let footer = match (&self.state, &self.note) {
            (State::Failed(reason), _) => reason.clone(),
            (_, Some(note)) => note.clone(),
            (State::Closed, None) => "session closed".to_string(),
            (State::Connecting, None) if self.node.is_some() => {
                "creating the node-shell pod…".to_string()
            }
            (State::Connecting, None) => "opening the shell…".to_string(),
            _ if self.node.is_some() => {
                "Drag to select · Ctrl+Shift+C copy · Ctrl+Shift+V paste · Ctrl+= / Ctrl+- zoom · closing the tab deletes the node-shell pod".to_string()
            }
            _ => "Drag to select · Ctrl+Shift+C copy · Ctrl+Shift+V paste · Ctrl+= / Ctrl+- zoom · Shift+PgUp/PgDn scrollback".to_string(),
        };

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .bg(p.bg)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .h(px(42.0))
                    .px(px(12.0))
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(p.border_soft)
                    .child(icon(IconName::SquareTerminal, 14.0, p.cyan))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .child(match &self.node {
                                        Some(node) => format!("node / {node}"),
                                        None => format!("{} / {}", self.namespace, self.pod),
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .font_family(FONT_MONO)
                                    .text_color(p.text_faint)
                                    .child(match (&self.node, &self.container) {
                                        (Some(_), _) => {
                                            format!(
                                                "node shell · {} · pty · {}",
                                                self.pod, self.transport
                                            )
                                        }
                                        (None, Some(container)) => {
                                            format!("{container} · pty · {}", self.transport)
                                        }
                                        (None, None) => format!("pty · {}", self.transport),
                                    }),
                            ),
                    )
                    .when(self.containers.len() > 1, |el| {
                        let active = self.container.clone();
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .children(self.containers.iter().enumerate().map(
                                    |(index, name)| {
                                        let selected = active.as_deref() == Some(name.as_str());
                                        let target = name.clone();
                                        div()
                                            .id(format!("term-container-{index}"))
                                            .occlude()
                                            .flex()
                                            .items_center()
                                            .h(px(20.0))
                                            .px(px(6.0))
                                            .rounded(px(4.0))
                                            .border_1()
                                            .border_color(if selected {
                                                p.accent
                                            } else {
                                                p.border
                                            })
                                            .when(selected, |el| el.bg(p.elevated))
                                            .cursor_pointer()
                                            .hover(|style| style.bg(p.hover))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    this.select_container(target.clone(), cx);
                                                }),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(9.5))
                                                    .text_color(if selected {
                                                        p.text
                                                    } else {
                                                        p.text_muted
                                                    })
                                                    .child(name.clone()),
                                            )
                                    },
                                )),
                        )
                    })
                    .child(div().flex_1())
                    .child({
                        let (label, color) = self.state_label(&p);
                        badge(label, color, None)
                    }),
            )
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .px(px(PADDING_X))
                    .py(px(PADDING_Y))
                    .font_family(FONT_MONO)
                    .text_size(px(self.font_size))
                    .line_height(px(row_height(self.font_size)))
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(Self::key_down))
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| {
                        // Focus without a re-render: a notify here would
                        // invalidate hitboxes mid-drag and break selection.
                        this.focus.focus(window, cx);
                    }))
                    .child(div().flex().flex_col().flex_1().children(lines))
                    .child(
                        canvas(
                            move |frame, _window, _cx| {
                                bounds.set(Some((
                                    f32::from(frame.size.width),
                                    f32::from(frame.size.height),
                                )));
                            },
                            |_frame, _state, _window, _cx| {},
                        )
                        .absolute()
                        .inset_0(),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .h(px(26.0))
                    .px(px(12.0))
                    .flex_shrink_0()
                    .border_t_1()
                    .border_color(p.border)
                    .text_size(px(9.5))
                    .text_color(if matches!(self.state, State::Failed(_)) {
                        p.danger
                    } else {
                        p.text_faint
                    })
                    .child(footer),
            )
            .into_any_element()
    }
}

impl Drop for TerminalView {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
        // `cleanup` (when present) deletes the node-shell pod as it drops.
    }
}

/// Create a privileged node-shell pod, wait for it to run, then exec into it.
/// The returned cleanup guard deletes the pod when dropped; any failure after
/// creation drops the guard, so a failed attempt does not leak a pod.
fn open_node_shell(
    client: Arc<cairn_kube::client::KubeClient>,
    namespace: &str,
    pod: &str,
    node: &str,
    image: &str,
    cols: u16,
    rows: u16,
    cancelled: &AtomicBool,
) -> Result<(TerminalSession, Option<NodeShellCleanup>), String> {
    use cairn_kube::debug;
    let cleanup = NodeShellCleanup {
        client: client.clone(),
        namespace: namespace.to_string(),
        pod: pod.to_string(),
    };
    if cancelled.load(Ordering::SeqCst) {
        return Err("node shell cancelled".into());
    }
    let body = debug::node_shell_pod(node, namespace, pod, image)?;
    client
        .create_pod(namespace, &body)
        .map_err(|error| format!("cannot create the node shell pod: {error}"))?;

    let mut problem = String::from("still pending");
    let mut running = false;
    for _ in 0..90 {
        if cancelled.load(Ordering::SeqCst) {
            return Err("node shell cancelled".into());
        }
        match client.pod(namespace, pod) {
            Ok(current) => match debug::node_shell_ready(&current) {
                Ok(true) => {
                    running = true;
                    break;
                }
                Ok(false) => problem = debug::pod_problem(&current),
                Err(error) => return Err(error),
            },
            Err(error) => problem = error.to_string(),
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    if !running {
        return Err(format!(
            "the node shell pod did not start within 45 s ({problem})"
        ));
    }
    let session = client
        .open_terminal(namespace, pod, Some(debug::NODE_SHELL_CONTAINER), cols, rows)
        .map_err(|error| format!("node shell pod is running but exec failed: {error}"))?;
    Ok((session, Some(cleanup)))
}

/// Build one terminal row's text and style ranges. A single text run per row
/// keeps selection hit-testing precise and avoids splitting the line into many
/// separate participants; style, background and cursor inversion ride on
/// [`HighlightStyle`] ranges instead.
fn terminal_row(
    screen: &vt100::Screen,
    row: u16,
    cols: u16,
    p: &cairn_ui::theme::Palette,
    cursor_visible: bool,
    cursor: (u16, u16),
) -> (String, Vec<(std::ops::Range<usize>, HighlightStyle)>) {
    let mut text = String::new();
    let mut highlights: Vec<(std::ops::Range<usize>, HighlightStyle)> = Vec::new();
    for col in 0..cols {
        let Some(cell) = screen.cell(row, col) else {
            continue;
        };
        if cell.is_wide_continuation() {
            continue;
        }
        let mut fg = cell_color(cell.fgcolor(), p, true);
        let mut bg = cell_color(cell.bgcolor(), p, false);
        if cell.inverse() {
            std::mem::swap(&mut fg, &mut bg);
        }
        if cursor_visible && cursor == (row, col) {
            std::mem::swap(&mut fg, &mut bg);
        }
        let contents = cell.contents();
        let piece = if contents.is_empty() {
            " ".to_string()
        } else {
            contents
        };
        let start = text.len();
        text.push_str(&piece);
        let end = text.len();
        let style = HighlightStyle {
            color: Some(fg.into()),
            background_color: (bg != p.bg).then(|| bg.into()),
            font_weight: cell.bold().then_some(gpui_kit::FontWeight::SEMIBOLD),
            ..Default::default()
        };
        match highlights.last_mut() {
            Some((range, previous)) if range.end == start && *previous == style => {
                range.end = end;
            }
            _ => highlights.push((start..end, style)),
        }
    }
    if text.is_empty() {
        text.push(' ');
    }
    (text, highlights)
}

/// Paint the VT screen as one selectable line per terminal row. Kept as a free
/// function so the row contract can be tested without a window.
fn render_terminal_lines(
    parser: &Parser,
    p: &cairn_ui::theme::Palette,
    cursor_visible: bool,
    cursor: (u16, u16),
    font_size: f32,
) -> Vec<AnyElement> {
    let screen = parser.screen();
    let (rows, cols) = screen.size();
    let mut lines: Vec<AnyElement> = Vec::with_capacity(usize::from(rows));
    for row in 0..rows {
        let (text, highlights) = terminal_row(screen, row, cols, p, cursor_visible, cursor);
        let style = TextStyleRefinement {
            color: Some(p.text.into()),
            font_family: Some(FONT_MONO.into()),
            font_size: Some(px(font_size).into()),
            ..Default::default()
        };
        lines.push(
            div()
                .flex()
                .flex_row()
                .items_center()
                .h(px(row_height(font_size)))
                .w_full()
                .flex_shrink_0()
                .child(
                    SelectableText::new(
                        SharedString::from(format!("term-row-{row}")),
                        SharedString::from(text),
                    )
                    .document_order(SELECTION_BASE + u64::from(row) + 1)
                    .text_style(style)
                    .highlights(highlights)
                    .selection_color(p.accent.opacity(0.35).into()),
                )
                .into_any_element(),
        );
    }
    lines
}

/// Drop the terminal's trailing cell padding without collapsing blank lines.
fn clean_selection(text: &str) -> String {
    text.lines()
        .map(|line| line.trim_end())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The subset of ANSI that a terminal user actually produces. Returning `None`
/// means "this keystroke is not input", so modifier-only keys and shortcuts the
/// pane does not implement do not spam the shell.
fn encode_key(
    key: &str,
    key_char: Option<&str>,
    control: bool,
    alt: bool,
    shift: bool,
    application_cursor: bool,
) -> Option<Vec<u8>> {
    let mut prefix = Vec::new();
    if alt {
        prefix.push(0x1b);
    }

    let special: Option<&[u8]> = match key {
        "enter" => Some(b"\r"),
        "tab" if shift => Some(b"\x1b[Z"),
        "tab" => Some(b"\t"),
        "backspace" => Some(b"\x7f"),
        "escape" => Some(b"\x1b"),
        "up" => Some(if application_cursor { b"\x1bOA" } else { b"\x1b[A" }),
        "down" => Some(if application_cursor { b"\x1bOB" } else { b"\x1b[B" }),
        "right" => Some(if application_cursor { b"\x1bOC" } else { b"\x1b[C" }),
        "left" => Some(if application_cursor { b"\x1bOD" } else { b"\x1b[D" }),
        "home" => Some(if application_cursor { b"\x1bOH" } else { b"\x1b[H" }),
        "end" => Some(if application_cursor { b"\x1bOF" } else { b"\x1b[F" }),
        "pageup" => Some(b"\x1b[5~"),
        "pagedown" => Some(b"\x1b[6~"),
        "delete" => Some(b"\x1b[3~"),
        "insert" => Some(b"\x1b[2~"),
        "f1" => Some(b"\x1bOP"),
        "f2" => Some(b"\x1bOQ"),
        "f3" => Some(b"\x1bOR"),
        "f4" => Some(b"\x1bOS"),
        "f5" => Some(b"\x1b[15~"),
        "f6" => Some(b"\x1b[17~"),
        "f7" => Some(b"\x1b[18~"),
        "f8" => Some(b"\x1b[19~"),
        "f9" => Some(b"\x1b[20~"),
        "f10" => Some(b"\x1b[21~"),
        "f11" => Some(b"\x1b[23~"),
        "f12" => Some(b"\x1b[24~"),
        _ => None,
    };
    if let Some(sequence) = special {
        let mut bytes = prefix.clone();
        bytes.extend_from_slice(sequence);
        return Some(bytes);
    }

    if control {
        // With Ctrl held the character may not be reported as text, so fall
        // back to the key name for this branch only.
        let typed = key_char
            .and_then(|text| text.chars().next())
            .or_else(|| {
                let mut chars = key.chars();
                match (chars.next(), chars.next()) {
                    (Some(letter), None) => Some(letter),
                    _ => None,
                }
            })?;
        let lower = typed.to_ascii_lowercase();
        let code = match lower {
            'a'..='z' => Some((lower as u8) - b'a' + 1),
            ' ' | '2' => Some(0),
            '[' | '3' => Some(0x1b),
            '\\' | '4' => Some(0x1c),
            ']' | '5' => Some(0x1d),
            '6' => Some(0x1e),
            '^' | '7' | '_' | '8' | '/' => Some(0x1f),
            _ => None,
        };
        if let Some(code) = code {
            let mut bytes = prefix;
            bytes.push(code);
            return Some(bytes);
        }
        return None;
    }

    // Printable input comes from `key_char` only. A named key with no character
    // ("shift", "control", "capslock") must not be sent as its first letter.
    let typed = key_char.and_then(|text| text.chars().next())?;
    if typed.is_control() {
        return None;
    }
    let mut bytes = prefix;
    let mut buffer = [0u8; 4];
    bytes.extend_from_slice(typed.encode_utf8(&mut buffer).as_bytes());
    Some(bytes)
}

/// Bracketed paste keeps a pasted multi-line command from being executed line
/// by line by the shell's line editor.
fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len() + 16);
    if bracketed {
        bytes.extend_from_slice(b"\x1b[200~");
    }
    // A terminal receives CR for Enter, not LF; a pasted \n would otherwise be
    // treated as a literal control character by a raw-mode program.
    for ch in text.chars() {
        if ch == '\n' {
            bytes.push(b'\r');
        } else if ch == '\r' || ch == '\t' || !ch.is_control() {
            let mut buffer = [0u8; 4];
            bytes.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
        }
    }
    if bracketed {
        bytes.extend_from_slice(b"\x1b[201~");
    }
    bytes
}

/// vt100 colours are either the terminal default, one of 256 palette indices,
/// or a direct RGB triple. The indexed half uses the standard xterm cube, so a
/// theme change does not turn a program's colours into mush.
fn cell_color(color: Color, p: &cairn_ui::theme::Palette, foreground: bool) -> Rgba {
    match color {
        Color::Default => {
            if foreground {
                p.text
            } else {
                p.bg
            }
        }
        Color::Idx(index) => ansi_index(index, p),
        Color::Rgb(red, green, blue) => rgb(u32::from(red) << 16 | u32::from(green) << 8 | u32::from(blue)),
    }
}

fn ansi_index(index: u8, p: &cairn_ui::theme::Palette) -> Rgba {
    match index {
        0 => p.bg,
        1 => p.danger,
        2 => p.success,
        3 => p.warning,
        4 => p.info,
        5 => p.purple,
        6 => p.cyan,
        7 => p.text,
        8 => p.text_faint,
        9 => p.orange,
        10..=15 => {
            // Bright variants: reuse the theme's accent family so both themes
            // stay coherent rather than inventing a second palette.
            match index {
                10 => p.success,
                11 => p.warning,
                12 => p.info,
                13 => p.purple,
                14 => p.cyan,
                _ => p.text,
            }
        }
        16..=231 => {
            let cube = index - 16;
            let steps = [0u8, 95, 135, 175, 215, 255];
            let red = steps[usize::from(cube / 36)];
            let green = steps[usize::from((cube % 36) / 6)];
            let blue = steps[usize::from(cube % 6)];
            rgb(u32::from(red) << 16 | u32::from(green) << 8 | u32::from(blue))
        }
        _ => {
            let level = 8 + (u32::from(index) - 232) * 10;
            rgb(level << 16 | level << 8 | level)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{clean_selection, encode_key, encode_paste, row_height, terminal_row, zoom_font_size};
    use vt100::Parser;

    #[test]
    fn terminal_rows_keep_cell_styles_and_column_padding() {
        let mut parser = Parser::new(2, 10, 0);
        parser.process(b"\x1b[31mERR\x1b[0m ok");
        let p = cairn_ui::theme::Palette::dark();
        let (text, highlights) = terminal_row(parser.screen(), 0, 10, &p, false, (0, 0));
        assert_eq!(text, "ERR ok    ");
        assert_eq!(highlights.first().unwrap().0, 0..3);
        assert_eq!(highlights.first().unwrap().1.color, Some(p.danger.into()));
        let (rest_range, rest_style) = &highlights[1];
        assert_eq!(&text[rest_range.clone()], " ok    ");
        assert_eq!(rest_style.color, Some(p.text.into()));
        assert_eq!(rest_range.end, text.len());
    }

    #[test]
    fn terminal_rows_invert_the_cursor_cell() {
        let mut parser = Parser::new(2, 10, 0);
        parser.process(b"hi");
        let p = cairn_ui::theme::Palette::dark();
        let (text, highlights) = terminal_row(parser.screen(), 0, 10, &p, true, (0, 2));
        assert_eq!(&text[2..3], " ");
        let (range, style) = highlights
            .iter()
            .find(|(range, _)| range.start == 2)
            .expect("cursor cell has a highlight");
        assert!(range.contains(&2));
        assert_eq!(style.background_color, Some(p.text.into()));
        assert_eq!(style.color, Some(p.bg.into()));
    }

    #[test]
    fn copied_selection_drops_cell_padding_but_keeps_blank_lines() {
        assert_eq!(clean_selection("ls -la      \n\n  README.md   \n"), "ls -la\n\n  README.md");
    }

    #[test]
    fn keys_become_the_terminal_sequences_programs_expect() {
        assert_eq!(encode_key("enter", None, false, false, false, false), Some(b"\r".to_vec()));
        assert_eq!(
            encode_key("backspace", None, false, false, false, false),
            Some(vec![0x7f])
        );
        assert_eq!(
            encode_key("up", None, false, false, false, false),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_key("up", None, false, false, false, true),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(encode_key("f5", None, false, false, false, false), Some(b"\x1b[15~".to_vec()));
    }

    #[test]
    fn control_letters_map_to_their_ascii_control_codes() {
        assert_eq!(encode_key("c", Some("c"), true, false, false, false), Some(vec![3]));
        assert_eq!(encode_key("d", Some("d"), true, false, false, false), Some(vec![4]));
        assert_eq!(encode_key("space", Some(" "), true, false, false, false), Some(vec![0]));
    }

    #[test]
    fn alt_prefixes_and_shift_tab_are_sent() {
        assert_eq!(
            encode_key("b", Some("b"), false, true, false, false),
            Some(b"\x1bb".to_vec())
        );
        assert_eq!(
            encode_key("tab", None, false, false, true, false),
            Some(b"\x1b[Z".to_vec())
        );
    }

    #[test]
    fn modifier_only_keys_are_not_input() {
        assert_eq!(encode_key("shift", None, false, false, true, false), None);
        assert_eq!(encode_key("control", None, true, false, false, false), None);
    }

    #[test]
    fn paste_uses_cr_and_wraps_when_the_program_asked_for_it() {
        assert_eq!(encode_paste("ls\npwd", false), b"ls\rpwd".to_vec());
        assert_eq!(
            encode_paste("ls", true),
            b"\x1b[200~ls\x1b[201~".to_vec()
        );
    }

    #[test]
    fn zoom_shortcuts_change_size_inside_bounds_and_reset() {
        assert_eq!(zoom_font_size(12.0, "="), Some(13.0));
        assert_eq!(zoom_font_size(12.0, "+"), Some(13.0));
        assert_eq!(zoom_font_size(12.0, "-"), Some(11.0));
        assert_eq!(zoom_font_size(24.0, "="), Some(24.0));
        assert_eq!(zoom_font_size(8.0, "-"), Some(8.0));
        assert_eq!(zoom_font_size(17.0, "0"), Some(12.0));
        assert_eq!(zoom_font_size(12.0, "c"), None);
        assert_eq!(row_height(12.0), 16.0);
        assert_eq!(row_height(18.0), 24.0);
    }
}
