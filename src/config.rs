//! Settings: the YAML configuration file and the command line.
//!
//! Every key except `upstream` is optional and mirrors a command line
//! option. Values from the command line win over the file, and the file wins
//! over built-in defaults. Anything that is not exactly one of the allowed
//! values is an error; nothing is clamped or guessed.

use std::io::Write;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};

use yaml_rust2::parser::{MarkedEventReceiver, Parser};
use yaml_rust2::scanner::{Marker, TScalarStyle};
use yaml_rust2::{Event, Yaml};

use crate::adapt;
use crate::i18n::{self, Choice, Lang};
use crate::update::Policy;

/// Polling rates that may be configured, in Hz.
pub const RATES_HZ: [u32; 7] = [125, 250, 500, 1000, 2000, 4000, 8000];

pub const DEFAULT_LISTEN: &str = "127.0.0.1:24800";
pub const DEFAULT_POLLING_RATE: u32 = 1000;
pub const DEFAULT_MIN_POLLING_RATE: u32 = 250;
pub const DEFAULT_MAX_POLLING_RATE: u32 = 8000;
pub const DEFAULT_SMOOTHING: bool = true;
/// Clipboard sharing is on by default on Linux; on Windows and macOS the
/// Synergy client shares the clipboard itself and the relay has none.
pub const DEFAULT_CLIPBOARD: bool = !NO_CLIPBOARD;
pub const DEFAULT_UPDATE: Policy = Policy::Notify;

pub const KEYS: [&str; 10] = [
    "listen",
    "upstream",
    "mode",
    "polling_rate",
    "min_polling_rate",
    "max_polling_rate",
    "smoothing",
    "clipboard",
    "language",
    "update",
];

/// The system this build runs on when it has no clipboard of the relay's
/// own and starts in fixed mode unless told otherwise; `None` on Linux.
const LIMITED_ON: Option<&str> = if cfg!(windows) {
    Some("Windows")
} else if cfg!(target_os = "macos") {
    Some("macOS")
} else {
    None
};

/// True where the relay has no clipboard of its own (Windows and macOS).
pub const NO_CLIPBOARD: bool = LIMITED_ON.is_some();

/// The mode when none is set: adaptive on Linux, fixed on Windows and
/// macOS, where adaptive mode times the client's answers instead of reading
/// the desktop's backlog and is chosen by hand.
pub const DEFAULT_MODE: Mode = Mode::default_for(NO_CLIPBOARD);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Follow how well the desktop keeps up within the configured range.
    Adaptive,
    /// Always use `polling_rate`.
    Fixed,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Adaptive => "adaptive",
            Mode::Fixed => "fixed",
        }
    }

    const fn default_for(limited: bool) -> Self {
        if limited { Mode::Fixed } else { Mode::Adaptive }
    }
}

/// Settings that passed every check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub listen: SocketAddr,
    /// `HOST:PORT`; the host is looked up on every connection.
    pub upstream: String,
    pub mode: Mode,
    /// Hz. The starting rate in adaptive mode.
    pub polling_rate: u32,
    /// Hz. Only used in adaptive mode; in fixed mode `resolve` sets the
    /// default and `save` refuses any other value.
    pub min_polling_rate: u32,
    /// Hz. Same as `min_polling_rate`.
    pub max_polling_rate: u32,
    /// Spread moves that came in bunched up over the ticks.
    pub smoothing: bool,
    /// Share the clipboard through the desktop portal (Linux).
    pub clipboard: bool,
    /// The language of the tray and the settings window.
    pub language: Choice,
    /// Whether the relay looks for new releases by itself.
    pub update: Policy,
}

/// Values as given in one place (file or command line), before merging.
/// Rates are already checked against `RATES_HZ`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RawConfig {
    pub listen: Option<String>,
    pub upstream: Option<String>,
    pub mode: Option<String>,
    pub polling_rate: Option<u32>,
    pub min_polling_rate: Option<u32>,
    pub max_polling_rate: Option<u32>,
    pub smoothing: Option<bool>,
    pub clipboard: Option<bool>,
    pub language: Option<Choice>,
    pub update: Option<Policy>,
}

/// Microseconds between moves at `hz`.
pub fn interval_us(hz: u32) -> u64 {
    1_000_000 / u64::from(hz.max(1))
}

pub fn rates_list() -> String {
    RATES_HZ.map(|r| r.to_string()).join(", ")
}

/// Parses a rate written as plain decimal digits. Hex, octal, signs,
/// leading zeros, fractions and values outside `RATES_HZ` are errors.
pub fn parse_rate(name: &str, raw: &str) -> Result<u32, String> {
    let digits =
        !raw.is_empty() && !raw.starts_with('0') && raw.bytes().all(|b| b.is_ascii_digit());
    match digits.then(|| raw.parse::<u32>().ok()).flatten() {
        Some(hz) if RATES_HZ.contains(&hz) => Ok(hz),
        _ => Err(format!(
            "{name} must be one of {} (Hz), got {raw}",
            rates_list()
        )),
    }
}

/// Parses `true` or `false`, written exactly so.
pub fn parse_smoothing(name: &str, raw: &str) -> Result<bool, String> {
    match raw {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!("{name} must be true or false, got {raw}")),
    }
}

/// `%APPDATA%\synergy-middle\config.yaml`.
#[cfg(windows)]
pub fn default_path() -> Option<PathBuf> {
    match std::env::var_os("APPDATA") {
        Some(dir) if !dir.is_empty() => Some(
            PathBuf::from(dir)
                .join("synergy-middle")
                .join("config.yaml"),
        ),
        _ => None,
    }
}

/// `$XDG_CONFIG_HOME/synergy-middle/config.yaml` when that is set, else
/// `~/Library/Application Support/synergy-middle/config.yaml`.
#[cfg(target_os = "macos")]
pub fn default_path() -> Option<PathBuf> {
    let dir = macos_dir(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
        "Application Support",
    )?;
    Some(dir.join("config.yaml"))
}

/// `synergy-middle` under `xdg` when that is set and not empty, else under
/// `~/Library/<library>`: macOS keeps settings in Application Support and
/// logs in Logs. The XDG variables still win, so a test or a user who sets
/// them gets the same layout as on Linux.
#[cfg(any(target_os = "macos", test))]
pub fn macos_dir(
    xdg: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
    library: &str,
) -> Option<PathBuf> {
    let base = match xdg {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => match home {
            Some(home) if !home.is_empty() => PathBuf::from(home).join("Library").join(library),
            _ => return None,
        },
    };
    Some(base.join("synergy-middle"))
}

/// `$XDG_CONFIG_HOME/synergy-middle/config.yaml`, or the same under
/// `~/.config`.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn default_path() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
    };
    Some(base.join("synergy-middle").join("config.yaml"))
}

/// Reads `explicit` (which must exist) or else the default path if it
/// exists. Returns the values and the file they came from, if any.
pub fn load_file(explicit: Option<&Path>) -> Result<(RawConfig, Option<PathBuf>), String> {
    let path = match explicit {
        Some(p) => p.to_path_buf(),
        None => match default_path() {
            Some(p) if p.exists() => p,
            _ => return Ok((RawConfig::default(), None)),
        },
    };
    Ok((load(&path)?, Some(path)))
}

pub fn load(path: &Path) -> Result<RawConfig, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    parse(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Collects parser events so scalars keep the text they were written as.
#[derive(Default)]
struct Events(Vec<(Event, Marker)>);

impl MarkedEventReceiver for Events {
    fn on_event(&mut self, ev: Event, mark: Marker) {
        self.0.push((ev, mark));
    }
}

struct Scalar {
    text: String,
    plain: bool,
    line: usize,
}

pub fn parse(text: &str) -> Result<RawConfig, String> {
    let mut events = Events::default();
    Parser::new_from_str(text)
        .load(&mut events, true)
        .map_err(|e| e.to_string())?;
    let docs = events
        .0
        .iter()
        .filter(|(e, _)| *e == Event::DocumentStart)
        .count();
    if docs > 1 {
        return Err(format!(
            "found {docs} YAML documents, expected one (remove the \"---\" separators)"
        ));
    }

    let mut cfg = RawConfig::default();
    let mut it = events.0.into_iter().filter(|(e, _)| {
        !matches!(
            e,
            Event::StreamStart | Event::StreamEnd | Event::DocumentStart | Event::DocumentEnd
        )
    });
    match it.next() {
        None => return Ok(cfg),
        Some((Event::Scalar(v, TScalarStyle::Plain, _, None), _))
            if matches!(Yaml::from_str(&v), Yaml::Null) =>
        {
            return Ok(cfg);
        }
        Some((Event::MappingStart(..), _)) => {}
        Some((_, mark)) => {
            return Err(format!(
                "line {}: the top level must be a mapping of key: value",
                mark.line()
            ));
        }
    }

    let mut seen: Vec<String> = Vec::new();
    loop {
        let key = match it.next() {
            Some((Event::MappingEnd, _)) | None => break,
            Some((Event::Scalar(k, _, _, None), _)) => k,
            Some((_, mark)) => {
                return Err(format!("line {}: keys must be plain names", mark.line()));
            }
        };
        let value = match it.next() {
            Some((Event::Scalar(_, _, _, Some(_)), mark)) => {
                return Err(format!(
                    "line {}: \"{key}\": tags are not supported",
                    mark.line()
                ));
            }
            Some((Event::Scalar(text, style, _, None), mark)) => Scalar {
                text,
                plain: style == TScalarStyle::Plain,
                line: mark.line(),
            },
            Some((Event::Alias(_), mark)) => {
                return Err(format!(
                    "line {}: \"{key}\": aliases are not supported",
                    mark.line()
                ));
            }
            Some((_, mark)) => {
                return Err(format!(
                    "line {}: \"{key}\" must be a single value, not a list or mapping",
                    mark.line()
                ));
            }
            None => return Err(format!("\"{key}\" has no value")),
        };
        if seen.contains(&key) {
            return Err(format!("line {}: \"{key}\" appears twice", value.line));
        }
        seen.push(key.clone());
        if value.plain && matches!(Yaml::from_str(&value.text), Yaml::Null) {
            continue;
        }
        let at = |e: String| format!("line {}: {e}", value.line);
        match key.as_str() {
            "listen" => cfg.listen = Some(text_value(&key, &value).map_err(at)?),
            "upstream" => cfg.upstream = Some(text_value(&key, &value).map_err(at)?),
            "mode" => cfg.mode = Some(text_value(&key, &value).map_err(at)?),
            "polling_rate" => cfg.polling_rate = Some(rate_value(&key, &value).map_err(at)?),
            "min_polling_rate" => {
                cfg.min_polling_rate = Some(rate_value(&key, &value).map_err(at)?)
            }
            "max_polling_rate" => {
                cfg.max_polling_rate = Some(rate_value(&key, &value).map_err(at)?)
            }
            "smoothing" => cfg.smoothing = Some(bool_value(&key, &value).map_err(at)?),
            "clipboard" => cfg.clipboard = Some(bool_value(&key, &value).map_err(at)?),
            "language" => {
                let text = text_value(&key, &value).map_err(at)?;
                cfg.language = Some(i18n::parse_choice(&key, &text).map_err(at)?);
            }
            "update" => {
                let text = text_value(&key, &value).map_err(at)?;
                cfg.update = Some(Policy::parse(&key, &text).map_err(at)?);
            }
            _ => {
                return Err(at(format!(
                    "unknown key \"{key}\" (known keys: {})",
                    KEYS.join(", ")
                )));
            }
        }
    }
    Ok(cfg)
}

fn text_value(key: &str, value: &Scalar) -> Result<String, String> {
    if value.plain && !matches!(Yaml::from_str(&value.text), Yaml::String(_)) {
        return Err(format!("\"{key}\" must be text, got {}", value.text));
    }
    Ok(value.text.clone())
}

fn rate_value(key: &str, value: &Scalar) -> Result<u32, String> {
    if !value.plain {
        return Err(format!(
            "{key} must be one of {} (Hz) without quotes, got {:?}",
            rates_list(),
            value.text
        ));
    }
    parse_rate(key, &value.text)
}

fn bool_value(key: &str, value: &Scalar) -> Result<bool, String> {
    if !value.plain {
        return Err(format!(
            "{key} must be true or false without quotes, got {:?}",
            value.text
        ));
    }
    parse_smoothing(key, &value.text)
}

/// Checks `HOST:PORT` without looking the host up. The host is a name of
/// letters, digits, '.', '-' and '_', or an IPv6 address in brackets.
pub fn check_upstream(upstream: &str) -> Result<(), String> {
    let bad = |why: &str| {
        Err(format!(
            "upstream must be HOST:PORT with a port from 1 to 65535 ({why}), got {upstream}"
        ))
    };
    let Some((host, port)) = upstream.rsplit_once(':') else {
        return bad("no port");
    };
    if !port.bytes().all(|b| b.is_ascii_digit()) || !matches!(port.parse::<u16>(), Ok(1..)) {
        return bad("bad port");
    }
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        if inner.parse::<Ipv6Addr>().is_err() {
            return bad("bad IPv6 address");
        }
        return Ok(());
    }
    let name_ok = !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    if !name_ok {
        return bad("bad host");
    }
    Ok(())
}

fn parse_listen(listen: &str) -> Result<SocketAddr, String> {
    let addr: SocketAddr = listen.parse().map_err(|_| {
        format!("listen must be IP:PORT, for example {DEFAULT_LISTEN}, got {listen}")
    })?;
    if addr.port() == 0 {
        return Err(format!("listen port must be from 1 to 65535, got {listen}"));
    }
    Ok(addr)
}

/// True when connecting to `upstream` would reach `listen` itself.
fn is_self(listen: SocketAddr, upstream: &str) -> bool {
    upstream
        .parse::<SocketAddr>()
        .is_ok_and(|up| reaches_listen(listen, up))
}

/// True when connecting to `up` would come back to a relay listening on
/// `listen`. With an unspecified listen address, any address of this
/// machine on the same port counts.
pub fn reaches_listen(listen: SocketAddr, up: SocketAddr) -> bool {
    if up.port() != listen.port() {
        return false;
    }
    if up.ip() == listen.ip() {
        return true;
    }
    let wildcard = match listen.ip() {
        IpAddr::V4(ip) => ip.is_unspecified() && up.is_ipv4(),
        IpAddr::V6(ip) => ip.is_unspecified(),
    };
    if up.ip().is_unspecified() {
        return wildcard || listen.ip().is_loopback();
    }
    wildcard && is_local(up.ip())
}

/// True for addresses of this machine: binding to one only works locally.
fn is_local(ip: IpAddr) -> bool {
    ip.is_loopback() || UdpSocket::bind((ip, 0)).is_ok()
}

/// Merges the command line over the file and checks the result.
pub fn resolve(cli: RawConfig, file: RawConfig) -> Result<Settings, String> {
    resolve_on(cli, file, LIMITED_ON)
}

/// `limited` names the system when it has no clipboard of the relay's own
/// and starts in fixed mode (see `LIMITED_ON`).
fn resolve_on(cli: RawConfig, file: RawConfig, limited: Option<&str>) -> Result<Settings, String> {
    let listen = parse_listen(
        cli.listen
            .or(file.listen)
            .as_deref()
            .unwrap_or(DEFAULT_LISTEN),
    )?;
    let upstream = cli
        .upstream
        .or(file.upstream)
        .ok_or("upstream is required: set it in the config file or pass --upstream")?;
    check_upstream(&upstream)?;
    if is_self(listen, &upstream) {
        return Err(format!(
            "upstream {upstream} is this relay's own listen address {listen}"
        ));
    }
    let mode = match cli.mode.or(file.mode).as_deref() {
        None => Mode::default_for(limited.is_some()),
        Some("adaptive") => Mode::Adaptive,
        Some("fixed") => Mode::Fixed,
        Some(other) => return Err(format!("mode must be adaptive or fixed, got {other}")),
    };
    let polling_rate = cli
        .polling_rate
        .or(file.polling_rate)
        .unwrap_or(DEFAULT_POLLING_RATE);
    let smoothing = cli
        .smoothing
        .or(file.smoothing)
        .unwrap_or(DEFAULT_SMOOTHING);
    let clipboard = cli
        .clipboard
        .or(file.clipboard)
        .unwrap_or(limited.is_none());
    if let Some(system) = limited
        && clipboard
    {
        return Err(format!(
            "clipboard is not available on {system}, where the Synergy client shares the \
             clipboard itself: set it to false"
        ));
    }
    let language = cli.language.or(file.language).unwrap_or_default();
    let update = cli.update.or(file.update).unwrap_or(DEFAULT_UPDATE);
    let min = cli.min_polling_rate.or(file.min_polling_rate);
    let max = cli.max_polling_rate.or(file.max_polling_rate);

    if mode == Mode::Fixed {
        for (key, v) in [("min_polling_rate", min), ("max_polling_rate", max)] {
            if v.is_some() {
                return Err(format!(
                    "{key} is not used in fixed mode: remove it or set mode to adaptive"
                ));
            }
        }
        return Ok(Settings {
            listen,
            upstream,
            mode,
            polling_rate,
            min_polling_rate: DEFAULT_MIN_POLLING_RATE,
            max_polling_rate: DEFAULT_MAX_POLLING_RATE,
            smoothing,
            clipboard,
            language,
            update,
        });
    }

    let min = min.unwrap_or(DEFAULT_MIN_POLLING_RATE);
    let max = max.unwrap_or(DEFAULT_MAX_POLLING_RATE);
    if min > max {
        return Err(format!(
            "min_polling_rate {min} is larger than max_polling_rate {max}"
        ));
    }
    if !(min..=max).contains(&polling_rate) {
        return Err(format!(
            "polling_rate {polling_rate} is outside min_polling_rate..max_polling_rate ({min}..{max})"
        ));
    }
    Ok(Settings {
        listen,
        upstream,
        mode,
        polling_rate,
        min_polling_rate: min,
        max_polling_rate: max,
        smoothing,
        clipboard,
        language,
        update,
    })
}

/// Writes a scalar plainly when that reads back as the same text.
fn yaml_text(s: &str) -> String {
    let plain = s.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'-' | b'_'))
        && matches!(Yaml::from_str(s), Yaml::String(_));
    if plain {
        return s.to_string();
    }
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The whole config file for `s`, with comments explaining every key.
pub fn render(s: &Settings) -> String {
    let range = if s.mode == Mode::Adaptive { "" } else { "# " };
    format!(
        "\
# synergy-middle configuration
# Location: ~/.config/synergy-middle/config.yaml
#   (Windows: %APPDATA%\\synergy-middle\\config.yaml,
#   macOS: ~/Library/Application Support/synergy-middle/config.yaml)
# Changes are applied as soon as the file is saved.
# Every key except upstream is optional; command line options win over this file.
# Unknown keys and values that are not in the allowed lists are errors.

# Your Synergy server (the computer the mouse is plugged into), as HOST:PORT.
# Required. A host name is looked up each time the client connects.
upstream: {upstream}

# Where the local Synergy client connects, as IP:PORT.
# Point the client's server address here.
listen: {listen}

# Rates are in Hz and must be one of: {rates}.
#
# polling_rate: the most cursor moves per second passed from the server to the
# client. Of the moves that arrive in between, only the newest is sent.
# The starting rate in adaptive mode; the rate used in fixed mode.
polling_rate: {rate}

# adaptive: follow how well the desktop keeps up. On Linux the Synergy client
#   and the Wayland compositor or X server it talks to are found automatically,
#   and the moves the desktop has not taken yet are counted. On Windows and
#   macOS, or when no such desktop is found, the relay asks the client for its
#   screen info behind the moves instead (the server does not see it), and an
#   answer {rtt_ms} ms or more late counts as moves piled up. One sample is taken every
#   {tick_ms} ms, and every {samples} samples taken while the cursor moves ({verdict_s} s of
#   steady motion) are judged; a resting cursor changes nothing. The rate may
#   be any whole number of Hz between min_polling_rate and max_polling_rate.
#   Moves piled up in {down_pct}% or more of the samples: the rate drops by {min_drop}% to
#   {max_drop}%, more for a larger share (below {strong_pct}% only {busy_run} times in a row).
#   No backlog at all: the rate rises by {raise_pct}%. After a drop it rises again
#   only after {clean_after} clean verdicts and stays below the busy rate for {ceiling} verdicts.
# fixed: always use polling_rate (the default on Windows and macOS).
mode: {mode}

# The range adaptive mode moves within. min_polling_rate <= polling_rate <=
# max_polling_rate must hold. Only allowed in adaptive mode.
{range}min_polling_rate: {min}
{range}max_polling_rate: {max}

# smoothing: true or false. Moves the network delivers bunched up are spread
# out again over the ticks they belong to, instead of only the newest one
# going out, so the cursor keeps an even pace. Only while moves come bunched
# is the cursor held back, by up to two ticks (2 ms at 1000 Hz); while they
# come evenly there is no delay.
smoothing: {smoothing}

# clipboard: true or false (Linux only; on Windows and macOS the Synergy client
# shares the clipboard itself, so it must be false there). Shares text, HTML and
# images with the server through the desktop portal, both ways; the server's
# clipboard size limit applies. The desktop asks once for permission when the
# relay starts. Files are not shared. Off, clipboard messages pass unchanged.
clipboard: {clipboard}

# language: the language of the tray menu and the settings window: auto (the
# system language) or one of {langs}. Korean,
# Japanese and Chinese need a font for them installed on the system; without
# one the settings window stays in English. The log and this file stay in
# English.
language: {language}

# update: notify or off. notify: a minute after the relay starts and then once
# a day, ask GitHub for the latest release; a newer one is offered in the tray
# menu and the info window, and nothing is installed until it is chosen there.
# The download is checked against the release's SHA256SUMS. off: no checks
# unless asked for in the info window.
update: {update}
",
        upstream = yaml_text(&s.upstream),
        listen = yaml_text(&s.listen.to_string()),
        rates = rates_list(),
        tick_ms = adapt::TICK.as_millis(),
        rtt_ms = crate::roundtrip::RTT_BUSY.as_millis(),
        samples = adapt::VERDICT_SAMPLES,
        verdict_s = adapt::VERDICT_EVERY.as_secs_f64(),
        down_pct = (adapt::DOWN_RATIO * 100.0).round(),
        min_drop = (adapt::MIN_DROP * 100.0).round(),
        max_drop = (adapt::MAX_DROP * 100.0).round(),
        strong_pct = (adapt::STRONG_RATIO * 100.0).round(),
        busy_run = adapt::BUSY_RUN_DOWN,
        raise_pct = (adapt::RAISE * 100.0).round(),
        clean_after = adapt::CLEAN_AFTER_DROP,
        ceiling = adapt::CEILING_VERDICTS,
        rate = s.polling_rate,
        mode = s.mode.as_str(),
        min = s.min_polling_rate,
        max = s.max_polling_rate,
        smoothing = s.smoothing,
        clipboard = s.clipboard,
        langs = Lang::ALL.map(Lang::code).join(", "),
        language = yaml_text(s.language.as_str()),
        update = s.update.as_str(),
    )
}

/// Replaces the file at `path` with `render(s)`. The text goes to a
/// temporary file in the same directory first and is renamed over `path`,
/// so readers never see a half written file. Settings that would not read
/// back as the same values are refused.
pub fn save(path: &Path, s: &Settings) -> Result<(), String> {
    let range = (s.min_polling_rate, s.max_polling_rate);
    if s.mode == Mode::Fixed && range != (DEFAULT_MIN_POLLING_RATE, DEFAULT_MAX_POLLING_RATE) {
        return Err(format!(
            "min/max_polling_rate are only stored in adaptive mode: in fixed mode they must be \
             {DEFAULT_MIN_POLLING_RATE}/{DEFAULT_MAX_POLLING_RATE}, got {}/{}",
            range.0, range.1
        ));
    }
    let text = render(s);
    parse(&text)
        .and_then(|raw| resolve(RawConfig::default(), raw))
        .map_err(|e| format!("refusing to save settings that do not load: {e}"))?;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let name = path
        .file_name()
        .ok_or_else(|| format!("{} is not a file path", path.display()))?;
    let tmp = dir.join(format!(".{}.tmp", name.to_string_lossy()));
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    write().map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot write {}: {e}", path.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const UP: &str = "upstream: 192.0.2.10:24800\n";

    fn load_str(text: &str) -> Result<Settings, String> {
        resolve_on(RawConfig::default(), parse(text)?, None)
    }

    fn with(extra: &str) -> Result<Settings, String> {
        load_str(&format!("{UP}{extra}"))
    }

    #[test]
    fn reads_every_key() {
        let cfg = parse(
            "# comment\n\
             upstream: 192.0.2.10:24800\n\
             listen: \"127.0.0.1:24801\"\n\
             mode: fixed\n\
             polling_rate: 500\n\
             min_polling_rate: 250\n\
             max_polling_rate: 2000\n\
             smoothing: false\n\
             clipboard: false\n\
             language: ko\n\
             update: off\n",
        )
        .unwrap();
        assert_eq!(
            cfg,
            RawConfig {
                listen: Some("127.0.0.1:24801".into()),
                upstream: Some("192.0.2.10:24800".into()),
                mode: Some("fixed".into()),
                polling_rate: Some(500),
                min_polling_rate: Some(250),
                max_polling_rate: Some(2000),
                smoothing: Some(false),
                clipboard: Some(false),
                language: Some(Choice::Lang(Lang::Ko)),
                update: Some(Policy::Off),
            }
        );
    }

    #[test]
    fn defaults_fill_the_rest() {
        let s = load_str(UP).unwrap();
        assert_eq!(
            s,
            Settings {
                listen: DEFAULT_LISTEN.parse().unwrap(),
                upstream: "192.0.2.10:24800".into(),
                mode: Mode::Adaptive,
                polling_rate: 1000,
                min_polling_rate: 250,
                max_polling_rate: 8000,
                smoothing: true,
                clipboard: true,
                language: Choice::Auto,
                update: Policy::Notify,
            }
        );
    }

    #[test]
    fn update_is_notify_or_off() {
        let update = |text: &str| parse(&format!("{UP}{text}")).map(|f| f.update);
        assert_eq!(update(""), Ok(None));
        assert_eq!(update("update:\n"), Ok(None));
        assert_eq!(update("update: notify\n"), Ok(Some(Policy::Notify)));
        assert_eq!(update("update: \"off\"\n"), Ok(Some(Policy::Off)));
        for bad in ["on", "Notify", "auto", "daily"] {
            assert_eq!(
                update(&format!("update: {bad}\n")),
                Err(format!("line 2: update must be notify or off, got {bad}"))
            );
        }
        let e = update("update: false\n").unwrap_err();
        assert!(e.contains("\"update\" must be text"), "{e}");
        let e = update("update: off\nupdate: off\n").unwrap_err();
        assert!(e.contains("appears twice"), "{e}");
        assert_eq!(with("update: off\n").unwrap().update, Policy::Off);
        let cli = RawConfig {
            update: Some(Policy::Notify),
            ..Default::default()
        };
        let file = parse(&format!("{UP}update: off\n")).unwrap();
        assert_eq!(
            resolve_on(cli, file, None).unwrap().update,
            Policy::Notify,
            "the command line wins"
        );
        let s = Settings {
            update: Policy::Off,
            ..load_str(UP).unwrap()
        };
        assert!(render(&s).ends_with("\nupdate: off\n"));
        assert_eq!(parse(&render(&s)).unwrap().update, Some(Policy::Off));
    }

    #[test]
    fn language_is_auto_or_a_known_code() {
        let lang = |text: &str| parse(&format!("{UP}{text}")).map(|f| f.language);
        assert_eq!(lang(""), Ok(None));
        assert_eq!(lang("language:\n"), Ok(None));
        assert_eq!(lang("language: auto\n"), Ok(Some(Choice::Auto)));
        assert_eq!(lang("language: ko\n"), Ok(Some(Choice::Lang(Lang::Ko))));
        assert_eq!(
            lang("language: zh-TW\n"),
            Ok(Some(Choice::Lang(Lang::ZhTw)))
        );
        assert_eq!(
            lang("language: \"zh-CN\"\n"),
            Ok(Some(Choice::Lang(Lang::ZhCn)))
        );
        for bad in ["kr", "KO", "zh", "zh_CN", "pt", "Auto"] {
            let e = lang(&format!("language: {bad}\n")).unwrap_err();
            assert_eq!(
                e,
                format!(
                    "line 2: language must be one of auto, en, ko, ja, zh-CN, zh-TW, de, fr, es, \
                     got {bad}"
                )
            );
        }
        let e = lang("language: 3\n").unwrap_err();
        assert!(e.contains("\"language\" must be text"), "{e}");
        assert!(
            lang("language: ko\nlanguage: ja\n")
                .unwrap_err()
                .contains("appears twice")
        );

        let s = with("language: ja\n").unwrap();
        assert_eq!(s.language, Choice::Lang(Lang::Ja));
        let cli = RawConfig {
            language: Some(Choice::Lang(Lang::De)),
            ..Default::default()
        };
        let file = parse(&format!("{UP}language: ja\n")).unwrap();
        let s = resolve_on(cli, file, None).unwrap();
        assert_eq!(s.language, Choice::Lang(Lang::De), "the command line wins");
        let s = load_str(UP).unwrap();
        assert_eq!(s.language, Choice::Auto);
        assert!(render(&s).contains("\nlanguage: auto\n\n"));
        let s = Settings {
            language: Choice::Lang(Lang::ZhCn),
            ..s
        };
        let back = parse(&render(&s)).unwrap();
        assert_eq!(back.language, Some(Choice::Lang(Lang::ZhCn)));
        assert!(render(&s).contains("\nlanguage: zh-CN\n\n"));
    }

    #[test]
    fn empty_file_and_empty_values_are_fine() {
        assert_eq!(parse("").unwrap(), RawConfig::default());
        assert_eq!(parse("# nothing\n").unwrap(), RawConfig::default());
        assert_eq!(parse("mode:\n").unwrap(), RawConfig::default());
        assert_eq!(parse("polling_rate: ~\n").unwrap(), RawConfig::default());
    }

    #[test]
    fn every_allowed_rate_passes() {
        for hz in RATES_HZ {
            let s = with(&format!("mode: fixed\npolling_rate: {hz}\n")).unwrap();
            assert_eq!(s.polling_rate, hz);
            let s = with(&format!(
                "polling_rate: {hz}\nmin_polling_rate: {hz}\nmax_polling_rate: {hz}\n"
            ))
            .unwrap();
            assert_eq!(
                (s.min_polling_rate, s.polling_rate, s.max_polling_rate),
                (hz, hz, hz)
            );
            assert_eq!(parse_rate("--polling-rate", &hz.to_string()), Ok(hz));
        }
        assert_eq!(interval_us(125), 8000);
        assert_eq!(interval_us(250), 4000);
        assert_eq!(interval_us(8000), 125);
    }

    #[test]
    fn rates_outside_the_list_are_errors() {
        for bad in [
            "0",
            "124",
            "126",
            "250.0",
            "0x7D",
            "0o175",
            "-250",
            "8001",
            "+250",
            "0250",
            "\"250\"",
            "'250'",
            "fast",
            "1e3",
            "[250]",
            "!!int 250",
        ] {
            for key in ["polling_rate", "min_polling_rate", "max_polling_rate"] {
                let e = with(&format!("{key}: {bad}\n")).unwrap_err();
                let named = e.contains(key);
                let listed = e.contains("125, 250, 500, 1000, 2000, 4000, 8000");
                let other = e.contains("tags are not supported") || e.contains("single value");
                assert!(named && (listed || other), "{key}: {bad} -> {e}");
            }
        }
        for bad in [
            "0", "124", "126", "250.0", "0x7D", "0o175", "-250", "8001", "",
        ] {
            assert!(parse_rate("--polling-rate", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn smoothing_is_true_or_false() {
        assert!(!with("smoothing: false\n").unwrap().smoothing);
        assert!(with("smoothing: true\n").unwrap().smoothing);
        assert!(with("smoothing:\n").unwrap().smoothing);
        assert!(!with("mode: fixed\nsmoothing: false\n").unwrap().smoothing);
        for bad in [
            "yes", "no", "on", "off", "1", "0", "True", "FALSE", "\"true\"", "'false'", "[true]",
        ] {
            let e = with(&format!("smoothing: {bad}\n")).unwrap_err();
            let named = e.contains("smoothing must be true or false");
            assert!(named || e.contains("single value"), "{bad} -> {e}");
        }
        assert_eq!(parse_smoothing("--smoothing", "false"), Ok(false));
        assert_eq!(
            parse_smoothing("--smoothing", "on"),
            Err("--smoothing must be true or false, got on".into())
        );
        let cli = RawConfig {
            smoothing: Some(true),
            ..Default::default()
        };
        let file = parse(&format!("{UP}smoothing: false\n")).unwrap();
        assert!(resolve_on(cli, file, None).unwrap().smoothing);
    }

    #[test]
    fn clipboard_is_true_or_false_and_off_on_windows() {
        assert!(with("").unwrap().clipboard);
        assert!(!with("clipboard: false\n").unwrap().clipboard);
        assert!(with("clipboard:\n").unwrap().clipboard);
        for bad in ["yes", "1", "\"true\"", "on"] {
            let e = with(&format!("clipboard: {bad}\n")).unwrap_err();
            assert!(
                e.contains("clipboard must be true or false"),
                "{bad} -> {e}"
            );
        }
        let cli = RawConfig {
            clipboard: Some(false),
            ..Default::default()
        };
        let file = parse(&format!("{UP}clipboard: true\n")).unwrap();
        assert!(!resolve_on(cli, file, None).unwrap().clipboard);

        let win =
            |text: &str| resolve_on(RawConfig::default(), parse(text).unwrap(), Some("Windows"));
        assert!(!win(UP).unwrap().clipboard);
        assert!(!win(&format!("{UP}clipboard: false\n")).unwrap().clipboard);
        let e = win(&format!("{UP}clipboard: true\n")).unwrap_err();
        assert!(e.contains("clipboard is not available on Windows"), "{e}");
        let cli = RawConfig {
            clipboard: Some(true),
            ..Default::default()
        };
        assert!(resolve_on(cli, parse(UP).unwrap(), Some("Windows")).is_err());
    }

    #[test]
    fn two_documents_are_an_error() {
        let e = load_str(&format!("{UP}---\nmode: fixed\n")).unwrap_err();
        assert!(e.contains("2 YAML documents"), "{e}");
        let e = load_str(&format!("---\n{UP}...\n---\n")).unwrap_err();
        assert!(e.contains("2 YAML documents"), "{e}");
        assert!(load_str(&format!("---\n{UP}")).is_ok());
    }

    #[test]
    fn old_and_misspelled_keys_are_unknown() {
        for key in [
            "interval_ms",
            "min_ms",
            "max_ms",
            "client_process",
            "compositor",
            "upsteam",
        ] {
            let e = with(&format!("{key}: 4\n")).unwrap_err();
            assert!(e.contains(&format!("unknown key \"{key}\"")), "{e}");
            assert!(e.contains("line 2"), "{e}");
        }
    }

    #[test]
    fn rejects_wrong_shapes() {
        let e = with("mode: 3\n").unwrap_err();
        assert!(e.contains("\"mode\" must be text"), "{e}");
        assert!(parse("- a\n- b\n").is_err());
        assert!(parse("250\n").is_err());
        let e = with("mode: fixed\nmode: adaptive\n").unwrap_err();
        assert!(e.contains("appears twice"), "{e}");
        let e = with("listen: {a: 1}\n").unwrap_err();
        assert!(e.contains("single value"), "{e}");
        let e = with("x: &r 250\npolling_rate: *r\n").unwrap_err();
        assert!(e.contains("unknown key \"x\""), "{e}");
        let e = parse("polling_rate: &r 250\nmin_polling_rate: *r\n").unwrap_err();
        assert!(e.contains("aliases"), "{e}");
    }

    #[test]
    fn syntax_errors_name_the_line() {
        let e = parse("upstream: 192.0.2.10:24800\nmode: [fixed\n").unwrap_err();
        assert!(e.contains("line"), "{e}");
    }

    #[test]
    fn mode_rules() {
        let e = with("mode: fixed\nmin_polling_rate: 125\n").unwrap_err();
        assert!(
            e.contains("min_polling_rate is not used in fixed mode"),
            "{e}"
        );
        let e = with("mode: fixed\nmax_polling_rate: 1000\n").unwrap_err();
        assert!(
            e.contains("max_polling_rate is not used in fixed mode"),
            "{e}"
        );
        let e = with("mode: Adaptive\n").unwrap_err();
        assert!(e.contains("adaptive or fixed"), "{e}");
        let s = with("mode: fixed\npolling_rate: 8000\n").unwrap();
        assert_eq!((s.mode, s.polling_rate), (Mode::Fixed, 8000));
    }

    #[test]
    fn adaptive_range_is_checked_not_clamped() {
        let e = with("polling_rate: 4000\nmax_polling_rate: 2000\n").unwrap_err();
        assert!(
            e.contains("outside min_polling_rate..max_polling_rate (250..2000)"),
            "{e}"
        );
        let e = with("polling_rate: 125\nmin_polling_rate: 250\n").unwrap_err();
        assert!(e.contains("outside"), "{e}");
        let e =
            with("min_polling_rate: 1000\nmax_polling_rate: 500\npolling_rate: 500\n").unwrap_err();
        assert!(
            e.contains("min_polling_rate 1000 is larger than max_polling_rate 500"),
            "{e}"
        );
    }

    #[test]
    fn addresses() {
        for bad in [
            "listen: 127.0.0.1:0\n",
            "listen: 127.0.0.1\n",
            "listen: localhost:24800\n",
        ] {
            assert!(with(bad).unwrap_err().contains("listen"), "{bad}");
        }
        for bad in [
            "192.0.2.10:0",
            "192.0.2.10",
            "192.0.2.10:65536",
            "192.0.2.10:-1",
            ":24800",
            "::1:24800",
            "[::1:24800",
            "bad host:24800",
        ] {
            let e = load_str(&format!("upstream: \"{bad}\"\n")).unwrap_err();
            assert!(e.contains("upstream must be HOST:PORT"), "{bad} -> {e}");
        }
        for good in [
            "server.example:24800",
            "[::1]:24800",
            "192.0.2.10:1",
            "host_1:65535",
        ] {
            let s = load_str(&format!("upstream: \"{good}\"\n")).unwrap();
            assert_eq!(s.upstream, good);
        }
        assert!(
            load_str("listen: 127.0.0.1:24800\n")
                .unwrap_err()
                .contains("required")
        );
    }

    #[test]
    fn upstream_names_are_not_looked_up() {
        let s = load_str("upstream: no-such-host.invalid:24800\n").unwrap();
        assert_eq!(s.upstream, "no-such-host.invalid:24800");
    }

    #[test]
    fn resolved_upstream_that_reaches_listen() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        for (listen, up, expect) in [
            ("127.0.0.1:24896", "127.0.0.1:24896", true),
            ("127.0.0.1:24896", "127.0.0.1:24897", false),
            ("127.0.0.1:24896", "192.0.2.10:24896", false),
            ("127.0.0.1:24896", "0.0.0.0:24896", true),
            ("0.0.0.0:24896", "127.0.0.1:24896", true),
            ("0.0.0.0:24896", "127.0.0.2:24896", true),
            ("0.0.0.0:24896", "192.0.2.10:24896", false),
            ("0.0.0.0:24896", "[::1]:24896", false),
            ("[::]:24896", "127.0.0.1:24896", true),
            ("[::]:24896", "[::1]:24896", true),
            ("[::1]:24896", "127.0.0.1:24896", false),
        ] {
            assert_eq!(reaches_listen(a(listen), a(up)), expect, "{listen} {up}");
        }
    }

    #[test]
    fn listen_equal_to_upstream_is_an_error() {
        for (listen, up) in [
            ("127.0.0.1:24800", "127.0.0.1:24800"),
            ("0.0.0.0:24800", "127.0.0.1:24800"),
            ("[::1]:24800", "[::1]:24800"),
        ] {
            let e = load_str(&format!("listen: \"{listen}\"\nupstream: \"{up}\"\n")).unwrap_err();
            assert!(e.contains("own listen address"), "{listen} {up} -> {e}");
        }
        assert!(load_str("listen: 127.0.0.1:24800\nupstream: 127.0.0.1:24801\n").is_ok());
        assert!(load_str("listen: 127.0.0.1:24800\nupstream: 192.0.2.10:24800\n").is_ok());
    }

    #[test]
    fn command_line_wins_over_file() {
        let file = parse("upstream: 192.0.2.10:24800\nmode: fixed\npolling_rate: 500\n").unwrap();
        let cli = RawConfig {
            polling_rate: Some(1000),
            upstream: Some("192.0.2.11:24800".into()),
            ..Default::default()
        };
        let s = resolve_on(cli, file, None).unwrap();
        assert_eq!(
            (s.upstream.as_str(), s.mode, s.polling_rate),
            ("192.0.2.11:24800", Mode::Fixed, 1000)
        );
    }

    #[test]
    fn windows_and_macos_start_fixed_and_have_no_clipboard() {
        for system in ["Windows", "macOS"] {
            let s = resolve_on(RawConfig::default(), parse(UP).unwrap(), Some(system)).unwrap();
            assert_eq!(s.mode, Mode::Fixed);
            assert!(!s.clipboard);
            let s = resolve_on(
                RawConfig::default(),
                parse(&format!("{UP}mode: adaptive\nmin_polling_rate: 500\n")).unwrap(),
                Some(system),
            )
            .unwrap();
            assert_eq!((s.mode, s.min_polling_rate), (Mode::Adaptive, 500));
            let e = resolve_on(
                RawConfig::default(),
                parse(&format!("{UP}clipboard: true\n")).unwrap(),
                Some(system),
            )
            .unwrap_err();
            assert!(
                e.starts_with(&format!("clipboard is not available on {system},")),
                "{e}"
            );
        }
        assert_eq!(load_str(UP).unwrap().mode, Mode::Adaptive);
        assert_eq!(NO_CLIPBOARD, cfg!(any(windows, target_os = "macos")));
        assert_eq!(DEFAULT_CLIPBOARD, !NO_CLIPBOARD);
        assert_eq!(DEFAULT_MODE == Mode::Fixed, NO_CLIPBOARD);
    }

    #[test]
    fn macos_folders_follow_xdg_then_the_library() {
        let some = |s: &str| Some(std::ffi::OsString::from(s));
        assert_eq!(
            macos_dir(None, some("/Users/u"), "Application Support"),
            Some(PathBuf::from(
                "/Users/u/Library/Application Support/synergy-middle"
            ))
        );
        assert_eq!(
            macos_dir(some(""), some("/Users/u"), "Logs"),
            Some(PathBuf::from("/Users/u/Library/Logs/synergy-middle"))
        );
        assert_eq!(
            macos_dir(some("/x/config"), some("/Users/u"), "Application Support"),
            Some(PathBuf::from("/x/config/synergy-middle"))
        );
        assert_eq!(macos_dir(None, None, "Logs"), None);
        assert_eq!(macos_dir(None, some(""), "Logs"), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_defaults() {
        assert_eq!(
            resolve(RawConfig::default(), parse(UP).unwrap())
                .unwrap()
                .mode,
            Mode::Fixed
        );
        let p = default_path().unwrap();
        assert!(
            p.ends_with("synergy-middle\\config.yaml"),
            "{}",
            p.display()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_defaults() {
        assert_eq!(
            resolve(RawConfig::default(), parse(UP).unwrap())
                .unwrap()
                .mode,
            Mode::Fixed
        );
        let p = default_path().unwrap();
        assert!(p.ends_with("synergy-middle/config.yaml"), "{}", p.display());
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    #[test]
    fn linux_defaults() {
        assert_eq!(
            resolve(RawConfig::default(), parse(UP).unwrap())
                .unwrap()
                .mode,
            Mode::Adaptive
        );
        let p = default_path().unwrap();
        assert!(p.ends_with("synergy-middle/config.yaml"), "{}", p.display());
    }

    #[test]
    fn render_comments_out_the_range_in_fixed_mode() {
        let mut s = load_str(UP).unwrap();
        let text = render(&s);
        assert!(
            text.contains("\nmin_polling_rate: 250\nmax_polling_rate: 8000\n"),
            "{text}"
        );
        s.mode = Mode::Fixed;
        let text = render(&s);
        assert!(
            text.contains("\n# min_polling_rate: 250\n# max_polling_rate: 8000\n"),
            "{text}"
        );
        assert!(text.contains("\nmode: fixed\n"), "{text}");
        assert!(text.contains("\nsmoothing: true\n"), "{text}");
        assert!(text.contains("\nclipboard: true\n"), "{text}");
        s.smoothing = false;
        s.clipboard = false;
        assert!(render(&s).contains("\nsmoothing: false\n"));
        assert!(render(&s).contains("\nclipboard: false\n"));
        assert_eq!(
            resolve_on(RawConfig::default(), parse(&render(&s)).unwrap(), None).unwrap(),
            s
        );
    }
}
