//! Code surfaces: YAML with a line-number gutter, and the log tail.
//!
//! Both render through `uniform_list`, so a 20 000-line manifest or a busy log
//! stream costs the same as a short one.

use gpui_kit::{App, Rgba, SharedString, UniformListScrollHandle, div, prelude::*, px, uniform_list};

use crate::theme::{FONT_MONO, palette};

const LINE_HEIGHT: f32 = 18.0;
const GUTTER: f32 = 48.0;

/// Render YAML with a light hand: keys, values and comments are distinguished,
/// nothing more. A Kubernetes IDE reads structure, not decoration.
pub fn yaml_view(
    cx: &App,
    text: &str,
    scroll: UniformListScrollHandle,
) -> impl IntoElement {
    let lines: Vec<Vec<(String, Rgba)>> = text
        .lines()
        .map(|line| highlight_line(line, palette(cx)))
        .collect();
    code_body(cx, "yaml", lines, scroll, true)
}

pub fn code_body(
    cx: &App,
    id: &'static str,
    lines: Vec<Vec<(String, Rgba)>>,
    scroll: UniformListScrollHandle,
    gutter: bool,
) -> impl IntoElement {
    let p = palette(cx);
    let count = lines.len();
    let lines = std::sync::Arc::new(lines);
    let gutter = gutter;
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .bg(p.bg)
        .children(vec![
            uniform_list(id, count, move |range, _window, _cx| {
                let mut items = Vec::with_capacity(range.len());
                for index in range {
                    let spans = &lines[index];
                    items.push(
                        div()
                            .flex()
                            .flex_row()
                            .items_start()
                            .h(px(LINE_HEIGHT))
                            .w_full()
                            .when(gutter, |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .justify_end()
                                        .w(px(GUTTER))
                                        .pr(px(8.0))
                                        .flex_shrink_0()
                                        .text_color(p.text_faint)
                                        .text_size(px(11.0))
                                        .font_family(FONT_MONO)
                                        .child(SharedString::from((index + 1).to_string())),
                                )
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .pl(px(6.0))
                                    .text_size(px(12.0))
                                    .font_family(FONT_MONO)
                                    .children(spans.iter().map(|(text, color)| {
                                        div()
                                            .flex_shrink_0()
                                            .text_color(*color)
                                            .child(SharedString::from(text.clone()))
                                    })),
                            ),
                    );
                }
                items
            })
            .flex_grow(1.0)
            .size_full()
            .track_scroll(&scroll),
        ])
}

fn highlight_line(line: &str, p: crate::theme::Palette) -> Vec<(String, Rgba)> {
    let mut out = Vec::new();
    let trimmed = line.trim_start();
    let indent = &line[..line.len() - trimmed.len()];
    if !indent.is_empty() {
        out.push((indent.to_string(), p.text));
    }
    if trimmed.is_empty() {
        out.push((" ".to_string(), p.text));
        return out;
    }
    if trimmed.starts_with('#') {
        out.push((trimmed.to_string(), p.text_faint));
        return out;
    }
    let (prefix, rest) = if let Some(stripped) = trimmed.strip_prefix("- ") {
        ("- ", stripped)
    } else {
        ("", trimmed)
    };
    if !prefix.is_empty() {
        out.push((prefix.to_string(), p.purple));
    }
    if let Some(colon) = rest.find(':') {
        let (key, value) = rest.split_at(colon);
        if key.len() < 80 && !key.contains("://") && !key.contains(' ') {
            out.push((key.to_string(), p.info));
            let (colon_char, value) = value.split_at(1);
            out.push((colon_char.to_string(), p.text_faint));
            push_value(value, p, &mut out);
            return out;
        }
    }
    push_value(rest, p, &mut out);
    out
}

fn push_value(value: &str, p: crate::theme::Palette, out: &mut Vec<(String, Rgba)>) {
    let trimmed = value.trim_start();
    let lead = &value[..value.len() - trimmed.len()];
    if !lead.is_empty() {
        out.push((lead.to_string(), p.text));
    }
    if trimmed.is_empty() {
        return;
    }
    let color = if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        p.success
    } else if trimmed == "true" || trimmed == "false" || trimmed == "null" {
        p.orange
    } else if trimmed.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
        p.warning
    } else if trimmed.starts_with('[') || trimmed.starts_with('{') {
        p.text_muted
    } else {
        p.text
    };
    out.push((trimmed.to_string(), color));
}

/// One log line, split into a timestamp, a level and a message.
#[derive(Clone)]
pub struct LogLine {
    pub text: String,
    pub level: LogLevel,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn parse(line: &str) -> LogLevel {
        let upper = line.to_ascii_uppercase();
        if upper.contains("ERROR") || upper.contains("FATAL") || upper.contains("PANIC") {
            LogLevel::Error
        } else if upper.contains("WARN") {
            LogLevel::Warn
        } else if upper.contains("DEBUG") || upper.contains("TRACE") {
            LogLevel::Debug
        } else {
            LogLevel::Info
        }
    }

    pub fn color(&self, p: crate::theme::Palette) -> Rgba {
        match self {
            LogLevel::Debug => p.text_faint,
            LogLevel::Info => p.text,
            LogLevel::Warn => p.warning,
            LogLevel::Error => p.danger,
        }
    }
}

pub fn log_view(
    cx: &App,
    id: &'static str,
    lines: &[LogLine],
    scroll: UniformListScrollHandle,
) -> impl IntoElement {
    let p = palette(cx);
    let rows: Vec<Vec<(String, Rgba)>> = lines
        .iter()
        .map(|line| {
            let mut spans: Vec<(String, Rgba)> = Vec::new();
            // Timestamp prefix, if the line starts with one.
            if let Some(space) = line.text.find(' ') {
                let (head, rest) = line.text.split_at(space);
                if head.contains('T') || head.contains(':') {
                    spans.push((head.to_string(), p.text_faint));
                    spans.push((rest.to_string(), line.level.color(p)));
                    return spans;
                }
            }
            spans.push((line.text.clone(), line.level.color(p)));
            spans
        })
        .collect();
    code_body(cx, id, rows, scroll, false)
}

/// A horizontal rule with a label, used to separate sections of a log.
pub fn rule(cx: &App, label: impl Into<SharedString>) -> impl IntoElement {
    let p = palette(cx);
    div()
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .py_1()
        .child(div().flex_1().h(px(1.0)).bg(p.border))
        .child(
            div()
                .text_size(px(10.0))
                .text_color(p.text_faint)
                .child(label.into()),
        )
        .child(div().flex_1().h(px(1.0)).bg(p.border))
}
