//! Cairn — a Kubernetes IDE.
//!
//! The window is a workbench over a running composition: a cluster component, a
//! catalog component and one fiber per open pane. Nothing in the process is
//! rebuilt when a pane opens or closes; the runtime reverts what the pane
//! installed and the rest keeps running.

mod app;
mod prefs;
mod startup;
mod state;
mod views;

use gpui_kit::prelude::*;
use gpui_kit::{Bounds, px, size};

fn main() {
    // Before anything else: a failure from here on has somewhere to go.
    startup::install_panic_hook();
    startup::init_logging();
    // Discovery runs before the window exists, and every caller of it
    // (settings, the session menu, the cluster component) must see the files
    // the operator named in a previous run.
    prefs::apply_kubeconfig_files();

    if let Some(argument) = std::env::args().nth(1) {
        match argument.as_str() {
            "--version" | "-V" => {
                println!("Cairn {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--diagnose" => {
                // Deliberately does not open a window: this is what a user runs
                // when the window will not open, so it must not depend on one.
                println!("{}", startup::diagnose());
                return;
            }
            "--help" | "-h" => {
                println!(
                    "Cairn {}\n\n\
                     Usage: Cairn [--diagnose] [--version]\n\n  \
                     --diagnose  print renderer and environment details, no window\n  \
                     --version   print the version\n\n\
                     Environment:\n  \
                     CAIRN_CONNECT=demo   use the simulated cluster\n  \
                     CAIRN_WINDOW=WxH     open windowed at that size\n  \
                     CAIRN_LOG=debug      more logging (startup.log next to the prefs)",
                    env!("CARGO_PKG_VERSION")
                );
                return;
            }
            _ => {}
        }
    }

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

            startup::open_workbench(cx, bounds, requested);
        });
}
