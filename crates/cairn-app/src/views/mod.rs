//! The panes.

pub mod catalog;
pub mod composition;
pub mod create;
pub mod declarative;
pub mod detail;
pub mod exec;
pub mod extensions;
pub mod helm;
pub mod logs;
pub mod overview;
pub mod portforward;
pub mod resources;
pub mod settings;
pub mod assistant;

use cairn_core::Context as CoreContext;
use gpui_kit::{AnyView, App, AppContext as _, WeakEntity};

use crate::app::Cairn;
use crate::state::TabKind;

/// Build the view entity for a pane. This is the only place that knows how a
/// [`TabKind`] becomes a widget tree.
pub fn create(
    kind: &TabKind,
    workbench: WeakEntity<Cairn>,
    core: CoreContext,
    window: &mut gpui_kit::Window,
    cx: &mut App,
) -> AnyView {
    match kind {
        TabKind::Overview => cx
            .new(|cx| overview::OverviewView::new(workbench, core, cx))
            .into(),
        TabKind::Catalog => cx
            .new(|cx| catalog::CatalogView::new(workbench, core, cx))
            .into(),
        TabKind::Resources { kind, .. } => {
            let kind = *kind;
            cx.new(|cx| resources::ResourceListView::new(workbench, core, kind, cx))
                .into()
        }
        TabKind::Events => cx
            .new(|cx| resources::ResourceListView::new(workbench, core, "Event", cx))
            .into(),
        TabKind::Logs {
            namespace,
            pod,
            container,
        } => cx
            .new(|cx| {
                logs::LogsView::new(
                    workbench,
                    core,
                    namespace.clone(),
                    pod.clone(),
                    container.clone(),
                    cx,
                )
            })
            .into(),
        TabKind::Helm => cx.new(|cx| helm::HelmView::new(workbench, core, cx)).into(),
        TabKind::Create => cx
            .new(|cx| create::CreateView::new(workbench, core, window, cx))
            .into(),
        TabKind::PortForwards => cx
            .new(|cx| portforward::PortForwardView::new(workbench, core, cx))
            .into(),
        TabKind::Composition => cx
            .new(|cx| composition::CompositionView::new(workbench, core, cx))
            .into(),
        TabKind::Extensions => cx
            .new(|cx| extensions::ExtensionsView::new(workbench, core, cx))
            .into(),
        TabKind::ExtensionPanel {
            extension,
            panel,
            renderer,
            ..
        } => match renderer.as_str() {
            // A renderer id is a host capability, not a vendor check: any
            // extension that declares `cairn.chat` gets this surface.
            "cairn.chat" => cx
                .new(|cx| assistant::AssistantView::new(workbench, core, cx))
                .into(),
            // `cairn.view` is the host's declarative interpreter: one surface
            // for every component that describes its panel as data.
            "cairn.view" => cx
                .new(|cx| {
                    declarative::DeclarativeView::new(
                        workbench,
                        core,
                        extension.clone(),
                        panel.clone(),
                    )
                })
                .into(),
            other => cx
                .new(|cx| {
                    extensions::UnsupportedPanelView::new(
                        extension.clone(),
                        panel.clone(),
                        other.to_string(),
                        cx,
                    )
                })
                .into(),
        },
        TabKind::Settings => cx
            .new(|cx| settings::SettingsView::new(workbench, core, cx))
            .into(),
        TabKind::Terminal { namespace, pod } => cx
            .new(|cx| {
                exec::ExecView::new(
                    workbench,
                    core,
                    namespace.clone(),
                    pod.clone(),
                    cx,
                )
            })
            .into(),
    }
}
