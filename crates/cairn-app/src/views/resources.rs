//! The resource list: the pane you spend the day in.

use std::sync::Arc;

use cairn_core::Context as CoreContext;
use cairn_kube::object::{Column, Resource, columns_for};
use cairn_kube::{ClusterHandle, Store};
use cairn_ui::theme::{FONT_MONO, ROW_HEIGHT, palette};
use cairn_ui::widget::table::{Cell, Row, TableColumn, data_table};
use cairn_ui::widget::{TextBox, badge, empty, icon, icon_button};
use gpui_kit::{
    AnyElement, App, Entity, Render, SharedString, UniformListScrollHandle, WeakEntity, Window,
    div, prelude::*, px,
};
use gpui_kit::assets::IconName;

use crate::app::Cairn;
use crate::state::plural;

pub struct ResourceListView {
    workbench: WeakEntity<Cairn>,
    #[allow(dead_code)]
    core: CoreContext,
    kind: &'static str,
    filter: Entity<TextBox>,
    selected: Option<String>,
    sort: Option<(usize, bool)>,
    scroll: UniformListScrollHandle,
    cache_version: u64,
    cache_namespace: Option<String>,
    cache_query: String,
    items: Arc<Vec<Resource>>,
    rows: Arc<Vec<Row>>,
    columns: Arc<Vec<TableColumn>>,
}

impl ResourceListView {
    pub fn new(
        workbench: WeakEntity<Cairn>,
        core: CoreContext,
        kind: &'static str,
        cx: &mut gpui_kit::Context<Self>,
    ) -> ResourceListView {
        let filter = cx.new(|cx| TextBox::new("Filter by name, namespace, label", cx));
        let weak = cx.entity().downgrade();
        filter.update(cx, |text_box, _| {
            text_box.set_on_change(Box::new(move |_, _, cx| {
                let _ = weak.update(cx, |_, cx| cx.notify());
            }));
        });
        let columns = Arc::new(
            columns_for(kind)
                .iter()
                .enumerate()
                .map(|(index, column)| {
                    let mut tc = TableColumn::new(column.title, column.width.max(56.0));
                    if column.sort_key.is_some() {
                        tc = tc.numeric();
                    }
                    if index == 0 {
                        tc = tc.flexible();
                    }
                    tc
                })
                .collect(),
        );
        ResourceListView {
            workbench,
            core,
            kind,
            filter,
            selected: None,
            sort: None,
            scroll: UniformListScrollHandle::new(),
            cache_version: u64::MAX,
            cache_namespace: None,
            cache_query: String::new(),
            items: Arc::new(Vec::new()),
            rows: Arc::new(Vec::new()),
            columns,
        }
    }

    pub fn filter(&self) -> &Entity<TextBox> {
        &self.filter
    }

    fn cluster(&self, cx: &App) -> Option<ClusterHandle> {
        self.workbench.upgrade().and_then(|wb| wb.read(cx).cluster())
    }

    fn namespace(&self, cx: &App) -> Option<String> {
        self.workbench
            .upgrade()
            .and_then(|wb| wb.read(cx).workspace.namespace.clone())
    }

    fn rebuild(&mut self, store: &Store, namespace: Option<String>, query: String) {
        let version = store.version();
        let mut items = store.list(self.kind, namespace.as_deref());
        if !query.trim().is_empty() {
            let q = query.to_lowercase();
            items.retain(|item| {
                item.name.to_lowercase().contains(&q)
                    || item
                        .namespace
                        .as_ref()
                        .map(|ns| ns.to_lowercase().contains(&q))
                        .unwrap_or(false)
                    || item
                        .labels
                        .iter()
                        .any(|(k, v)| {
                            k.to_lowercase().contains(&q) || v.to_lowercase().contains(&q)
                        })
            });
        }

        let columns = columns_for(self.kind);
        if let Some((index, ascending)) = self.sort {
            if let Some(column) = columns.get(index) {
                items.sort_by(|a, b| {
                    let ord = match column.sort_key {
                        Some(key) => key(&a.raw).cmp(&key(&b.raw)),
                        None => (column.get)(&a.raw)
                            .to_lowercase()
                            .cmp(&(column.get)(&b.raw).to_lowercase()),
                    };
                    if ascending { ord } else { ord.reverse() }
                });
            }
        }

        self.rows = Arc::new(
            items
                .iter()
                .map(|item| {
                    let cells = columns
                        .iter()
                        .map(|column| {
                            let text = (column.get)(&item.raw);
                            match column.title {
                                "Status" => Cell::colored(text, macro_status_color(item.severity(), self.kind)),
                                "Age" => Cell::new(text),
                                _ => Cell::new(text),
                            }
                        })
                        .collect();
                    Row::new(item.uid.clone(), cells)
                })
                .collect(),
        );
        self.items = Arc::new(items);
        self.cache_version = version;
        self.cache_namespace = namespace;
        self.cache_query = query;
    }
}

fn macro_status_color(severity: u8, _kind: &str) -> gpui_kit::Rgba {
    // Filled in by the view with the live palette; this keeps the cell builder
    // free of a theme borrow.
    match severity {
        0 => gpui_kit::rgb(0x3fb950),
        1 => gpui_kit::rgb(0xd6a329),
        _ => gpui_kit::rgb(0xf85149),
    }
}

impl Render for ResourceListView {
    fn render(&mut self, window: &mut Window, cx: &mut gpui_kit::Context<Self>) -> AnyElement {
        let p = palette(cx);
        let Some(cluster) = self.cluster(cx) else {
            // A list with no cluster behind it is not an empty cluster. Reuse
            // the overview's wording so the two screens cannot disagree.
            let (title, hint) = self
                .workbench
                .upgrade()
                .map(|wb| wb.read(cx).workspace.disconnected_message())
                .unwrap_or_else(|| ("No cluster connected".into(), String::new()));
            return div()
                .flex()
                .flex_col()
                .flex_1()
                .p(px(24.0))
                .child(empty(IconName::CloudOff, title, hint))
                .into_any_element();
        };
        let store = cluster.store();
        let namespace = self.namespace(cx);
        let query = self.filter.read(cx).text().to_string();
        if store.version() != self.cache_version
            || namespace != self.cache_namespace
            || query != self.cache_query
        {
            self.rebuild(&store, namespace.clone(), query);
        }

        // Fit the columns to the space the window actually gives us: a narrow
        // window shows fewer columns rather than clipping them off the edge.
        // `viewport_size()` is already in logical pixels, so there must be no
        // second /scale_factor here — that used to drop columns on high-DPI
        // displays and to keep them dropped after the window was maximized.
        let viewport = window.viewport_size();
        let available: f32 = f32::from(viewport.width)
            - (cairn_ui::theme::RAIL_WIDTH + cairn_ui::theme::SIDEBAR_WIDTH)
            - 8.0;
        let mut used = 0.0;
        let mut visible_columns = 0usize;
        for (index, column) in self.columns.iter().enumerate() {
            let width = if column.flex { 150.0 } else { column.width };
            if index > 0 && used + width > available {
                break;
            }
            used += width;
            visible_columns += 1;
        }
        let visible_columns = visible_columns.max(2).min(self.columns.len());

        let list_select = cx.entity().downgrade();
        let list_sort = cx.entity().downgrade();
        let list_refresh = cx.entity().downgrade();
        let items = self.items.clone();
        let workbench = self.workbench.clone();
        let kind = self.kind;
        let columns = std::sync::Arc::new(
            self.columns
                .iter()
                .take(visible_columns)
                .cloned()
                .collect::<Vec<_>>(),
        );
        let rows = std::sync::Arc::new(
            self.rows
                .iter()
                .map(|row| Row {
                    id: row.id.clone(),
                    cells: row.cells.iter().take(visible_columns).cloned().collect(),
                })
                .collect::<Vec<_>>(),
        );
        let selected = self.selected.clone();
        let sort = self.sort;
        let count = self.items.len();

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .h(px(42.0))
                    .px(px(12.0))
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(p.border_soft)
                    .child(
                        div()
                            .flex_shrink(0.0)
                            .truncate()
                            .text_size(px(13.5))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(plural(kind)),
                    )
                    .child(badge(count.to_string(), p.text_muted, Some(p.elevated)))
                    .when_some(namespace.clone(), |el, ns| el.child(badge(ns, p.cyan, None)))
                    .child(div().flex_1())
                    .child(div().w(px(250.0)).flex_shrink(0.0).child(self.filter.clone()))
                    .child(icon_button(
                        "refresh-list",
                        IconName::RefreshCw,
                        "Refresh",
                        p.text_faint,
                        move |_, _, cx| {
                            let _ = list_refresh.update(cx, |_, cx| cx.notify());
                        },
                    )),
            )
            .when(count == 0, |el| {
                el.child(empty(
                    IconName::Box,
                    format!("No {} in this view", plural(kind).to_lowercase()),
                    "Change the namespace, clear the filter, or create one",
                ))
            })
            .when(count > 0, |el| {
                el.child(data_table(
                    cx,
                    "resource-table",
                    columns,
                    rows,
                    selected.map(SharedString::from),
                    sort,
                    self.scroll.clone(),
                    move |index: usize, window, cx| {
                        let uid = items.get(index).map(|item| item.uid.clone());
                        let uid_for_detail = uid.clone();
                        let _ = list_select.update(cx, |this, cx| {
                            this.selected = uid;
                            cx.notify();
                        });
                        if let Some(uid) = uid_for_detail {
                            let _ = workbench
                                .update(cx, |wb, cx| wb.select(Some(uid), cx));
                        }
                    },
                    move |index: usize, _window, cx| {
                        let _ = list_sort.update(cx, |this, cx| {
                            this.sort = match this.sort {
                                Some((current, ascending)) if current == index => {
                                    Some((index, !ascending))
                                }
                                _ => Some((index, true)),
                            };
                            cx.notify();
                        });
                    },
                ))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(px(ROW_HEIGHT))
                    .px(px(12.0))
                    .border_t_1()
                    .border_color(p.border_soft)
                    .gap(px(12.0))
                    .text_size(px(10.0))
                    .text_color(p.text_faint)
                    .font_family(FONT_MONO)
                    .child(format!("{count} objects"))
                    .child("·")
                    .child(format!("api {}", kind_api(kind)))
                    .child(div().flex_1())
                    .child(format!("{visible_columns}/{} columns", self.columns.len()))
                    .child("·")
                    .child(namespace.unwrap_or_else(|| "all".into())),
            )
            .into_any_element()
    }
}

fn kind_api(kind: &str) -> &'static str {
    cairn_kube::kind_info(kind).map(|k| k.api).unwrap_or("v1")
}
