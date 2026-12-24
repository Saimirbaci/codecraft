//! `codecraft-containers`: the Code Craft Containers window (see `--help`).

// Release builds on Windows open no console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use codecraft_containers_app::{Args, MonitorApp, TITLE, args::USAGE};

fn main() -> eframe::Result {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let args = match Args::parse(std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned())) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("codecraft-containers: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    if args.help {
        print!("{USAGE}");
        return Ok(());
    }
    if args.version {
        println!("codecraft-containers {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(TITLE)
        .with_app_id("dev.codecraft.CodeCraft.containers")
        .with_inner_size([1240.0, 780.0])
        .with_min_inner_size([720.0, 420.0]);
    if let Some(icon) = codecraft_ui_egui::app_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native(TITLE, options, Box::new(move |cc| Ok(Box::new(MonitorApp::new(&cc.egui_ctx, args)))))
}
