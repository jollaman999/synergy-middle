use std::path::PathBuf;

use synergy_middle::config::{
    DEFAULT_CLIPBOARD, DEFAULT_LISTEN, DEFAULT_MAX_POLLING_RATE, DEFAULT_MIN_POLLING_RATE, Mode,
    RawConfig, Settings, load, resolve, save,
};
use synergy_middle::i18n::{Choice, Lang};
use synergy_middle::update::Policy;

fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("config-{name}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn save_then_load_round_trips() {
    let dir = scratch_dir("roundtrip");
    let path = dir.join("sub").join("config.yaml");
    let mut cases = vec![Settings {
        listen: "[::1]:24800".parse().unwrap(),
        upstream: "[2001:db8::1]:24800".into(),
        mode: Mode::Fixed,
        polling_rate: 8000,
        min_polling_rate: DEFAULT_MIN_POLLING_RATE,
        max_polling_rate: DEFAULT_MAX_POLLING_RATE,
        smoothing: false,
        clipboard: false,
        language: Choice::Lang(Lang::Ko),
        update: Policy::Off,
    }];
    if !synergy_middle::config::FIXED_ONLY {
        cases.push(Settings {
            listen: "127.0.0.1:24801".parse().unwrap(),
            upstream: "server.example:24800".into(),
            mode: Mode::Adaptive,
            polling_rate: 500,
            min_polling_rate: 250,
            max_polling_rate: 4000,
            smoothing: true,
            clipboard: true,
            language: Choice::Auto,
            update: Policy::Notify,
        });
    }
    for s in cases {
        save(&path, &s).unwrap();
        let back = resolve(RawConfig::default(), load(&path).unwrap()).unwrap();
        assert_eq!(back, s);
    }
    let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["config.yaml"], "no temporary file is left behind");
}

#[test]
fn save_refuses_a_range_fixed_mode_would_drop() {
    let path = scratch_dir("fixedrange").join("config.yaml");
    let _ = std::fs::remove_file(&path);
    let mut s = Settings {
        listen: DEFAULT_LISTEN.parse().unwrap(),
        upstream: "192.0.2.10:24800".into(),
        mode: Mode::Fixed,
        polling_rate: 500,
        min_polling_rate: 125,
        max_polling_rate: 4000,
        smoothing: true,
        clipboard: DEFAULT_CLIPBOARD,
        language: Choice::Auto,
        update: Policy::Notify,
    };
    let e = save(&path, &s).unwrap_err();
    assert!(
        e.contains("min/max_polling_rate are only stored in adaptive mode"),
        "{e}"
    );
    assert!(!path.exists());
    s.min_polling_rate = DEFAULT_MIN_POLLING_RATE;
    let e = save(&path, &s).unwrap_err();
    assert!(e.contains("got 250/4000"), "{e}");
    s.max_polling_rate = DEFAULT_MAX_POLLING_RATE;
    save(&path, &s).unwrap();
    assert_eq!(
        resolve(RawConfig::default(), load(&path).unwrap()).unwrap(),
        s
    );
}

#[test]
fn save_refuses_invalid_settings() {
    let path = scratch_dir("refuse").join("config.yaml");
    let _ = std::fs::remove_file(&path);
    let s = Settings {
        listen: DEFAULT_LISTEN.parse().unwrap(),
        upstream: "192.0.2.10:24800".into(),
        mode: Mode::Fixed,
        polling_rate: 300,
        min_polling_rate: DEFAULT_MIN_POLLING_RATE,
        max_polling_rate: DEFAULT_MAX_POLLING_RATE,
        smoothing: true,
        clipboard: DEFAULT_CLIPBOARD,
        language: Choice::Auto,
        update: Policy::Notify,
    };
    let e = save(&path, &s).unwrap_err();
    assert!(e.contains("polling_rate must be one of"), "{e}");
    assert!(!path.exists());
}

/// The shipped example is exactly what the settings window would write for
/// the defaults, so the two cannot drift apart.
#[test]
#[cfg(not(any(windows, target_os = "macos")))]
fn example_file_matches_render() {
    use synergy_middle::config::{DEFAULT_POLLING_RATE, DEFAULT_SMOOTHING, render};
    let s = Settings {
        listen: DEFAULT_LISTEN.parse().unwrap(),
        upstream: "SERVER_HOST:24800".into(),
        mode: Mode::Adaptive,
        polling_rate: DEFAULT_POLLING_RATE,
        min_polling_rate: DEFAULT_MIN_POLLING_RATE,
        max_polling_rate: DEFAULT_MAX_POLLING_RATE,
        smoothing: DEFAULT_SMOOTHING,
        clipboard: DEFAULT_CLIPBOARD,
        language: Choice::Auto,
        update: Policy::Notify,
    };
    let example = include_str!("../contrib/config.example.yaml");
    assert_eq!(render(&s), example);
}
