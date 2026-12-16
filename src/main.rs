#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;

use synergy_middle::app::{self, Options};
use synergy_middle::config::{self, RawConfig};
use synergy_middle::i18n;
use synergy_middle::info_ui;
use synergy_middle::settings_ui;
use synergy_middle::setup::{self, Action};
use synergy_middle::setup_ui;
use synergy_middle::tray;
use synergy_middle::update::{self, Policy};

const USAGE: &str = "\
usage: synergy-middle [--config FILE] [options]

Settings come from the config file (default ~/.config/synergy-middle/config.yaml,
on Windows %APPDATA%\\synergy-middle\\config.yaml, on macOS
~/Library/Application Support/synergy-middle/config.yaml) and the options
below; an option given here wins over the file. Each option may be given once.
Rates are in Hz: 125, 250, 500, 1000, 2000, 4000 or 8000.

  --config FILE              YAML config file to read
  --listen IP:PORT           where the local Synergy client connects (default 127.0.0.1:24800)
  --upstream HOST:PORT       the real Synergy server (required, here or in the file)
  --mode adaptive|fixed      follow the desktop backlog, or keep one rate
                             (default adaptive)
  --polling-rate HZ          most cursor moves per second sent to the client;
                             the starting rate in adaptive mode (default 1000)
  --min-polling-rate HZ      lowest rate adaptive mode may pick (default 250)
  --max-polling-rate HZ      highest rate adaptive mode may pick (default 8000)
  --smoothing true|false     spread moves the network bunched up over the
                             ticks, up to two ticks later (default true)
  --clipboard true|false     share the clipboard through the desktop portal
                             (default true; Windows and macOS have false
                             only)
  --trace FILE               record cursor timing to FILE (no positions or
                             key data); the tray can also start and stop it
  --language LANG            language of the tray and the settings window:
                             auto (the system language), en, ko, ja, zh-CN,
                             zh-TW, de, fr or es (default auto)
  --update notify|off        look for new releases once a day and offer them
                             in the tray, or only when asked in the info
                             window (default notify)
  --no-tray                  run without a tray icon
  --settings                 open the settings window
  --info                     open the info window: version and what the
                             running relay is doing
  --setup                    open the window that installs synergy-middle
                             for this user, or uninstalls it when installed
  --install                  install it for this user: the program, start
                             at login, the menu entry and a config file if
                             there is none (the places install.sh,
                             install.ps1 and install-mac.sh use)
  --uninstall [--purge]      stop and remove it; the config file stays
                             unless --purge is given
  --version                  print the version
  --help                     print this help";

#[derive(Debug, Default, PartialEq)]
struct Args {
    cli: RawConfig,
    config: Option<PathBuf>,
    settings: bool,
    info: bool,
    no_tray: bool,
    trace: Option<PathBuf>,
    setup: bool,
    install: bool,
    uninstall: bool,
    purge: bool,
    /// Hidden: given by the relay that installed an update to the one it
    /// starts.
    after_update: bool,
    /// Hidden: given by the setup window to the install or uninstall it runs
    /// as administrator.
    handoff: setup::Handoff,
}

#[derive(Debug, PartialEq)]
enum Exit {
    Usage(String),
    Help,
    Version,
}

fn rate(flag: &str, v: String) -> Result<u32, Exit> {
    config::parse_rate(flag, &v).map_err(Exit::Usage)
}

fn pid(flag: &str, v: String) -> Result<u32, Exit> {
    v.parse()
        .map_err(|_| Exit::Usage(format!("{flag} takes a process id, not {v}")))
}

fn parse_args(argv: impl IntoIterator<Item = String>) -> Result<Args, Exit> {
    let mut out = Args::default();
    let mut seen: Vec<String> = Vec::new();
    let mut args = argv.into_iter();
    while let Some(flag) = args.next() {
        if seen.contains(&flag) {
            return Err(Exit::Usage(format!("{flag} is given more than once")));
        }
        seen.push(flag.clone());
        let mut value = || {
            args.next()
                .ok_or_else(|| Exit::Usage(format!("{flag} needs a value")))
        };
        match flag.as_str() {
            "--config" => out.config = Some(PathBuf::from(value()?)),
            "--listen" => out.cli.listen = Some(value()?),
            "--upstream" => out.cli.upstream = Some(value()?),
            "--mode" => out.cli.mode = Some(value()?),
            "--polling-rate" => out.cli.polling_rate = Some(rate(&flag, value()?)?),
            "--min-polling-rate" => out.cli.min_polling_rate = Some(rate(&flag, value()?)?),
            "--max-polling-rate" => out.cli.max_polling_rate = Some(rate(&flag, value()?)?),
            "--smoothing" => {
                out.cli.smoothing =
                    Some(config::parse_smoothing(&flag, &value()?).map_err(Exit::Usage)?)
            }
            "--clipboard" => {
                out.cli.clipboard =
                    Some(config::parse_smoothing(&flag, &value()?).map_err(Exit::Usage)?)
            }
            "--trace" => out.trace = Some(PathBuf::from(value()?)),
            "--language" => {
                out.cli.language = Some(i18n::parse_choice(&flag, &value()?).map_err(Exit::Usage)?)
            }
            "--update" => {
                out.cli.update = Some(Policy::parse(&flag, &value()?).map_err(Exit::Usage)?)
            }
            update::AFTER_UPDATE => out.after_update = true,
            setup::WINDOW_PID_FLAG => out.handoff.window = Some(pid(&flag, value()?)?),
            setup::RELAY_PID_FLAG => out.handoff.relay = Some(pid(&flag, value()?)?),
            setup::PROFILE_FLAG => out.handoff.profile = Some(value()?),
            "--no-tray" => out.no_tray = true,
            "--settings" => out.settings = true,
            "--info" => out.info = true,
            setup_ui::FLAG => out.setup = true,
            setup::INSTALL_FLAG => out.install = true,
            setup::UNINSTALL_FLAG => out.uninstall = true,
            setup::PURGE_FLAG => out.purge = true,
            "-V" | "--version" => return Err(Exit::Version),
            "-h" | "--help" => return Err(Exit::Help),
            _ => return Err(Exit::Usage(format!("unknown option {flag}"))),
        }
    }
    if out.settings && out.info {
        return Err(Exit::Usage(
            "--settings and --info open different windows: give one".into(),
        ));
    }
    if out.purge && !out.uninstall {
        return Err(Exit::Usage("--purge goes with --uninstall".into()));
    }
    if out.handoff != setup::Handoff::default() && !out.install && !out.uninstall {
        let flag = seen.iter().find(|f| {
            [
                setup::WINDOW_PID_FLAG,
                setup::RELAY_PID_FLAG,
                setup::PROFILE_FLAG,
            ]
            .contains(&f.as_str())
        });
        return Err(Exit::Usage(format!(
            "{} goes with --install or --uninstall",
            flag.map_or("", String::as_str)
        )));
    }
    let own = [
        (out.setup, setup_ui::FLAG),
        (out.install, setup::INSTALL_FLAG),
        (out.uninstall, setup::UNINSTALL_FLAG),
    ];
    if let Some((_, flag)) = own.iter().find(|(given, _)| *given) {
        let alone = Args {
            setup: out.setup,
            install: out.install,
            uninstall: out.uninstall,
            purge: out.purge,
            handoff: out.handoff.clone(),
            ..Args::default()
        };
        if out != alone || own.iter().filter(|(given, _)| *given).count() > 1 {
            return Err(Exit::Usage(format!("{flag} takes no other options")));
        }
    }
    Ok(out)
}

fn main() -> ExitCode {
    #[cfg(windows)]
    app::console::attach();
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(Exit::Version) => {
            println!("synergy-middle {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(Exit::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(Exit::Usage(e)) => {
            eprintln!("{e}");
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    if args.settings {
        let Some(path) = args.config.or_else(config::default_path) else {
            eprintln!("no config file path: pass --config FILE");
            return ExitCode::from(2);
        };
        let from_relay = std::env::var_os(settings_ui::FROM_RELAY_ENV).is_some();
        return settings_ui::run(&path, from_relay);
    }
    if args.info {
        return info_ui::run(args.config.or_else(config::default_path).as_deref());
    }
    if args.setup {
        return setup_ui::run();
    }
    if args.install {
        return setup::cli(Action::Install, &args.handoff);
    }
    if args.uninstall {
        return setup::cli(Action::Uninstall { purge: args.purge }, &args.handoff);
    }
    let opts = Options {
        cli: args.cli,
        config: args.config,
        tray: !args.no_tray,
        trace: args.trace,
        after_update: args.after_update,
    };
    if opts.tray {
        return tray::with_event_loop(move || app::run(opts));
    }
    app::run(opts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use synergy_middle::i18n::Choice;

    fn parse(args: &[&str]) -> Result<Args, Exit> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn reads_every_option() {
        let a = parse(&[
            "--config",
            "c.yaml",
            "--listen",
            "127.0.0.1:24801",
            "--upstream",
            "192.0.2.10:24800",
            "--mode",
            "adaptive",
            "--polling-rate",
            "500",
            "--min-polling-rate",
            "250",
            "--max-polling-rate",
            "2000",
            "--smoothing",
            "false",
            "--clipboard",
            "false",
            "--no-tray",
            "--trace",
            "t.tsv",
            "--language",
            "zh-TW",
            "--update",
            "off",
            "--after-update",
        ])
        .unwrap();
        assert_eq!(
            a,
            Args {
                cli: RawConfig {
                    listen: Some("127.0.0.1:24801".into()),
                    upstream: Some("192.0.2.10:24800".into()),
                    mode: Some("adaptive".into()),
                    polling_rate: Some(500),
                    min_polling_rate: Some(250),
                    max_polling_rate: Some(2000),
                    smoothing: Some(false),
                    clipboard: Some(false),
                    language: Some(Choice::Lang(i18n::Lang::ZhTw)),
                    update: Some(Policy::Off),
                },
                config: Some(PathBuf::from("c.yaml")),
                settings: false,
                info: false,
                no_tray: true,
                trace: Some(PathBuf::from("t.tsv")),
                after_update: true,
                ..Args::default()
            }
        );
        assert!(parse(&["--settings"]).unwrap().settings);
        assert!(!parse(&["--settings"]).unwrap().no_tray);
        let info = parse(&["--info"]).unwrap();
        assert!(info.info && !info.settings);
        match parse(&["--settings", "--info"]) {
            Err(Exit::Usage(e)) => assert!(e.contains("give one"), "{e}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn install_and_uninstall_stand_alone() {
        let i = parse(&["--install"]).unwrap();
        assert!(i.install && !i.uninstall && !i.purge);
        let u = parse(&["--uninstall"]).unwrap();
        assert!(u.uninstall && !u.purge);
        let p = parse(&["--uninstall", "--purge"]).unwrap();
        assert!(p.uninstall && p.purge);
        assert_eq!(parse(&["--purge", "--uninstall"]).unwrap(), p);
        assert!(parse(&["--setup"]).unwrap().setup);
        for (args, want) in [
            (&["--purge"][..], "--purge goes with --uninstall"),
            (&["--install", "--purge"], "--purge goes with --uninstall"),
            (
                &["--install", "--uninstall"],
                "--install takes no other options",
            ),
            (&["--setup", "--install"], "--setup takes no other options"),
            (
                &["--install", "--no-tray"],
                "--install takes no other options",
            ),
            (
                &["--uninstall", "--config", "c.yaml"],
                "--uninstall takes no other options",
            ),
            (&["--setup", "--settings"], "--setup takes no other options"),
            (
                &["--install", "--install"],
                "--install is given more than once",
            ),
        ] {
            match parse(args) {
                Err(Exit::Usage(e)) => assert_eq!(e, want, "{args:?}"),
                other => panic!("{args:?} -> {other:?}"),
            }
        }
    }

    #[test]
    fn the_setup_windows_hidden_options_go_with_install_and_uninstall_only() {
        let u = parse(&[
            "--uninstall",
            "--purge",
            "--window-pid",
            "12",
            "--relay-pid",
            "34",
            "--for-profile",
            r"C:\Users\a b\AppData\Local",
        ])
        .unwrap();
        assert!(u.uninstall && u.purge);
        assert_eq!(
            u.handoff,
            setup::Handoff {
                window: Some(12),
                relay: Some(34),
                profile: Some(r"C:\Users\a b\AppData\Local".into()),
            }
        );
        let i = parse(&["--install", "--window-pid", "12"]).unwrap();
        assert_eq!(i.handoff.window, Some(12));
        assert_eq!(
            parse(&["--install"]).unwrap().handoff,
            setup::Handoff::default()
        );
        for (args, want) in [
            (
                &["--window-pid", "12"][..],
                "--window-pid goes with --install or --uninstall",
            ),
            (
                &["--setup", "--for-profile", "/home/a"],
                "--for-profile goes with --install or --uninstall",
            ),
            (
                &["--relay-pid", "1", "--no-tray"],
                "--relay-pid goes with --install or --uninstall",
            ),
            (
                &["--install", "--window-pid", "x"],
                "--window-pid takes a process id, not x",
            ),
            (&["--uninstall", "--relay-pid"], "--relay-pid needs a value"),
            (
                &["--install", "--window-pid", "1", "--no-tray"],
                "--install takes no other options",
            ),
        ] {
            match parse(args) {
                Err(Exit::Usage(e)) => assert_eq!(e, want, "{args:?}"),
                other => panic!("{args:?} -> {other:?}"),
            }
        }
        for flag in [
            setup::WINDOW_PID_FLAG,
            setup::RELAY_PID_FLAG,
            setup::PROFILE_FLAG,
        ] {
            assert!(!USAGE.contains(flag), "{flag} is hidden");
        }
    }

    #[test]
    fn the_same_option_twice_is_an_error() {
        for args in [
            &["--polling-rate", "250", "--polling-rate", "500"][..],
            &["--no-tray", "--no-tray"],
            &["--upstream", "a:1", "--upstream", "a:1"],
            &["--trace", "a", "--trace", "b"],
            &["--smoothing", "true", "--smoothing", "true"],
            &["--clipboard", "false", "--clipboard", "false"],
            &["--language", "ko", "--language", "ja"],
            &["--info", "--info"],
            &["--update", "off", "--update", "off"],
        ] {
            match parse(args) {
                Err(Exit::Usage(e)) => assert!(e.contains("more than once"), "{e}"),
                other => panic!("{args:?} -> {other:?}"),
            }
        }
    }

    #[test]
    fn bad_rates_and_options_are_errors() {
        for bad in ["0", "124", "126", "250.0", "0x7D", "0o175", "-250", "8001"] {
            match parse(&["--polling-rate", bad]) {
                Err(Exit::Usage(e)) => {
                    assert!(e.contains("125, 250, 500, 1000, 2000, 4000, 8000"), "{e}")
                }
                other => panic!("{bad} -> {other:?}"),
            }
        }
        assert!(matches!(
            parse(&["--interval-ms", "4"]),
            Err(Exit::Usage(_))
        ));
        assert!(matches!(parse(&["--polling-rate"]), Err(Exit::Usage(_))));
        assert!(matches!(parse(&["--trace"]), Err(Exit::Usage(_))));
        for bad in ["on", "off", "yes", "1", "True", ""] {
            match parse(&["--smoothing", bad]) {
                Err(Exit::Usage(e)) => {
                    assert!(e.contains("--smoothing must be true or false"), "{e}")
                }
                other => panic!("{bad} -> {other:?}"),
            }
        }
        assert!(matches!(parse(&["--smoothing"]), Err(Exit::Usage(_))));
        match parse(&["--clipboard", "yes"]) {
            Err(Exit::Usage(e)) => assert!(e.contains("--clipboard must be true or false"), "{e}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            parse(&["--clipboard", "true"]).unwrap().cli.clipboard,
            Some(true)
        );
        match parse(&["--language", "kr"]) {
            Err(Exit::Usage(e)) => assert_eq!(
                e,
                "--language must be one of auto, en, ko, ja, zh-CN, zh-TW, de, fr, es, got kr"
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            parse(&["--language", "auto"]).unwrap().cli.language,
            Some(Choice::Auto)
        );
        assert!(matches!(parse(&["--language"]), Err(Exit::Usage(_))));
        for bad in ["on", "Notify", "auto", ""] {
            match parse(&["--update", bad]) {
                Err(Exit::Usage(e)) => {
                    assert_eq!(e, format!("--update must be notify or off, got {bad}"))
                }
                other => panic!("{bad} -> {other:?}"),
            }
        }
        assert_eq!(
            parse(&["--update", "notify"]).unwrap().cli.update,
            Some(Policy::Notify)
        );
        assert!(!parse(&[]).unwrap().after_update);
        assert_eq!(parse(&["--help"]), Err(Exit::Help));
        assert_eq!(parse(&["-V"]), Err(Exit::Version));
    }
}
