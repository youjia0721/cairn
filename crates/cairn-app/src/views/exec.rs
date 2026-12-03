//! Running commands inside a pod.
//!
//! The Kubernetes exec protocol is SPDY (or WebSocket) with multiple multiplexed
//! channels; implementing it here would mean a stream multiplexer under time
//! pressure, and an untestable one at that — this machine has no cluster to try
//! it against. So the pane delegates to `kubectl exec` when kubectl is present
//! and a real connection is attached, and otherwise runs against the simulator.
//!
//! What this pane is *not*: a PTY. There is no cursor addressing, no full-screen
//! application support. Commands run one at a time through `sh -c` and stream
//! their output, which covers `ls`, `env`, `cat`, `ps`, `curl`, `df` — the reasons
//! people exec into a pod in the first place.

use std::time::Instant;

use cairn_core::Context as CoreContext;
use cairn_ui::theme::{FONT_MONO, palette};
use cairn_ui::widget::code::{LogLevel, LogLine, log_view};
use cairn_ui::widget::{badge, icon, icon_button, TextBox};
use gpui_kit::{
    AnyElement, App, Entity, Render, UniformListScrollHandle, WeakEntity, Window, div, prelude::*,
    px,
};
use gpui_kit::assets::IconName;

use crate::app::Cairn;

pub struct ExecView {
    workbench: WeakEntity<Cairn>,
    #[allow(dead_code)]
    core: CoreContext,
    namespace: String,
    pod: String,
    input: Entity<TextBox>,
    lines: Vec<LogLine>,
    scroll: UniformListScrollHandle,
    running: bool,
    history: Vec<String>,
    started: Instant,
    /// A command requested at construction time, run on the first frame. Doing
    /// it in `new` would read the workbench while it is still being created.
    pending: Option<String>,
}

impl ExecView {
    pub fn new(
        workbench: WeakEntity<Cairn>,
        core: CoreContext,
        namespace: String,
        pod: String,
        cx: &mut gpui_kit::Context<Self>,
    ) -> ExecView {
        let input = cx.new(|cx| TextBox::new("command, e.g. ls -la /app", cx).monospace(true));
        let weak = cx.entity().downgrade();
        let weak_submit = weak.clone();
        input.update(cx, |text_box, _| {
            text_box.set_on_change(Box::new(move |_, _, cx| {
                let _ = weak.update(cx, |_, cx| cx.notify());
            }));
            text_box.set_on_submit(Box::new(move |text, _window, cx| {
                let command = text.trim().to_string();
                if command.is_empty() {
                    return;
                }
                // The text box is still leased while it dispatches this, and
                // `submit` clears it. Updating an entity from inside its own
                // callback is a double-lease panic, and a panic raised here
                // aborts the process instead of unwinding to the window loop.
                let weak = weak_submit.clone();
                cx.defer(move |cx| {
                    let _ = weak.update(cx, move |this, cx| {
                        this.submit(command, cx);
                    });
                });
            }));
        });

        let mut view = ExecView {
            workbench,
            core,
            namespace,
            pod,
            input,
            lines: Vec::new(),
            scroll: UniformListScrollHandle::new(),
            running: false,
            history: Vec::new(),
            started: Instant::now(),
            pending: std::env::var("CAIRN_EXEC_RUN").ok(),
        };
        view.push(LogLevel::Info, format!("connected to {}", view.pod.clone()));
        view.push(
            LogLevel::Debug,
            "type a command and press Enter · `help` lists the built-ins".to_string(),
        );
        view
    }

    fn push(&mut self, level: LogLevel, text: String) {
        self.lines.push(LogLine { text, level });
        if self.lines.len() > 2000 {
            self.lines.drain(0..500);
        }
    }

    fn is_live(&self, cx: &App) -> Option<String> {
        let wb = self.workbench.upgrade()?;
        let state = wb.read(cx);
        let cluster = state.cluster()?;
        cluster.client()?;
        Some(cluster.info().name.clone())
    }

    fn submit(&mut self, command: String, cx: &mut gpui_kit::Context<Self>) {
        crate::startup::note(format!("exec {} in {}", command, self.pod));
        self.push(LogLevel::Info, format!("$ {command}"));
        self.history.push(command.clone());
        self.input.update(cx, |input, cx| input.clear(cx));
        self.running = true;
        cx.notify();

        let workbench = self.workbench.clone();
        let entity = cx.entity().downgrade();
        let namespace = self.namespace.clone();
        let pod = self.pod.clone();
        let context = self.is_live(cx);

        cx.spawn(async move |_, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match context {
                        Some(context) => run_kubectl_exec(&context, &namespace, &pod, &command),
                        None => Ok(run_simulated(&pod, &command)),
                    }
                })
                .await;

            let _ = entity.update(cx, |this, cx| {
                this.running = false;
                match result {
                    Ok(lines) => {
                        for line in lines {
                            this.push(line.0, line.1);
                        }
                    }
                    Err(error) => this.push(LogLevel::Error, error),
                }
                cx.notify();
            });
            let _ = workbench;
        })
        .detach();
    }
}

impl Render for ExecView {
    fn render(&mut self, _window: &mut Window, cx: &mut gpui_kit::Context<Self>) -> AnyElement {
        // `CAIRN_EXEC_RUN` makes the pane demonstrable (and screenshotable)
        // without a human at the keyboard.
        if let Some(command) = self.pending.take() {
            self.submit(command, cx);
        }
        let p = palette(cx);
        let live = self.is_live(cx);
        let backend = match &live {
            Some(context) => format!("kubectl exec · context {context}"),
            None => "simulator · no cluster attached".to_string(),
        };
        let running = self.running;
        let body = log_view(cx, "exec-body", &self.lines, self.scroll.clone());

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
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
                            .gap(px(0.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .child(format!("{} / {}", self.namespace, self.pod)),
                            )
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .font_family(FONT_MONO)
                                    .text_color(p.text_faint)
                                    .child(backend),
                            ),
                    )
                    .child(div().flex_1())
                    .when(running, |el| el.child(badge("running", p.warning, None)))
                    .child(icon_button(
                        "clear-exec",
                        IconName::Eraser,
                        "Clear",
                        p.text_muted,
                        cx.listener(|this, _, _, cx| {
                            this.lines.clear();
                            cx.notify();
                        }),
                    )),
            )
            .child(div().flex().flex_col().flex_1().min_h_0().child(body))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(10.0))
                    .py(px(8.0))
                    .border_t_1()
                    .border_color(p.border)
                    .bg(p.panel)
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_family(FONT_MONO)
                            .text_color(p.success)
                            .child("$"),
                    )
                    .child(div().flex_1().child(self.input.clone()))
                    .child(
                        div()
                            .id("exec-history")
                            .text_size(px(9.5))
                            .text_color(p.text_faint)
                            .child(format!("{} commands", self.history.len())),
                    ),
            )
            .into_any_element()
    }
}

/// Run one command through the local kubectl, which speaks the real exec
/// protocol and knows the kubeconfig the same way Cairn does.
fn run_kubectl_exec(
    context: &str,
    namespace: &str,
    pod: &str,
    command: &str,
) -> Result<Vec<(LogLevel, String)>, String> {
    let output = std::process::Command::new("kubectl")
        .args([
            "--context",
            context,
            "-n",
            namespace,
            "exec",
            pod,
            "--",
            "sh",
            "-c",
            command,
        ])
        .output()
        .map_err(|error| format!("cannot run kubectl: {error} (is it on PATH?)"))?;

    let mut lines = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        lines.push((LogLevel::Info, line.to_string()));
    }
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        lines.push((LogLevel::Warn, line.to_string()));
    }
    if !output.status.success() {
        lines.push((
            LogLevel::Error,
            format!(
                "command exited with {}",
                output
                    .status
                    .code()
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "no status".into())
            ),
        ));
    }
    if lines.is_empty() {
        lines.push((LogLevel::Debug, "(no output)".to_string()));
    }
    Ok(lines)
}

/// Stand-in for a pod's shell, so the pane is explorable without a cluster.
fn run_simulated(pod: &str, command: &str) -> Vec<(LogLevel, String)> {
    let parts: Vec<&str> = command.split_whitespace().collect();
    let head = parts.first().copied().unwrap_or("");
    match head {
        "help" => vec![
            (LogLevel::Debug, "built-ins: ls, cat, env, ps, uptime, uname, date, clear, help".into()),
            (LogLevel::Debug, "with a live cluster attached, anything the shell in the pod has".into()),
        ],
        "ls" => vec![
            (LogLevel::Info, "app  bin  etc  healthz  logs  tmp".into()),
        ],
        "cat" => match parts.get(1).copied() {
            Some("/etc/os-release") => vec![
                (LogLevel::Info, "NAME=\"Alpine Linux\"".into()),
                (LogLevel::Info, "VERSION=\"3.20.3\"".into()),
            ],
            Some(path) if path.starts_with("/app") => vec![(
                LogLevel::Info,
                "#!/bin/sh\nexec /app/server --config /etc/app/config.yaml".into(),
            )],
            Some(path) => vec![(LogLevel::Warn, format!("cat: {path}: No such file or directory"))],
            None => vec![(LogLevel::Warn, "usage: cat <file>".into())],
        },
        "env" => vec![
            (LogLevel::Info, format!("HOSTNAME={pod}")),
            (LogLevel::Info, "POD_NAMESPACE=payments".into()),
            (LogLevel::Info, "LOG_LEVEL=info".into()),
            (LogLevel::Info, "PATH=/usr/local/bin:/usr/bin:/bin".into()),
        ],
        "ps" => vec![
            (LogLevel::Info, "PID   USER     TIME  COMMAND".into()),
            (LogLevel::Info, "    1 root     0:12  /app/server --config /etc/app/config.yaml".into()),
        ],
        "uptime" => vec![(LogLevel::Info, " 07:12:04 up 21 days,  3:14,  load average: 0.42, 0.38, 0.31".into())],
        "uname" => vec![(LogLevel::Info, "Linux {} 6.8.0 aarch64 GNU/Linux".into())],
        "date" => vec![(LogLevel::Info, cairn_kube::object::rfc3339_now())],
        "clear" => vec![],
        "" => vec![],
        other => vec![(
            LogLevel::Error,
            format!("sh: {other}: not found (no cluster attached — this is the simulator)"),
        )],
    }
}
