//! A single-line text field.
//!
//! Written rather than reused so that the filter boxes, the palette and the
//! YAML finder all share one behaviour: byte-safe editing, select-all, copy and
//! paste, submit and cancel callbacks.

use gpui_kit::{
    App, ClipboardItem, Context, FocusHandle, KeyDownEvent, MouseButton, Render, SharedString,
    Window, div, prelude::*, px,
};

use crate::theme::{FONT_UI, palette};

pub struct TextBox {
    text: String,
    /// Cursor position as a character index.
    cursor: usize,
    selected: bool,
    placeholder: SharedString,
    focus: FocusHandle,
    monospace: bool,
    secure: bool,
    on_change: Option<Box<dyn Fn(&str, &mut Window, &mut App) + 'static>>,
    on_submit: Option<Box<dyn Fn(&str, &mut Window, &mut App) + 'static>>,
    on_cancel: Option<Box<dyn Fn(&mut Window, &mut App) + 'static>>,
    /// Optional list navigation: a search field that owns a result list needs
    /// the arrow keys, which a plain field would otherwise swallow.
    on_up: Option<Box<dyn Fn(&mut Window, &mut App) + 'static>>,
    on_down: Option<Box<dyn Fn(&mut Window, &mut App) + 'static>>,
}

impl TextBox {
    pub fn new(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        TextBox {
            text: String::new(),
            cursor: 0,
            selected: false,
            placeholder: placeholder.into(),
            focus: cx.focus_handle(),
            monospace: false,
            secure: false,
            on_change: None,
            on_submit: None,
            on_cancel: None,
            on_up: None,
            on_down: None,
        }
    }

    pub fn monospace(mut self, yes: bool) -> Self {
        self.monospace = yes;
        self
    }

    /// Mask the contents (API keys). Editing still uses the real characters;
    /// only the painted glyphs and clipboard copy are suppressed.
    pub fn secure(mut self, yes: bool) -> Self {
        self.secure = yes;
        self
    }

    pub fn on_change(
        mut self,
        f: impl Fn(&str, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_change = Some(Box::new(f));
        self
    }

    pub fn on_submit(mut self, f: impl Fn(&str, &mut Window, &mut App) + 'static) -> Self {
        self.on_submit = Some(Box::new(f));
        self
    }

    pub fn on_cancel(mut self, f: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_cancel = Some(Box::new(f));
        self
    }

    pub fn on_up(mut self, f: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_up = Some(Box::new(f));
        self
    }

    pub fn on_down(mut self, f: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_down = Some(Box::new(f));
        self
    }

    /// Replace the change callback after construction, which is how a parent
    /// wires itself to a field it created first.
    pub fn set_on_change(&mut self, f: Box<dyn Fn(&str, &mut Window, &mut App) + 'static>) {
        self.on_change = Some(f);
    }

    pub fn set_on_submit(&mut self, f: Box<dyn Fn(&str, &mut Window, &mut App) + 'static>) {
        self.on_submit = Some(f);
    }

    pub fn set_on_cancel(&mut self, f: Box<dyn Fn(&mut Window, &mut App) + 'static>) {
        self.on_cancel = Some(f);
    }

    pub fn set_on_up(&mut self, f: Box<dyn Fn(&mut Window, &mut App) + 'static>) {
        self.on_up = Some(f);
    }

    pub fn set_on_down(&mut self, f: Box<dyn Fn(&mut Window, &mut App) + 'static>) {
        self.on_down = Some(f);
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.text = text.into();
        self.cursor = self.text.chars().count();
        self.selected = false;
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.text.clear();
        self.cursor = 0;
        self.selected = false;
        cx.notify();
    }

    pub fn focus(&self) -> &FocusHandle {
        &self.focus
    }

    fn byte_index(&self, char_index: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_index)
            .map(|(i, _)| i)
            .unwrap_or(self.text.len())
    }

    fn emit_change(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(f) = &self.on_change {
            f(&self.text, window, cx);
        }
    }

    fn insert(&mut self, ch: char, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected {
            self.text.clear();
            self.cursor = 0;
            self.selected = false;
        }
        let at = self.byte_index(self.cursor);
        self.text.insert(at, ch);
        self.cursor += 1;
        self.emit_change(window, cx);
        cx.notify();
    }

    fn backspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected {
            self.text.clear();
            self.cursor = 0;
            self.selected = false;
        } else if self.cursor > 0 {
            let at = self.byte_index(self.cursor - 1);
            self.text.remove(at);
            self.cursor -= 1;
        }
        self.emit_change(window, cx);
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        let len = self.text.chars().count();
        match event.keystroke.key.as_str() {
            "backspace" => self.backspace(window, cx),
            "delete" => {
                if self.selected {
                    self.text.clear();
                    self.cursor = 0;
                    self.selected = false;
                    self.emit_change(window, cx);
                } else if self.cursor < len {
                    let at = self.byte_index(self.cursor);
                    self.text.remove(at);
                    self.emit_change(window, cx);
                }
                cx.notify();
            }
            "left" => {
                self.cursor = self.cursor.saturating_sub(1);
                self.selected = false;
                cx.notify();
            }
            "right" => {
                self.cursor = (self.cursor + 1).min(len);
                self.selected = false;
                cx.notify();
            }
            "home" => {
                self.cursor = 0;
                cx.notify();
            }
            "end" => {
                self.cursor = len;
                cx.notify();
            }
            "enter" => {
                if let Some(f) = &self.on_submit {
                    f(&self.text, window, cx);
                }
            }
            "up" => {
                if let Some(f) = &self.on_up {
                    f(window, cx);
                }
            }
            "down" => {
                if let Some(f) = &self.on_down {
                    f(window, cx);
                }
            }
            "escape" => {
                if let Some(f) = &self.on_cancel {
                    f(window, cx);
                }
            }
            "a" if modifiers.control || modifiers.platform => {
                self.selected = true;
                self.cursor = len;
                cx.notify();
            }
            "c" if modifiers.control || modifiers.platform => {
                if self.secure {
                    return;
                }
                let text = if self.selected {
                    self.text.clone()
                } else {
                    String::new()
                };
                if !text.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            "v" if modifiers.control || modifiers.platform => {
                if let Some(pasted) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    for ch in pasted.chars().filter(|c| !c.is_control()) {
                        let at = self.byte_index(self.cursor);
                        self.text.insert(at, ch);
                        self.cursor += 1;
                    }
                    self.selected = false;
                    self.emit_change(window, cx);
                    cx.notify();
                }
            }
            _ => {
                if modifiers.control || modifiers.platform || modifiers.alt {
                    return;
                }
                if let Some(ch) = &event.keystroke.key_char {
                    if ch.chars().count() == 1 {
                        let ch = ch.chars().next().unwrap();
                        if !ch.is_control() {
                            self.insert(ch, window, cx);
                        }
                    } else {
                        for ch in ch.chars().filter(|c| !c.is_control()) {
                            self.insert(ch, window, cx);
                        }
                    }
                }
            }
        }
    }
}

impl Render for TextBox {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        let focused = self.focus.is_focused(window);
        let chars: Vec<char> = self.text.chars().collect();
        let before: String = chars[..self.cursor.min(chars.len())].iter().collect();
        let after: String = chars[self.cursor.min(chars.len())..].iter().collect();
        let (before, after) = if self.secure {
            (
                "•".repeat(before.chars().count()),
                "•".repeat(after.chars().count()),
            )
        } else {
            (before, after)
        };
        let font = if self.monospace {
            crate::theme::FONT_MONO
        } else {
            FONT_UI
        };
        let show_caret = focused && !self.selected;

        div()
            .flex()
            .items_center()
            .gap_1()
            .h(px(28.0))
            .px_2()
            .rounded(px(6.0))
            .bg(p.elevated)
            .border_1()
            .border_color(if focused { p.accent } else { p.border })
            .text_size(px(12.0))
            .font_family(font)
            .text_color(p.text)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &gpui_kit::MouseDownEvent, window, cx| {
                    this.focus.focus(window, cx);
                    this.selected = false;
                    cx.notify();
                }),
            )
            // The hint is for an empty field that is not being edited. Once
            // the field has focus it is just text in the way of the caret.
            .when(self.text.is_empty() && !focused, |el| {
                el.child(
                    div()
                        .text_color(p.text_faint)
                        .child(self.placeholder.clone()),
                )
            })
            .when(!self.text.is_empty(), |el| el.child(before))
            .when(show_caret, |el| {
                el.child(div().w(px(1.5)).h(px(14.0)).bg(p.accent))
            })
            .when(!after.is_empty(), |el| el.child(after))
            .when(self.selected && !self.text.is_empty(), |el| {
                el.child(
                    div()
                        .text_color(p.text_muted)
                        .text_size(px(10.0))
                        .child("selected"),
                )
            })
    }
}
