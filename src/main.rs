#![windows_subsystem = "windows"] // no console window
mod app;
mod audio;
mod files;
mod hdr;
mod hwenc;
mod people;
mod playback;
mod protocol;
mod room;
mod screen;
mod selftest;
mod signaling;
mod update;
mod video;
mod view;
mod wgc;
mod win;

fn main() -> eframe::Result {
    // Helper processes started by the self-test / benchmark.
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--testtone") => { selftest::tone(args[2].parse().unwrap_or(440.0)); return Ok(()); }
        Some("--testwindow") => return selftest::test_window(),
        Some("--testcrash") => { selftest::crash_dummy(&args[2]); return Ok(()); }
        Some("--oldtest") => { print!("{}", selftest::run_old(&args[2])); return Ok(()); }
        Some("--testviewer") => { selftest::headless_viewer(&args[2]); return Ok(()); }
        Some("--cpubench") => { print!("{}", selftest::cpu_bench()); return Ok(()); }
        _ => {}
    }
    if std::env::args().any(|a| a == "--selftest" || a == "--filetest" || a == "--peopletest" || a == "--swaptest" || a == "--windowtest") {
        let report = match args[1].as_str() { "--filetest" => selftest::run_files(), "--peopletest" => selftest::run_people(), "--swaptest" => selftest::run_swap(), "--windowtest" => selftest::run_window(), _ => selftest::run() };
        let path = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("selftest.txt")));
        if let Some(p) = path { let _ = std::fs::write(p, &report); }
        print!("{report}");
        std::process::exit(if report.contains("ALL PASSED") { 0 } else { 1 });
    }
    update::clean_up();
    std::thread::spawn(files::clean_up);
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("HQ ScreenShare")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([800.0, 500.0])
            .with_active(std::env::var_os("HQSS_DEMO").is_none())
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native("HQ ScreenShare", options, Box::new(|cc| Ok(Box::new(app::App::new(cc)))))
}
