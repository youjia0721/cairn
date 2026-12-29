//! Settings: appearance, cluster source, detected kubeconfigs, shortcuts.
use cairn_ui::theme::px;

use cairn_core::Context as CoreContext;
use cairn_ui::theme::{Mode, RADIUS, Theme, palette};
use cairn_ui::widget::{TextBox, badge, button, divider, dot, icon, section_title};
use gpui_kit::{
    AnyElement, Entity, MouseButton, PathPromptOptions, Render, WeakEntity, Window, div,
    prelude::*, };
use gpui_kit::assets::IconName;

use crate::app::Cairn;

/// What the Settings → Updates section is doing. The state lives in the view
/// because a check or a download outlives a single frame.
#[derive(Clone)]
enum UpdateState {
    Idle,
    Checking,
    Checked(crate::update::CheckResult),
    Downloading(String),
    Prepared(crate::update::PreparedUpdate),
    Error(String),
}

pub struct SettingsView {
    workbench: WeakEntity<Cairn>,
    #[allow(dead_code)]
    core: CoreContext,
    contexts: Vec<cairn_kube::kubeconfig::KubeContext>,
    /// Kubeconfig files that could not be read completely. Without these the
    /// page says "0 contexts detected" and looks like the machine has no
    /// kubeconfig at all.
    errors: Vec<String>,
    /// Prometheus endpoint for the metrics provider, or empty for discovery
    /// and then the built-in metrics-server source.
    metrics_url: Entity<TextBox>,
    /// Image prefilled in the ephemeral debug container prompt.
    debug_image: Entity<TextBox>,
    /// Image used for node-shell pods.
    node_shell_image: Entity<TextBox>,
    /// Extra kubeconfig files, mirrored from the preferences store.
    files: Vec<String>,
    file_input: Entity<TextBox>,
    /// One alias editor per discovered context, keyed by context name.
    alias_inputs: Vec<(String, Entity<TextBox>)>,
    update_channel: crate::update::Channel,
    update_check_on_startup: bool,
    update_state: UpdateState,
}

impl SettingsView {
    pub fn new(
        workbench: WeakEntity<Cairn>,
        core: CoreContext,
        cx: &mut gpui_kit::Context<Self>,
    ) -> SettingsView {
        let discovery = cairn_kube::kubeconfig::discover_report();
        let file_input = cx.new(|cx| TextBox::new("path to a kubeconfig file", cx).monospace(true));
        let metrics_url = cx.new(|cx| {
            let mut input = TextBox::new("http://localhost:9090", cx).monospace(true);
            if let Some(url) = crate::prefs::prometheus_url() {
                input.set_text(url, cx);
            }
            input
        });
        let debug_image = cx.new(|cx| {
            let mut input = TextBox::new("busybox:1.36", cx).monospace(true);
            input.set_text(crate::prefs::debug_image(), cx);
            input
        });
        let node_shell_image = cx.new(|cx| {
            let mut input = TextBox::new("nicolaka/netshoot:latest", cx).monospace(true);
            input.set_text(crate::prefs::node_shell_image(), cx);
            input
        });
        let alias_inputs = discovery
            .contexts
            .iter()
            .map(|context| {
                (
                    context.name.clone(),
                    alias_input(workbench.clone(), &context.name, cx),
                )
            })
            .collect();
        let docs = crate::prefs::kubeconfig_files();
        SettingsView {
            workbench,
            core,
            contexts: discovery.contexts,
            errors: discovery.errors,
            metrics_url,
            debug_image,
            node_shell_image,
            files: docs,
            file_input,
            alias_inputs,
            update_channel: crate::update::Channel::from_id(&crate::prefs::update_channel()),
            update_check_on_startup: crate::prefs::update_check_on_startup(),
            update_state: UpdateState::Idle,
        }
    }

    fn check_updates(&mut self, cx: &mut gpui_kit::Context<Self>) {
        if matches!(
            self.update_state,
            UpdateState::Checking | UpdateState::Downloading(_)
        ) {
            return;
        }
        self.update_state = UpdateState::Checking;
        cx.notify();
        let channel = self.update_channel;
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::update::check(channel) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.update_state = match result {
                    Ok(check) => UpdateState::Checked(check),
                    Err(error) => UpdateState::Error(error),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn install_update(
        &mut self,
        release: crate::update::ReleaseInfo,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        if matches!(
            self.update_state,
            UpdateState::Downloading(_) | UpdateState::Prepared(_)
        ) {
            return;
        }
        self.update_state = UpdateState::Downloading(release.version.clone());
        cx.notify();
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::update::prepare(&release) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.update_state = match result {
                    Ok(prepared) => UpdateState::Prepared(prepared),
                    Err(error) => UpdateState::Error(error),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn launch_prepared(&mut self, cx: &mut gpui_kit::Context<Self>) {
        let UpdateState::Prepared(prepared) = &self.update_state else {
            return;
        };
        let version = prepared.version.clone();
        match crate::update::launch(prepared) {
            Ok(()) => {
                #[cfg(windows)]
                {
                    // The installer was verified and started with /VERYSILENT;
                    // release the files it is about to replace.
                    self.update_state = UpdateState::Error(format!(
                        "Cairn {version} installer started. Cairn is closing so the update can finish."
                    ));
                    cx.notify();
                    cx.defer(|cx| cx.quit());
                }
                #[cfg(target_os = "macos")]
                {
                    self.update_state = UpdateState::Error(format!(
                        "Cairn {version} disk image opened. Drag Cairn into Applications, then relaunch."
                    ));
                    cx.notify();
                }
                #[cfg(not(any(windows, target_os = "macos")))]
                {
                    let _ = version;
                }
            }
            Err(error) => {
                self.update_state = UpdateState::Error(error);
                cx.notify();
            }
        }
    }

    fn update_section(
        &self,
        p: cairn_ui::theme::Palette,
        cx: &mut gpui_kit::Context<Self>,
    ) -> AnyElement {
        let current = env!("CARGO_PKG_VERSION");
        let mut rows: Vec<AnyElement> = Vec::new();
        rows.push(
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(section_title("Updates"))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(p.text_muted)
                        .child(format!(
                            "Running Cairn v{current}. Update checks read public GitHub release \
                             metadata only; downloads are verified against the release's SHA-256 \
                             checksums before anything runs."
                        )),
                )
                .into_any_element(),
        );

        let channel_label = |channel: crate::update::Channel, active: bool, cx: &mut gpui_kit::Context<SettingsView>| {
            let id = if channel == crate::update::Channel::Beta {
                "update-channel-beta"
            } else {
                "update-channel-stable"
            };
            div()
                .id(id)
                .px(px(10.0))
                .py(px(4.0))
                .rounded(px(5.0))
                .border_1()
                .border_color(if active { p.accent } else { p.border })
                .when(active, |el| el.bg(p.accent_soft))
                .cursor_pointer()
                .hover(|style| style.opacity(0.85))
                .text_size(px(10.5))
                .text_color(if active { p.accent } else { p.text_muted })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.update_channel = channel;
                        crate::prefs::set_update_channel(channel.id());
                        this.update_state = UpdateState::Idle;
                        cx.notify();
                    }),
                )
                .child(channel.label())
                .into_any_element()
        };
        let startup_toggle = self.update_check_on_startup;
        rows.push(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(p.text_muted)
                        .child("Channel"),
                )
                .child(channel_label(crate::update::Channel::Stable, self.update_channel == crate::update::Channel::Stable, cx))
                .child(channel_label(crate::update::Channel::Beta, self.update_channel == crate::update::Channel::Beta, cx))
                .child(div().flex_1())
                .child(
                    div()
                        .id("update-startup-toggle")
                        .px(px(9.0))
                        .py(px(4.0))
                        .rounded(px(5.0))
                        .border_1()
                        .border_color(p.border)
                        .cursor_pointer()
                        .hover(|style| style.bg(p.hover))
                        .text_size(px(10.5))
                        .text_color(if startup_toggle { p.success } else { p.text_faint })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.update_check_on_startup = !this.update_check_on_startup;
                                crate::prefs::set_update_check_on_startup(this.update_check_on_startup);
                                cx.notify();
                            }),
                        )
                        .child(format!(
                            "Check at startup · {}",
                            if startup_toggle { "on" } else { "off" }
                        )),
                )
                .into_any_element(),
        );

        let busy = matches!(
            self.update_state,
            UpdateState::Checking | UpdateState::Downloading(_)
        );
        rows.push(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(update_button(
                    "update-check-now",
                    if busy { "Checking…" } else { "Check now" },
                    false,
                    p,
                    cx.listener(|this, _, _, cx| {
                        if matches!(this.update_state, UpdateState::Idle | UpdateState::Error(_) | UpdateState::Checked(_)) {
                            this.check_updates(cx);
                        }
                    }),
                ))
                .into_any_element(),
        );

        match &self.update_state {
            UpdateState::Idle => {}
            UpdateState::Checking => rows.push(
                div()
                    .text_size(px(10.5))
                    .text_color(p.text_muted)
                    .child(format!(
                        "Checking the {} channel…",
                        self.update_channel.label()
                    ))
                    .into_any_element(),
            ),
            UpdateState::Error(error) => rows.push(
                div()
                    .text_size(px(10.5))
                    .text_color(p.danger)
                    .child(error.clone())
                    .into_any_element(),
            ),
            UpdateState::Downloading(version) => rows.push(
                div()
                    .text_size(px(10.5))
                    .text_color(p.text_muted)
                    .child(format!(
                        "Downloading the v{version} installer and verifying its SHA-256…"
                    ))
                    .into_any_element(),
            ),
            UpdateState::Prepared(prepared) => {
                rows.push(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(p.success)
                                .child(format!(
                                    "v{} downloaded and verified (SHA-256 {}…).",
                                    prepared.version,
                                    &prepared.sha256[..16]
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(update_button(
                                    "update-launch",
                                    if cfg!(windows) {
                                        "Install and restart"
                                    } else {
                                        "Open disk image"
                                    },
                                    true,
                                    p,
                                    cx.listener(|this, _, _, cx| this.launch_prepared(cx)),
                                ))
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(p.text_faint)
                                        .child(format!("staged at {}", prepared.path.display())),
                                ),
                        )
                        .into_any_element(),
                );
            }
            UpdateState::Checked(check) => {
                let Some(release) = check.latest.clone() else {
                    rows.push(
                        div()
                            .text_size(px(10.5))
                            .text_color(p.text_muted)
                            .child(format!(
                                "No releases were found on the {} channel.",
                                self.update_channel.label()
                            ))
                            .into_any_element(),
                    );
                    return update_section_wrap(rows);
                };
                if !check.update_available {
                    rows.push(
                        div()
                            .text_size(px(10.5))
                            .text_color(p.success)
                            .child(format!(
                                "Cairn v{} is up to date (newest on {}: v{}).",
                                check.current,
                                self.update_channel.label(),
                                release.version
                            ))
                            .into_any_element(),
                    );
                    return update_section_wrap(rows);
                }
                let notes = release.summary();
                let asset = crate::update::platform_asset(&release).cloned();
                let size_line = asset
                    .as_ref()
                    .map(|asset| format!(", {:.1} MB", asset.size as f64 / 1_048_576.0))
                    .unwrap_or_default();
                rows.push(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .p(px(9.0))
                        .rounded(px(6.0))
                        .bg(p.elevated)
                        .border_1()
                        .border_color(p.accent_soft)
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(p.accent)
                                .child(format!(
                                    "v{} is available (published {}{size_line})",
                                    release.version,
                                    release.published_date()
                                )),
                        )
                        .when(!notes.is_empty(), |el| {
                            el.child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(p.text_muted)
                                    .child(notes),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .when_some(asset, |el, _asset| {
                                    let release = release.clone();
                                    el.child(update_button(
                                        "update-install",
                                        if cfg!(windows) {
                                            "Download & install"
                                        } else {
                                            "Download disk image"
                                        },
                                        true,
                                        p,
                                        cx.listener(move |this, _, _, cx| {
                                            this.install_update(release.clone(), cx);
                                        }),
                                    ))
                                })
                                .child({
                                    let url = release.html_url.clone();
                                    update_button(
                                        "update-release-page",
                                        "Open release page",
                                        false,
                                        p,
                                        cx.listener(move |this, _, _, cx| {
                                            if let Err(error) = crate::update::open_url(&url) {
                                                this.update_state = UpdateState::Error(error);
                                                cx.notify();
                                            }
                                        }),
                                    )
                                }),
                        )
                        .into_any_element(),
                );
            }
        }
        update_section_wrap(rows)
    }

    /// Replace the file list and re-read discovery. The preference write is
    /// what installs the files into the process-wide reader, so it happens
    /// before the refresh.
    fn set_files(&mut self, files: Vec<String>, cx: &mut gpui_kit::Context<Self>) {
        crate::prefs::set_kubeconfig_files(files);
        let discovery = cairn_kube::kubeconfig::discover_report();
        self.files = crate::prefs::kubeconfig_files();
        self.contexts = discovery.contexts;
        self.errors = discovery.errors;
        self.alias_inputs
            .retain(|(name, _)| self.contexts.iter().any(|context| &context.name == name));
        for context in &self.contexts {
            if !self
                .alias_inputs
                .iter()
                .any(|(name, _)| name == &context.name)
            {
                let input = alias_input(self.workbench.clone(), &context.name, cx);
                self.alias_inputs.push((context.name.clone(), input));
            }
        }
        cx.notify();
    }
}

fn alias_input(
    workbench: WeakEntity<Cairn>,
    name: &str,
    cx: &mut gpui_kit::Context<SettingsView>,
) -> Entity<TextBox> {
    let name = name.to_string();
    let alias = crate::prefs::cluster_alias(&name).unwrap_or_default();
    cx.new(|cx| {
        let mut input = TextBox::new("Optional alias", cx);
        if !alias.is_empty() {
            input.set_text(alias, cx);
        }
        input.on_change({
            let name = name.clone();
            let workbench = workbench.clone();
            move |value, _window, cx| {
                let trimmed = value.trim();
                crate::prefs::set_cluster_alias(
                    &name,
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    },
                );
                let _ = workbench.update(cx, |_, cx| cx.notify());
            }
        })
    })
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut gpui_kit::Context<Self>) -> AnyElement {
        let p = palette(cx);
        let dark = cx.global::<Theme>().mode == Mode::Dark;
        let weak_theme = self.workbench.clone();
        let weak_cluster = self.workbench.clone();
        let weak_scale = self.workbench.clone();
        let weak_self = cx.entity().downgrade();

        let current_scale = crate::prefs::ui_scale();
        let scale_row = div()
            .flex()
            .items_center()
            .justify_between()
            .py(px(6.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(div().text_size(px(12.0)).child("UI scale"))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(p.text_faint)
                            .child("Auto follows the logical screen size; override when text is too small or large"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .children(
                        [("Auto", 0.0f32), ("75%", 0.75), ("100%", 1.0), ("125%", 1.25), ("150%", 1.5), ("175%", 1.75), ("200%", 2.0)]
                            .into_iter()
                            .map(|(label, preset)| {
                                let weak = weak_scale.clone();
                                let weak_self = weak_self.clone();
                                let active = (current_scale - preset).abs() < 0.001;
                                div()
                                    .id(gpui_kit::SharedString::from(format!("scale-{label}")))
                                    .flex()
                                    .items_center()
                                    .h(px(24.0))
                                    .px(px(7.0))
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(if active { p.accent } else { p.border })
                                    .when(active, |el| el.bg(p.accent_soft))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(p.hover))
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(if active { p.accent } else { p.text_muted })
                                            .child(label),
                                    )
                                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                        let effective = if preset <= 0.0 {
                                            let logical_height = window
                                                .display(cx)
                                                .map(|display| {
                                                    f32::from(display.bounds().size.height)
                                                })
                                                .unwrap_or_else(|| {
                                                    f32::from(window.viewport_size().height)
                                                });
                                            cairn_ui::theme::auto_scale_for_height(logical_height)
                                        } else {
                                            preset
                                        };
                                        crate::prefs::set_ui_scale(preset);
                                        cairn_ui::theme::set_ui_scale(effective);
                                        let _ = weak.update(cx, |_, cx| {
                                            cx.refresh_windows();
                                            cx.notify();
                                        });
                                        let _ = weak_self.update(cx, |_, cx| cx.notify());
                                    })
                            }),
                    ),
            );

        let appearance = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(section_title("Appearance"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .py(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(div().text_size(px(12.0)).child("Theme"))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.text_faint)
                                    .child("Dark by design, light for daylight"),
                            ),
                    )
                    .child(
                        div()
                            .id("theme-toggle")
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .h(px(26.0))
                            .px(px(9.0))
                            .rounded(px(5.0))
                            .border_1()
                            .border_color(p.border)
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                let _ = weak_theme.update(cx, |_, cx| {
                                    cairn_ui::theme::toggle(cx);
                                    cx.notify();
                                });
                            })
                            .child(icon(
                                if dark { IconName::Moon } else { IconName::Sun },
                                12.0,
                                p.text_muted,
                            ))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .child(if dark { "Dark" } else { "Light" }),
                            ),
                    ),
            )
            .child(scale_row);

        let (cluster_name, cluster_detail, cluster_ok, cluster_error) = {
            let wb = self.workbench.upgrade();
            let (info, status) = match &wb {
                Some(wb) => {
                    let state = wb.read(cx);
                    (
                        state.cluster().map(|c| c.info().clone()),
                        state.workspace.connection_status(),
                    )
                }
                None => (None, None),
            };
            match info {
                Some(info) => {
                    let status = status.unwrap_or_default();
                    (
                        info.name.clone(),
                        format!(
                            "{} · {} · {} objects",
                            info.server,
                            if info.version.is_empty() {
                                "unknown version"
                            } else {
                                info.version.as_str()
                            },
                            status.synced
                        ),
                        status.connected,
                        status.error,
                    )
                }
                None => {
                    let failure = wb
                        .as_ref()
                        .and_then(|wb| wb.read(cx).workspace.cluster_failure());
                    (
                        "no cluster".to_string(),
                        failure.unwrap_or_else(|| {
                            "the cluster component is not loaded".to_string()
                        }),
                        false,
                        None,
                    )
                }
            }
        };
        let weak_demo = self.workbench.clone();

        let cluster_section = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(section_title("Cluster"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .py(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .child(cluster_name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.text_faint)
                                    .child(cluster_detail.clone()),
                            )
                            .when_some(cluster_error.clone(), |el, error| {
                                el.child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(p.danger)
                                        .child(error),
                                )
                            }),
                    )
                    .child(badge(
                        if cluster_ok { "connected" } else { "unreachable" },
                        if cluster_ok { p.success } else { p.danger },
                        None,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id("use-demo")
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .h(px(26.0))
                            .px(px(9.0))
                            .rounded(px(5.0))
                            .border_1()
                            .border_color(p.border)
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                let weak = weak_demo.clone();
                                // Same reason as the per-context Connect button:
                                // switching the cluster rebuilds this page, so it
                                // cannot happen while this page is dispatching.
                                cx.defer(move |cx| {
                                    let _ = weak.update(cx, |this, cx| {
                                        this.connect(cairn_kube::ClusterSource::Demo, cx);
                                    });
                                });
                            })
                            .child(icon(IconName::Play, 11.0, p.text_muted))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.text_muted)
                                    .child("Use the simulated cluster"),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .mt(px(6.0))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(p.text_faint)
                            .child(format!(
                                "{} kubeconfig context(s) detected on this machine",
                                self.contexts.len()
                            )),
                    )
                    // A file that failed to read is the difference between "this
                    // machine has no kubeconfig" and "this machine has one Cairn
                    // could not use", and those need different next steps.
                    .children(self.errors.iter().map(|error| {
                        div()
                            .text_size(px(10.0))
                            .text_color(p.danger)
                            .child(error.clone())
                    }))
                    .children(self.contexts.iter().map(|context| {
                        let weak = weak_cluster.clone();
                        let name = context.name.clone();
                        let alias_input = self
                            .alias_inputs
                            .iter()
                            .find(|(context_name, _)| context_name == &name)
                            .map(|(_, input)| input.clone());
                        div()
                            .id(gpui_kit::SharedString::from(format!("ctx-{name}")))
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .p(px(8.0))
                            .rounded(px(RADIUS))
                            .bg(p.panel)
                            .border_1()
                            .border_color(p.border)
                            .child(icon(IconName::Server, 12.0, p.text_muted))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .gap(px(1.0))
                                    .child(div().text_size(px(11.5)).child(name.clone()))
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .font_family(cairn_ui::theme::FONT_MONO)
                                            .text_color(p.text_faint)
                                            .child(context.server.clone()),
                                    ),
                            )
                            .when_some(alias_input, |el, input| {
                                el.child(div().w(px(130.0)).child(input))
                            })
                            .child(
                                div()
                                    .id(gpui_kit::SharedString::from(format!("connect-{name}")))
                                    .flex()
                                    .items_center()
                                    .gap(px(5.0))
                                    .h(px(24.0))
                                    .px(px(9.0))
                                    .rounded(px(5.0))
                                    .bg(p.accent_soft)
                                    .cursor_pointer()
                                    .hover(|s| s.opacity(0.85))
                                    .on_mouse_down(MouseButton::Left, {
                                        let weak = weak.clone();
                                        let context = context.clone();
                                        let name = name.clone();
                                        move |_, _, cx| {
                                            let source = cairn_kube::ClusterSource::from_context(&context);
                                            // Connecting rebuilds the cluster fiber and
                                            // refreshes every pane, this view included.
                                            // Doing that inside this view's own mouse
                                            // handler destroys the entity that is still
                                            // being dispatched to, which is a hard
                                            // access violation in a release build. One
                                            // frame later the dispatch is over.
                                            let weak = weak.clone();
                                            let name = name.clone();
                                            cx.defer(move |cx| {
                                                let _ = weak.update(cx, |this, cx| {
                                                    this.toast(
                                                        format!("connecting to {name}…"),
                                                        1,
                                                        cx,
                                                    );
                                                    this.connect(source, cx);
                                                });
                                            });
                                        }
                                    })
                                    .child(icon(IconName::Plug, 11.0, p.accent))
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(p.accent)
                                            .child("Connect"),
                                    ),
                            )
                            .into_any_element()
                    })),
            );

        let shortcuts = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(section_title("Keyboard"))
            .children(
                [
                    ("Ctrl K", "Command palette"),
                    ("Ctrl W", "Close pane"),
                    ("Ctrl Tab", "Next pane"),
                    ("Ctrl B", "Toggle sidebar"),
                    ("F5", "Reload components"),
                    ("Ctrl ,", "Settings"),
                ]
                .into_iter()
                .map(|(keys, what)| {
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .h(px(24.0))
                        .child(div().text_size(px(11.0)).text_color(p.text_muted).child(what))
                        .child(
                            div()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(p.elevated)
                                .border_1()
                                .border_color(p.border)
                                .text_size(px(9.5))
                                .font_family(cairn_ui::theme::FONT_MONO)
                                .child(keys),
                        )
                        .into_any_element()
                }),
            );

        // Which build is running, and from where. A bug report that cannot say
        // this costs a round trip: "it still crashes" and "you are running last
        // week's binary" look identical from the outside.
        let version_line = format!(
            "{} · {}",
            env!("CARGO_PKG_VERSION"),
            std::env::current_exe()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|_| "unknown executable".into())
        );
        let about = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(section_title("About"))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .child("Cairn — a Kubernetes IDE built on GPUI and on the context paradigm."),
            )
            .child(
                div()
                    .text_size(px(10.0))
                    .font_family(cairn_ui::theme::FONT_MONO)
                    .text_color(p.text_muted)
                    .child(version_line),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .font_family(cairn_ui::theme::FONT_MONO)
                    .text_color(p.text_faint)
                    .child("revertible effects · reactive coeffects · dynamic composition"),
            );

        let weak_files = cx.entity().downgrade();
        let files_section = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(section_title("Kubeconfig files"))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .child(
                        "Files added here are read before KUBECONFIG and ~/.kube/config. \
                         Their contexts appear below and in the session menu.",
                    ),
            )
            .children(self.files.iter().map(|file| {
                let weak = weak_files.clone();
                let key = file.clone();
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .p(px(8.0))
                    .rounded(px(RADIUS))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.border)
                    .child(icon(IconName::FileText, 12.0, p.text_muted))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(cairn_ui::theme::FONT_MONO)
                            .text_size(px(10.5))
                            .text_color(p.text_muted)
                            .child(file.clone()),
                    )
                    .child(
                        div()
                            .id(gpui_kit::SharedString::from(format!("remove-kubeconfig-{file}")))
                            .flex()
                            .items_center()
                            .h(px(24.0))
                            .px(px(8.0))
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                let key = key.clone();
                                let _ = weak.update(cx, |this, cx| {
                                    let files = this
                                        .files
                                        .iter()
                                        .filter(|file| **file != key)
                                        .cloned()
                                        .collect();
                                    this.set_files(files, cx);
                                });
                            })
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(p.text_faint)
                                    .child("Remove"),
                            ),
                    )
                    .into_any_element()
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().flex_1().child(self.file_input.clone()))
                    .child(button(
                        "kubeconfig-browse",
                        "Browse…",
                        false,
                        {
                            let weak = weak_files.clone();
                            move |_, _window, cx| {
                                let receiver = cx.prompt_for_paths(PathPromptOptions {
                                    files: true,
                                    directories: false,
                                    multiple: false,
                                    prompt: Some("Select a kubeconfig".into()),
                                });
                                let weak = weak.clone();
                                cx.spawn(async move |cx| {
                                    if let Ok(Ok(Some(paths))) = receiver.await {
                                        if let Some(path) = paths.first() {
                                            let path = path.display().to_string();
                                            let _ = weak.update(cx, |this, cx| {
                                                let mut files = this.files.clone();
                                                if !files.contains(&path) {
                                                    files.push(path);
                                                }
                                                this.set_files(files, cx);
                                            });
                                        }
                                    }
                                })
                                .detach();
                            }
                        },
                    ))
                    .child(button(
                        "kubeconfig-add",
                        "Add",
                        false,
                        {
                            let weak = weak_files.clone();
                            move |_, _, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    let path = this.file_input.read(cx).text().trim().to_string();
                                    if path.is_empty() {
                                        return;
                                    }
                                    let mut files = this.files.clone();
                                    if !files.contains(&path) {
                                        files.push(path);
                                    }
                                    this.set_files(files, cx);
                                    this.file_input.update(cx, |input, cx| {
                                        input.set_text(String::new(), cx);
                                    });
                                });
                            }
                        },
                    )),
            );

        let weak_settings = cx.entity().downgrade();
        let weak_auto = cx.entity().downgrade();
        let auto = crate::prefs::prometheus_auto();
        let provider = self
            .workbench
            .upgrade()
            .and_then(|wb| wb.read(cx).cluster())
            .map(|cluster| {
                (
                    cluster.metrics_provider(),
                    cluster.metrics_discovery_error(),
                )
            });
        let metrics = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(section_title("Metrics"))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .child(
                        "Auto-discovery looks for prometheus-k8s, prometheus-operated or \
                         prometheus-server and forwards the service locally with kubectl. \
                         An explicit endpoint overrides it; without either, metrics-server \
                         stays in charge.",
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .py(px(4.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(div().text_size(px(12.0)).child("Discover automatically"))
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(p.text_faint)
                                    .child("Requires kubectl on PATH and a live cluster"),
                            ),
                    )
                    .child(
                        div()
                            .id("metrics-auto")
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .h(px(26.0))
                            .px(px(9.0))
                            .rounded(px(5.0))
                            .border_1()
                            .border_color(p.border)
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                let _ = weak_auto.update(cx, |this, cx| {
                                    let next = !crate::prefs::prometheus_auto();
                                    let text =
                                        this.metrics_url.read(cx).text().trim().to_string();
                                    let url = if text.is_empty() {
                                        None
                                    } else {
                                        Some(text)
                                    };
                                    let weak = this.workbench.clone();
                                    let _ = weak.update(cx, |this, cx| {
                                        this.set_prometheus_settings(url, next, cx);
                                    });
                                    cx.notify();
                                });
                            })
                            .child(dot(if auto { p.success } else { p.text_faint }, 6.0))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.text_muted)
                                    .child(if auto { "On" } else { "Off" }),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().flex_1().child(self.metrics_url.clone()))
                    .child(button(
                        "metrics-apply",
                        "Apply endpoint",
                        false,
                        move |_, _, cx| {
                            let _ = weak_settings.update(cx, |this, cx| {
                                let text = this.metrics_url.read(cx).text().trim().to_string();
                                let url = if text.is_empty() { None } else { Some(text) };
                                let weak = this.workbench.clone();
                                let _ = weak.update(cx, |this, cx| {
                                    this.set_prometheus_settings(
                                        url,
                                        crate::prefs::prometheus_auto(),
                                        cx,
                                    );
                                });
                                cx.notify();
                            });
                        },
                    )),
            )
            .when_some(provider.clone(), |el, (state, discovery_error)| {
                let name = state
                    .provider
                    .as_ref()
                    .map(|info| info.name.clone())
                    .unwrap_or_else(|| "no provider".into());
                let detail = state
                    .provider
                    .as_ref()
                    .map(|info| {
                        let endpoint = info.endpoint.clone().unwrap_or_default();
                        if endpoint.is_empty() {
                            info.detail.clone()
                        } else {
                            format!("{} · {}", endpoint, info.detail)
                        }
                    })
                    .unwrap_or_default();
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .p(px(8.0))
                        .rounded(px(RADIUS))
                        .bg(p.panel)
                        .border_1()
                        .border_color(p.border_soft)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(dot(
                                    if state.available { p.success } else { p.warning },
                                    6.0,
                                ))
                                .child(div().text_size(px(11.0)).child(name))
                                .child(div().flex_1())
                                .child(badge(
                                    if state.available { "answering" } else { "no data" },
                                    if state.available { p.success } else { p.warning },
                                    None,
                                )),
                        )
                        .when(!detail.is_empty(), |el| {
                            el.child(
                                div()
                                    .text_size(px(9.5))
                                    .font_family(cairn_ui::theme::FONT_MONO)
                                    .text_color(p.text_faint)
                                    .child(detail),
                            )
                        })
                        .when_some(state.error.clone(), |el, error| {
                            el.child(
                                div()
                                    .text_size(px(9.5))
                                    .text_color(p.danger)
                                    .child(error),
                            )
                        })
                        .when_some(discovery_error, |el, error| {
                            el.child(
                                div()
                                    .text_size(px(9.5))
                                    .text_color(p.warning)
                                    .child(format!("Auto-discovery: {error}")),
                            )
                        }),
                )
            })
            .child(
                div()
                    .text_size(px(9.5))
                    .text_color(p.text_faint)
                    .child(
                        "Bearer token, when the endpoint needs one: set CAIRN_PROMETHEUS_TOKEN \
                         before launching Cairn.",
                    ),
            );

        let weak_debug = cx.entity().downgrade();
        let weak_node_shell = cx.entity().downgrade();
        let debugging = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(section_title("Debugging"))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.text_muted)
                    .child("Images for ephemeral debug containers and for the privileged node-shell pod."),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .w(px(86.0))
                            .text_size(px(10.5))
                            .text_color(p.text_muted)
                            .child("Debug image"),
                    )
                    .child(div().flex_1().child(self.debug_image.clone()))
                    .child(button(
                        "debug-image-save",
                        "Save",
                        false,
                        move |_, _, cx| {
                            let _ = weak_debug.update(cx, |this, cx| {
                                let image = this.debug_image.read(cx).text().trim().to_string();
                                crate::prefs::set_debug_image(&image);
                                let saved = crate::prefs::debug_image();
                                this.debug_image.update(cx, |input, cx| {
                                    input.set_text(saved, cx);
                                });
                                cx.notify();
                            });
                        },
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .w(px(86.0))
                            .text_size(px(10.5))
                            .text_color(p.text_muted)
                            .child("Node shell"),
                    )
                    .child(div().flex_1().child(self.node_shell_image.clone()))
                    .child(button(
                        "node-shell-image-save",
                        "Save",
                        false,
                        move |_, _, cx| {
                            let _ = weak_node_shell.update(cx, |this, cx| {
                                let image = this
                                    .node_shell_image
                                    .read(cx)
                                    .text()
                                    .trim()
                                    .to_string();
                                crate::prefs::set_node_shell_image(&image);
                                let saved = crate::prefs::node_shell_image();
                                this.node_shell_image.update(cx, |input, cx| {
                                    input.set_text(saved, cx);
                                });
                                cx.notify();
                            });
                        },
                    )),
            );

        let updates = self.update_section(p, cx);

        div()
            .id("settings-scroll")
            .occlude()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(20.0))
            .gap(px(18.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(
                        div()
                            .text_size(px(17.0))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Settings"),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.text_muted)
                            .child("Application preferences and connection sources."),
                    ),
            )
            .child(
                div()
                    .w(px(620.0))
                    .flex()
                    .flex_col()
                    .gap(px(16.0))
                    .child(appearance)
                    .child(divider())
                    .child(cluster_section)
                    .child(divider())
                    .child(files_section)
                    .child(divider())
                    .child(metrics)
                    .child(divider())
                    .child(debugging)
                    .child(divider())
                    .child(updates)
                    .child(divider())
                    .child(shortcuts)
                    .child(divider())
                    .child(about),
            )
            .into_any_element()
    }
}

fn update_section_wrap(rows: Vec<AnyElement>) -> AnyElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .children(rows)
        .into_any_element()
}

fn update_button(
    id: &'static str,
    label: impl Into<gpui_kit::SharedString>,
    primary: bool,
    p: cairn_ui::theme::Palette,
    on_click: impl Fn(&gpui_kit::MouseDownEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let label: gpui_kit::SharedString = label.into();
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .h(px(26.0))
        .px(px(10.0))
        .rounded(px(5.0))
        .cursor_pointer()
        .hover(|style| style.opacity(0.85))
        .text_size(px(10.5))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .when(primary, |el| el.bg(p.accent).text_color(p.bg))
        .when(!primary, |el| {
            el.bg(p.panel)
                .border_1()
                .border_color(p.border)
                .text_color(p.text)
        })
        .on_mouse_down(MouseButton::Left, on_click)
        .child(label.to_string())
        .into_any_element()
}

trait CloneForUpdate {
    fn clone_for_update(&self) -> Theme;
}

impl CloneForUpdate for Theme {
    fn clone_for_update(&self) -> Theme {
        Theme {
            mode: self.mode,
            color: self.color,
        }
    }
}
