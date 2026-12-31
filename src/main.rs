#![forbid(unsafe_code)]
#![deny(clippy::all)]

mod app;
mod compress;
mod error;
mod index;
mod messages;
mod pipeline;
mod preview;
mod probe;
mod process;
mod report;
mod storage;
mod utils;

use eframe::NativeOptions;

fn main() -> eframe::Result {
    env_logger::init();

    let options = NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 750.0])
            .with_min_inner_size([800.0, 500.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Flow",
        options,
        Box::new(|_cc| Ok(Box::new(app::FlowApp::default()))),
    )
}
