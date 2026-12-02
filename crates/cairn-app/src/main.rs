//! Cairn — a Kubernetes IDE.
//!
//! The window is a workbench over a running composition: a cluster component, a
//! catalog component and one fiber per open pane. Nothing in the process is
//! rebuilt when a pane opens or closes; the runtime reverts what the pane
//! installed and the rest keeps running.

mod app;
mod prefs;
mod state;
mod views;

use gpui_kit::prelude::*;
use gpui_kit::{Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(|cx| {
            gpui_kit::init(cx);
            cairn_ui::theme::init(cx);

            // Size to the display we actually have: an IDE that opens larger than
            // the screen is an IDE whose status bar you never see.
            // A fixed size is useful for documentation screenshots and for
            // environments whose virtual screen is larger than the visible
            // framebuffer: CAIRN_WINDOW=1200x760.
            let requested = std::env::var("CAIRN_WINDOW").ok().and_then(|spec| {
                let (w, h) = spec.split_once('x')?;
                Some(size(px(w.parse::<f32>().ok()?), px(h.parse::<f32>().ok()?)))
            });
            let bounds = Bounds::centered(
                None,
                requested.unwrap_or(size(px(1440.0), px(880.0))),
                cx,
            );
            let options = WindowOptions {
                window_bounds: Some(match requested {
                    Some(_) => WindowBounds::Windowed(bounds),
                    None => WindowBounds::Maximized(bounds),
                }),
                titlebar: Some(TitlebarOptions {
                    title: Some("Cairn".into()),
                    appears_transparent: false,
                    traffic_light_position: None,
                }),
                ..Default::default()
            };

            let opened = gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| app::Cairn::new(window, cx))
            });
            if let Err(error) = opened {
                eprintln!("cairn: failed to open window: {error}");
            }
        });
}
