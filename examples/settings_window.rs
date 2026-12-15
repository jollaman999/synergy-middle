//! Opens the settings window without a person at the keyboard, for checking
//! it under a virtual X server.
//!
//! settings_window CONFIG [UPSTREAM MODE POLLING_RATE]
//! settings_window CONFIG --switch MODE[,MODE...]
//!
//! With UPSTREAM MODE POLLING_RATE the form is filled in and saved after
//! 3 s. With --switch the form's mode is set to each MODE in turn, one every
//! 2 s, without saving. The window closes by itself after 6 s, or 2 s after
//! the last switch.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use eframe::egui;
use synergy_middle::config::{Mode, parse_rate};
use synergy_middle::settings_ui::{self, SettingsApp};

struct Fill {
    upstream: String,
    mode: Mode,
    polling_rate: u32,
}

struct Driver {
    app: SettingsApp,
    started: Instant,
    fill: Option<Fill>,
    switch: Vec<Mode>,
    switched: usize,
    close_at: Duration,
}

fn parse_mode(mode: &str) -> Mode {
    if mode == "adaptive" {
        Mode::Adaptive
    } else {
        Mode::Fixed
    }
}

impl eframe::App for Driver {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let elapsed = self.started.elapsed();
        if elapsed >= Duration::from_secs(3)
            && let Some(fill) = self.fill.take()
        {
            let form = self.app.form_mut();
            form.upstream = fill.upstream;
            form.mode = fill.mode;
            form.polling_rate = fill.polling_rate;
            let ok = self.app.save();
            println!("save: {}", if ok { "ok" } else { "failed" });
            if let Some(e) = self.app.error() {
                println!("error: {e}");
            }
        }
        if let Some(&mode) = self.switch.get(self.switched)
            && elapsed >= Duration::from_secs(2 * (self.switched as u64 + 1))
        {
            self.switched += 1;
            let form = self.app.form_mut();
            form.mode = mode;
            println!(
                "mode: {}, range: {}..{}",
                mode.as_str(),
                form.min_polling_rate,
                form.max_polling_rate
            );
        }
        if elapsed >= self.close_at {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.app.ui(ui, frame);
        ui.ctx().request_repaint_after(Duration::from_millis(200));
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut switch = Vec::new();
    let fill = match args.as_slice() {
        [_] => None,
        [_, flag, modes] if flag == "--switch" => {
            switch = modes.split(',').map(parse_mode).collect();
            None
        }
        [_, upstream, mode, rate] => Some(Fill {
            upstream: upstream.clone(),
            mode: parse_mode(mode),
            polling_rate: match parse_rate("POLLING_RATE", rate) {
                Ok(hz) => hz,
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::from(2);
                }
            },
        }),
        _ => {
            eprintln!(
                "usage: settings_window CONFIG [UPSTREAM MODE POLLING_RATE | --switch MODE[,MODE...]]"
            );
            return ExitCode::from(2);
        }
    };
    let path = PathBuf::from(&args[0]);
    let app = SettingsApp::new(&path);
    if let Some(e) = app.error() {
        println!("load error: {e}");
    }
    let driver = Driver {
        app,
        started: Instant::now(),
        fill,
        close_at: Duration::from_secs(if switch.is_empty() {
            6
        } else {
            2 * (switch.len() as u64 + 1)
        }),
        switch,
        switched: 0,
    };
    match eframe::run_native(
        settings_ui::TITLE,
        settings_ui::native_options(),
        Box::new(|_| Ok(Box::new(driver))),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cannot open the settings window: {e}");
            ExitCode::FAILURE
        }
    }
}
