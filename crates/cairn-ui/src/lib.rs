//! Cairn's interface layer: theme, widget kit and the shapes the workbench
//! composes. Nothing here knows about Kubernetes; nothing here touches the core
//! runtime. That separation is what lets a pane be replaced without the rest of
//! the workbench noticing.

pub mod theme;
pub mod widget;

pub use theme::{Palette, Theme, palette, theme};
