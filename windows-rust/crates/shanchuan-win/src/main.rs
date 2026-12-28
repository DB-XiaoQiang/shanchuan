#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod fonts;
mod overlay;
mod platform;
mod ui;

use std::sync::Arc;
use std::thread;

use eframe::egui;
use shanchuan_core::updater::cleanup_old_update_binaries;

use crate::app::ShanchuanApp;
use crate::platform::SingleInstanceGuard;

fn load_window_icon() -> Option<Arc<egui::IconData>> {
    let bytes = include_bytes!("../assets/app.png");
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Some(Arc::new(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    }))
}

fn main() -> eframe::Result<()> {
    let Some(instance_guard) = SingleInstanceGuard::acquire() else {
        return Ok(());
    };

    // Clean up any leftover backup executable from a previous in-place update without blocking UI startup.
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(dir) = exe_path.parent().map(|p| p.to_path_buf()) {
            thread::spawn(move || cleanup_old_update_binaries(&dir));
        }
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("闪传")
        .with_inner_size([960.0, 660.0])
        .with_min_inner_size([760.0, 520.0])
        .with_drag_and_drop(true);
    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let mut guard_slot = Some(instance_guard);
    eframe::run_native(
        "闪传",
        options,
        Box::new(move |cc| {
            let guard = guard_slot
                .take()
                .expect("SingleInstanceGuard already consumed");
            Ok(Box::new(ShanchuanApp::new(cc, guard)))
        }),
    )
}
