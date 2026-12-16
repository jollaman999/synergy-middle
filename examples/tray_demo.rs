//! Shows the tray icon and drives it from stdin, for trying the tray
//! without a relay.
//!
//!     cargo run --example tray_demo
//!
//! Commands, one per line: `waiting`, `connected`, `unreachable`,
//! `config-error`, `rate <hz>`, `fixed`, `adaptive`, `signal <text>`,
//! `error <text>`, `trace <path>`, `lang <code>` (auto, en, ko, ja, zh-CN,
//! zh-TW, de, fr, es), `installed`, `not-installed`, `clear`. Actions chosen in the tray are
//! printed as `action: <name>`. Quit from the tray or end of input exits.

use std::io::BufRead;
use std::sync::mpsc;
use std::time::Duration;

use synergy_middle::config::Mode;
use synergy_middle::i18n;
use synergy_middle::tray::{self, State, TrayAction, TrayStatus};

fn apply(status: &mut TrayStatus, line: &str) -> Result<(), String> {
    let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
    match cmd {
        "waiting" => status.state = State::WaitingForClient,
        "connected" => status.state = State::Connected,
        "unreachable" => status.state = State::UpstreamUnreachable,
        "config-error" => status.state = State::ConfigError,
        "rate" => status.polling_rate_hz = arg.parse().map_err(|e| format!("rate: {e}"))?,
        "fixed" => status.mode = Mode::Fixed,
        "adaptive" => status.mode = Mode::Adaptive,
        "signal" => status.adaptive_signal = Some(arg.to_string()),
        "error" => status.last_error = Some(arg.to_string()),
        "trace" => status.trace = Some(arg.to_string()),
        "lang" => status.lang = i18n::parse_choice("lang", arg)?.resolve(),
        "installed" => status.installed = true,
        "not-installed" => status.installed = false,
        "clear" => {
            status.adaptive_signal = None;
            status.last_error = None;
            status.trace = None;
        }
        _ => return Err(format!("unknown command: {line}")),
    }
    Ok(())
}

fn main() {
    tray::with_event_loop(demo);
}

/// The demo itself; on macOS it runs beside the main thread's event loop.
fn demo() {
    let mut status = TrayStatus {
        state: State::WaitingForClient,
        polling_rate_hz: 1000,
        mode: Mode::Adaptive,
        adaptive_signal: None,
        last_error: None,
        trace: None,
        clipboard: None,
        lang: i18n::detect(),
        update: Default::default(),
        installed: false,
    };
    let (tx, rx) = mpsc::channel();
    let Some(handle) = tray::spawn(status.clone(), tx) else {
        println!("tray: none");
        std::process::exit(1);
    };
    println!("tray: {}", handle.kind());

    let (line_tx, line_rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if line_tx.send(line).is_err() {
                break;
            }
        }
    });

    loop {
        while let Ok(action) = rx.try_recv() {
            println!("action: {action:?}");
            if action == TrayAction::Quit {
                return;
            }
        }
        match line_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => match apply(&mut status, line.trim()) {
                Ok(()) => {
                    handle.update(status.clone());
                    println!("status: {}", status.tooltip());
                }
                Err(e) => eprintln!("{e}"),
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}
