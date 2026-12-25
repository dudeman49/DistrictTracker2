#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod clock;
mod config;
mod games;
mod history;
mod mouse;
mod names;
mod system;
mod tracker;
mod tray;
mod updates;
mod web;

use eframe::egui;

fn main() -> eframe::Result {
    if !system::claim_single_instance(&config::Config::dir()) {
        return Ok(());
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([460.0, 620.0])
            .with_min_inner_size([360.0, 320.0])
            .with_icon(tray::icon(64)),
        ..Default::default()
    };
    eframe::run_native(
        system::APP_NAME,
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    )
}
