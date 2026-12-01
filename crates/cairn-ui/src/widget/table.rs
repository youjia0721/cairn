//! A dense, virtualised data table — the surface an IDE lives in.
//!
//! Rows are uniform height and drawn through `uniform_list`, so a namespace with
//! five thousand pods scrolls at the same cost as one with five.

use std::sync::Arc;

use gpui_kit::{
    App, MouseButton, Rgba, SharedString, UniformListScrollHandle, Window, div, prelude::*, px,
    uniform_list,
};

use crate::theme::{FONT_MONO, FONT_UI, HEADER_HEIGHT, ROW_HEIGHT, palette};

#[derive(Clone)]
pub struct TableColumn {
    pub title: SharedString,
    pub width: f32,
    pub numeric: bool,
    /// The flexible column absorbs the space the fixed ones leave, so a narrow
    /// window truncates names instead of pushing columns off the edge.
    pub flex: bool,
}

impl TableColumn {
    pub fn new(title: impl Into<SharedString>, width: f32) -> TableColumn {
        TableColumn {
            title: title.into(),
            width,
            numeric: false,
            flex: false,
        }
    }

    pub fn flexible(mut self) -> TableColumn {
        self.flex = true;
        self
    }

    pub fn numeric(mut self) -> TableColumn {
        self.numeric = true;
        self
    }
}

#[derive(Clone)]
pub struct Cell {
    pub text: SharedString,
    pub color: Option<Rgba>,
    pub mono: bool,
}

impl Cell {
    pub fn new(text: impl Into<SharedString>) -> Cell {
        Cell {
            text: text.into(),
            color: None,
            mono: false,
        }
    }

    pub fn colored(text: impl Into<SharedString>, color: Rgba) -> Cell {
        Cell {
            text: text.into(),
            color: Some(color),
            mono: false,
        }
    }

    pub fn mono(mut self) -> Cell {
        self.mono = true;
        self
    }
}

#[derive(Clone)]
pub struct Row {
    pub id: SharedString,
    pub cells: Vec<Cell>,
}

impl Row {
    pub fn new(id: impl Into<SharedString>, cells: Vec<Cell>) -> Row {
        Row {
            id: id.into(),
            cells,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn data_table<OnRow, OnSort>(
    cx: &App,
    id: &'static str,
    columns: Arc<Vec<TableColumn>>,
    rows: Arc<Vec<Row>>,
    selected: Option<SharedString>,
    sort: Option<(usize, bool)>,
    scroll: UniformListScrollHandle,
    on_row: OnRow,
    on_sort: OnSort,
) -> impl IntoElement
where
    OnRow: Fn(usize, &mut Window, &mut App) + Clone + 'static,
    OnSort: Fn(usize, &mut Window, &mut App) + Clone + 'static,
{
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .w_full()
        .child(header(cx, columns.clone(), sort, on_sort))
        .child(body(cx, id, columns, rows, selected, scroll, on_row))
}

fn header<OnSort>(
    cx: &App,
    columns: Arc<Vec<TableColumn>>,
    sort: Option<(usize, bool)>,
    on_sort: OnSort,
) -> impl IntoElement
where
    OnSort: Fn(usize, &mut Window, &mut App) + Clone + 'static,
{
    let p = palette(cx);
    div()
        .flex()
        .flex_row()
        .items_center()
        .h(px(HEADER_HEIGHT))
        .flex_shrink_0()
        .bg(p.panel)
        .border_b_1()
        .border_color(p.border)
        .children(columns.iter().enumerate().map(|(index, column)| {
            let on_sort = on_sort.clone();
            let active = sort.map(|(i, _)| i == index).unwrap_or(false);
            let ascending = sort.map(|(_, a)| a).unwrap_or(true);
            div()
                .id(SharedString::from(format!("th-{index}")))
                .flex()
                .items_center()
                .gap_1()
                .when(column.flex, |el| el.flex_1().min_w(px(140.0)))
                .when(!column.flex, |el| el.w(px(column.width)).flex_shrink_0())
                .px_2()
                .h_full()
                .cursor_pointer()
                .text_size(px(11.0))
                .font_family(FONT_UI)
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(if active { p.text } else { p.text_muted })
                .hover(|style| style.bg(p.hover))
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    on_sort(index, window, cx);
                })
                .child(column.title.clone())
                .when(active, |el| {
                    el.child(
                        div()
                            .text_size(px(9.0))
                            .child(if ascending { "▲" } else { "▼" }),
                    )
                })
        }))
}

#[allow(clippy::too_many_arguments)]
fn body<OnRow>(
    cx: &App,
    id: &'static str,
    columns: Arc<Vec<TableColumn>>,
    rows: Arc<Vec<Row>>,
    selected: Option<SharedString>,
    scroll: UniformListScrollHandle,
    on_row: OnRow,
) -> impl IntoElement
where
    OnRow: Fn(usize, &mut Window, &mut App) + Clone + 'static,
{
    let count = rows.len();
    let palette_now = palette(cx);
    // The container owns the height; the list fills it. Without this the list
    // sizes to its content and pushes the status bar out of the window.
    div()
        .flex()
        .flex_grow(1.0)
        .min_h_0()
        .w_full()
        .overflow_hidden()
        .child(
    uniform_list(id, count, move |range, _window, cx| {
        let p = palette_now;
        let _ = cx;
        let mut items = Vec::with_capacity(range.len());
        for index in range {
            let row = &rows[index];
            let is_selected = selected.as_ref().map(|s| s == &row.id).unwrap_or(false);
            let on_row = on_row.clone();
            items.push(
                div()
                    .id(SharedString::from(format!("row-{index}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .h(px(ROW_HEIGHT))
                    .w_full()
                    .when(is_selected, |el| el.bg(p.accent_soft))
                    .hover(|style| style.bg(p.hover))
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        on_row(index, window, cx);
                    })
                    .children(row.cells.iter().zip(columns.iter()).map(|(cell, column)| {
                        div()
                            .flex()
                            .items_center()
                            .when(column.flex, |el| el.flex_1().min_w(px(140.0)))
                            .when(!column.flex, |el| el.w(px(column.width)).flex_shrink_0())
                            .px_2()
                            .when(column.numeric, |el| el.justify_end())
                            .overflow_hidden()
                            .text_size(px(12.0))
                            .font_family(if cell.mono { FONT_MONO } else { FONT_UI })
                            .text_color(cell.color.unwrap_or(p.text))
                            .child(cell.text.clone())
                    })),
            );
        }
        items
    })
    .flex_grow(1.0)
    .size_full()
    .track_scroll(&scroll),
        )
}

/// The theme colour a status cell should use.
pub fn severity_color(cx: &App, level: u8) -> Rgba {
    palette(cx).severity(level)
}
