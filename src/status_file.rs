//! What the running relay is doing, for the info window: `status.json` in
//! the state folder. The relay writes it whenever something in it changes,
//! at most once every `WRITE_EVERY`, to a temporary file that is then
//! renamed over it, so a reader never sees half of it. It is removed when
//! the relay ends; one left behind by a relay that was killed names a
//! process that is gone, or one that runs another program since, and
//! reads as no relay.
//!
//! The text is JSON written here by hand and read back with the YAML
//! parser the config file uses (JSON is YAML), so no JSON library is
//! needed. Paths are left out: they belong in the log.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use yaml_rust2::{Yaml, YamlLoader};

use crate::clipboard::ClipState;
use crate::config::Mode;
use crate::i18n::Lang;
use crate::tray::State;
use crate::update::{Available, Phase};

/// The file name in the state folder.
pub const FILE: &str = "status.json";

/// Least time between two writes.
pub const WRITE_EVERY: Duration = Duration::from_secs(1);

/// `status.json` in the state folder (`trace::default_dir`).
pub fn path() -> Option<PathBuf> {
    crate::trace::default_dir().map(|d| d.join(FILE))
}

/// A client relayed to the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    /// Its end of the connection, IP:PORT.
    pub address: String,
    /// "name[pid]" when it runs on this machine and could be found.
    pub process: Option<String>,
}

/// The relay as the info window shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub pid: u32,
    pub version: String,
    /// The git commit the relay was built from; None from a relay too old
    /// to write it.
    pub commit: Option<String>,
    /// The language the tray shows.
    pub lang: Lang,
    /// Local time the relay started at, "2026-12-16 09:30:05"; empty when
    /// the local time could not be had.
    pub started: String,
    pub started_unix: u64,
    pub state: State,
    /// Why the config file's settings are not (all) in use.
    pub error: Option<String>,
    pub polling_rate_hz: u32,
    pub mode: Mode,
    pub min_polling_rate: u32,
    pub max_polling_rate: u32,
    pub listen: String,
    pub upstream: String,
    /// What adaptive mode measures, once found.
    pub signal: Option<String>,
    /// None where the relay has no clipboard (Windows).
    pub clipboard: Option<ClipState>,
    /// What came of raising the relay threads' priority, once tried.
    pub thread_priority: Option<String>,
    /// What raising the Synergy client did, as last logged.
    pub client_priority: Option<String>,
    pub clients: Vec<Client>,
    /// A newer release, once a check found one.
    pub update: Option<Available>,
    /// Where updates stand.
    pub update_state: Phase,
}

fn state_name(s: State) -> &'static str {
    match s {
        State::WaitingForClient => "waiting",
        State::Connected => "connected",
        State::UpstreamUnreachable => "unreachable",
        State::ConfigError => "config_error",
    }
}

fn state_of(name: &str) -> Option<State> {
    [
        State::WaitingForClient,
        State::Connected,
        State::UpstreamUnreachable,
        State::ConfigError,
    ]
    .into_iter()
    .find(|&s| state_name(s) == name)
}

fn mode_of(name: &str) -> Option<Mode> {
    [Mode::Adaptive, Mode::Fixed]
        .into_iter()
        .find(|m| m.as_str() == name)
}

fn lang_of(code: &str) -> Option<Lang> {
    Lang::ALL.into_iter().find(|l| l.code() == code)
}

/// A JSON string the YAML parser reads back the same. Besides what JSON
/// needs escaped, characters YAML does not take bare in a quoted scalar
/// (C1 controls, line and paragraph separators, BOM, noncharacters) are
/// written as `\u` escapes too.
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0}'..='\u{1f}'
            | '\u{7f}'..='\u{9f}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{feff}'
            | '\u{fffe}'
            | '\u{ffff}' => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn quote_opt(s: Option<&str>) -> String {
    s.map_or_else(|| "null".to_string(), quote)
}

fn clipboard_json(clip: &ClipState) -> String {
    let (state, why) = match clip {
        ClipState::Off => ("off", None),
        ClipState::Opening => ("opening", None),
        ClipState::WaitingForPermission => ("waiting", None),
        ClipState::Ready => ("ready", None),
        ClipState::Reconnecting(why) => ("reconnecting", Some(why.as_str())),
        ClipState::Stopped(why) => ("stopped", Some(why.as_str())),
    };
    format!(
        "{{\"state\": {}, \"why\": {}}}",
        quote(state),
        quote_opt(why)
    )
}

fn clipboard_of(y: &Yaml) -> Result<Option<ClipState>, String> {
    if y.is_null() {
        return Ok(None);
    }
    let why = || {
        y["why"]
            .as_str()
            .map(str::to_string)
            .ok_or("clipboard.why is missing")
    };
    Ok(Some(match y["state"].as_str() {
        Some("off") => ClipState::Off,
        Some("opening") => ClipState::Opening,
        Some("waiting") => ClipState::WaitingForPermission,
        Some("ready") => ClipState::Ready,
        Some("reconnecting") => ClipState::Reconnecting(why()?),
        Some("stopped") => ClipState::Stopped(why()?),
        other => return Err(format!("clipboard.state {other:?} is not known")),
    }))
}

fn update_json(a: &Available) -> String {
    format!(
        "{{\"latest\": {}, \"url\": {}}}",
        quote(&a.latest),
        quote(&a.url)
    )
}

fn update_of(y: &Yaml) -> Result<Option<Available>, String> {
    if y.is_null() || y.is_badvalue() {
        return Ok(None);
    }
    let text = |key: &str| {
        y[key]
            .as_str()
            .map(str::to_string)
            .ok_or(format!("update.{key} is missing"))
    };
    Ok(Some(Available {
        latest: text("latest")?,
        url: text("url")?,
    }))
}

fn phase_json(p: &Phase) -> String {
    let (state, why) = match p {
        Phase::NotChecked => ("not_checked", None),
        Phase::Off => ("off", None),
        Phase::Checking => ("checking", None),
        Phase::UpToDate => ("up_to_date", None),
        Phase::Available => ("available", None),
        Phase::Installing => ("installing", None),
        Phase::Failed(why) => ("failed", Some(why.as_str())),
    };
    format!(
        "{{\"state\": {}, \"why\": {}}}",
        quote(state),
        quote_opt(why)
    )
}

/// A file written before updates were known reads as no check yet.
fn phase_of(y: &Yaml) -> Result<Phase, String> {
    if y.is_null() || y.is_badvalue() {
        return Ok(Phase::NotChecked);
    }
    Ok(match y["state"].as_str() {
        Some("not_checked") => Phase::NotChecked,
        Some("off") => Phase::Off,
        Some("checking") => Phase::Checking,
        Some("up_to_date") => Phase::UpToDate,
        Some("available") => Phase::Available,
        Some("installing") => Phase::Installing,
        Some("failed") => Phase::Failed(
            y["why"]
                .as_str()
                .map(str::to_string)
                .ok_or("update_state.why is missing")?,
        ),
        other => return Err(format!("update_state.state {other:?} is not known")),
    })
}

impl Snapshot {
    pub fn to_json(&self) -> String {
        let clients: Vec<String> = self
            .clients
            .iter()
            .map(|c| {
                format!(
                    "    {{\"address\": {}, \"process\": {}}}",
                    quote(&c.address),
                    quote_opt(c.process.as_deref())
                )
            })
            .collect();
        let clients = if clients.is_empty() {
            "[]".to_string()
        } else {
            format!("[\n{}\n  ]", clients.join(",\n"))
        };
        let fields = [
            ("pid", self.pid.to_string()),
            ("version", quote(&self.version)),
            ("commit", quote_opt(self.commit.as_deref())),
            ("language", quote(self.lang.code())),
            ("started", quote(&self.started)),
            ("started_unix", self.started_unix.to_string()),
            ("state", quote(state_name(self.state))),
            ("error", quote_opt(self.error.as_deref())),
            ("polling_rate_hz", self.polling_rate_hz.to_string()),
            ("mode", quote(self.mode.as_str())),
            ("min_polling_rate", self.min_polling_rate.to_string()),
            ("max_polling_rate", self.max_polling_rate.to_string()),
            ("listen", quote(&self.listen)),
            ("upstream", quote(&self.upstream)),
            ("signal", quote_opt(self.signal.as_deref())),
            (
                "clipboard",
                self.clipboard
                    .as_ref()
                    .map_or_else(|| "null".to_string(), clipboard_json),
            ),
            (
                "thread_priority",
                quote_opt(self.thread_priority.as_deref()),
            ),
            (
                "client_priority",
                quote_opt(self.client_priority.as_deref()),
            ),
            ("clients", clients),
            (
                "update",
                self.update
                    .as_ref()
                    .map_or_else(|| "null".to_string(), update_json),
            ),
            ("update_state", phase_json(&self.update_state)),
        ];
        let body: Vec<String> = fields
            .iter()
            .map(|(k, v)| format!("  \"{k}\": {v}"))
            .collect();
        format!("{{\n{}\n}}\n", body.join(",\n"))
    }

    pub fn from_json(text: &str) -> Result<Snapshot, String> {
        let docs = YamlLoader::load_from_str(text).map_err(|e| e.to_string())?;
        let [doc] = docs.as_slice() else {
            return Err(format!("{} documents, not one", docs.len()));
        };
        if doc.as_hash().is_none() {
            return Err("not an object".into());
        }
        let text = |key: &str| {
            doc[key]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("{key} is missing"))
        };
        let maybe = |key: &str| doc[key].as_str().map(str::to_string);
        let number = |key: &str| {
            doc[key]
                .as_i64()
                .and_then(|n| u64::try_from(n).ok())
                .ok_or_else(|| format!("{key} is missing"))
        };
        let small = |key: &str| {
            number(key).and_then(|n| u32::try_from(n).map_err(|_| format!("{key} is too big")))
        };
        let state = text("state")?;
        let mode = text("mode")?;
        let language = text("language")?;
        let clients = match &doc["clients"] {
            Yaml::Array(a) => a
                .iter()
                .map(|c| {
                    Ok(Client {
                        address: c["address"]
                            .as_str()
                            .ok_or("clients.address is missing")?
                            .to_string(),
                        process: c["process"].as_str().map(str::to_string),
                    })
                })
                .collect::<Result<Vec<_>, String>>()?,
            _ => return Err("clients is missing".into()),
        };
        Ok(Snapshot {
            pid: small("pid")?,
            version: text("version")?,
            commit: maybe("commit"),
            lang: lang_of(&language).ok_or(format!("language {language:?} is not known"))?,
            started: text("started")?,
            started_unix: number("started_unix")?,
            state: state_of(&state).ok_or(format!("state {state:?} is not known"))?,
            error: maybe("error"),
            polling_rate_hz: small("polling_rate_hz")?,
            mode: mode_of(&mode).ok_or(format!("mode {mode:?} is not known"))?,
            min_polling_rate: small("min_polling_rate")?,
            max_polling_rate: small("max_polling_rate")?,
            listen: text("listen")?,
            upstream: text("upstream")?,
            signal: maybe("signal"),
            clipboard: clipboard_of(&doc["clipboard"])?,
            thread_priority: maybe("thread_priority"),
            client_priority: maybe("client_priority"),
            clients,
            update: update_of(&doc["update"])?,
            update_state: phase_of(&doc["update_state"])?,
        })
    }
}

/// Writes `text` to `path` through a temporary file renamed over it.
pub fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

/// Keeps `status.json` up to date for the relay.
pub struct Writer {
    path: Option<PathBuf>,
    /// The text last written.
    written: Option<String>,
    at: Option<Instant>,
    /// A failure was logged; the next one is not.
    failed: bool,
}

impl Writer {
    pub fn new(path: Option<PathBuf>) -> Self {
        Writer {
            path,
            written: None,
            at: None,
            failed: false,
        }
    }

    /// Writes `snap` when it differs from what was last written and the
    /// last write is at least `WRITE_EVERY` ago. Returns whether it wrote;
    /// a change held back is written by a later call.
    pub fn offer(&mut self, snap: &Snapshot, now: Instant) -> bool {
        let Some(path) = &self.path else {
            return false;
        };
        if self
            .at
            .is_some_and(|at| now.duration_since(at) < WRITE_EVERY)
        {
            return false;
        }
        let text = snap.to_json();
        if self.written.as_ref() == Some(&text) {
            return false;
        }
        match write_atomic(path, &text) {
            Ok(()) => {
                self.written = Some(text);
                self.at = Some(now);
                self.failed = false;
                true
            }
            Err(e) => {
                if !self.failed {
                    eprintln!("status: cannot write {}: {e}", path.display());
                    self.failed = true;
                }
                self.at = Some(now);
                false
            }
        }
    }

    /// Removes the file: the relay is ending.
    pub fn remove(&mut self) {
        if let Some(path) = &self.path
            && self.written.take().is_some()
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// What the info window finds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    Running(Snapshot),
    /// No file, or the process that wrote it is gone.
    NotRunning,
    /// A file that could not be read or understood; says why.
    Unreadable(String),
}

/// Reads `path`. `alive` tells whether the process that wrote it still runs.
pub fn read(path: &Path, alive: impl Fn(u32) -> bool) -> Found {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Found::NotRunning,
        Err(e) => return Found::Unreadable(e.to_string()),
    };
    match Snapshot::from_json(&text) {
        Ok(s) if alive(s.pid) => Found::Running(s),
        Ok(_) => Found::NotRunning,
        Err(e) => Found::Unreadable(e),
    }
}

/// Whether `program`, the file a process runs, is this program: named
/// like it, also as an update leaves it behind, or like `me`, the file
/// this process runs. A pid of a relay that was killed may have gone to
/// another program since.
pub fn is_this_program(program: &Path, me: Option<&Path>) -> bool {
    let name = |p: &Path| {
        let n = p.file_name()?.to_string_lossy().to_lowercase();
        let n = n.strip_suffix(" (deleted)").unwrap_or(&n);
        Some(n.strip_suffix(".exe").unwrap_or(n).to_string())
    };
    let Some(n) = name(program) else {
        return false;
    };
    n == "synergy-middle" || n == "synergy-middle.old" || me.and_then(name).is_some_and(|m| m == n)
}

/// Whether a relay with this id runs: the process exists and runs this
/// program (`is_this_program`). A zombie or a process of another user
/// shows no program and is no relay of this one.
#[cfg(target_os = "linux")]
pub fn alive(pid: u32) -> bool {
    let exe = Path::new("/proc").join(pid.to_string()).join("exe");
    std::fs::read_link(exe)
        .is_ok_and(|program| is_this_program(&program, std::env::current_exe().ok().as_deref()))
}

/// Whether a relay with this id runs: the process runs and runs this
/// program (`is_this_program`).
#[cfg(windows)]
pub fn alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: plain call; a null handle means no such process to look at.
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return false;
    }
    let mut code = 0u32;
    // SAFETY: h is open and code outlives the call.
    let ok = unsafe { GetExitCodeProcess(h, &mut code) } != 0;
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    // SAFETY: h is open and `len` is the buffer's size in characters.
    let named =
        unsafe { QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) }
            != 0;
    // SAFETY: h was opened above.
    unsafe { CloseHandle(h) };
    if !ok || code != STILL_ACTIVE || !named {
        return false;
    }
    let program = PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
    is_this_program(&program, std::env::current_exe().ok().as_deref())
}

/// Whether a relay with this id runs: signal 0 checks that it could be
/// sent a signal, and proc_pidpath names the program it runs
/// (`is_this_program`). A process of another user is no relay of this one.
#[cfg(target_os = "macos")]
pub fn alive(pid: u32) -> bool {
    use std::os::unix::ffi::OsStringExt;
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
        fn proc_pidpath(pid: i32, buffer: *mut std::ffi::c_void, buffersize: u32) -> i32;
    }
    /// PROC_PIDPATHINFO_MAXSIZE.
    const PATH_MAX: usize = 4096;
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 sends nothing; it only checks.
    if unsafe { kill(pid, 0) } != 0 {
        return false;
    }
    let mut buf = vec![0u8; PATH_MAX];
    // SAFETY: the buffer holds PATH_MAX bytes.
    let n = unsafe { proc_pidpath(pid, buf.as_mut_ptr().cast(), PATH_MAX as u32) };
    if n <= 0 {
        return false;
    }
    buf.truncate(n as usize);
    let program = PathBuf::from(std::ffi::OsString::from_vec(buf));
    is_this_program(&program, std::env::current_exe().ok().as_deref())
}

/// Whether a process with this id runs.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn alive(_pid: u32) -> bool {
    true
}

/// Whole seconds as "H:MM:SS", the hours not capped at a day.
pub fn uptime(secs: u64) -> String {
    format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> Snapshot {
        Snapshot {
            pid: 4242,
            version: "0.3.0".into(),
            commit: Some("1234abc".into()),
            lang: Lang::Ko,
            started: "2026-12-16 09:30:05".into(),
            started_unix: 1_797_000_000,
            state: State::Connected,
            error: None,
            polling_rate_hz: 1000,
            mode: Mode::Adaptive,
            min_polling_rate: 250,
            max_polling_rate: 2000,
            listen: "127.0.0.1:24800".into(),
            upstream: "192.0.2.10:24800".into(),
            signal: Some("synergyc[11] -> kwin_wayland[22] via libei, 1 socket".into()),
            clipboard: Some(ClipState::Ready),
            thread_priority: Some("realtime (SCHED_RR 10, rtkit)".into()),
            client_priority: Some("synergy-core[784072] 1 threads nice -15".into()),
            clients: vec![
                Client {
                    address: "127.0.0.1:51000".into(),
                    process: Some("synergyc[11]".into()),
                },
                Client {
                    address: "[::1]:51001".into(),
                    process: None,
                },
            ],
            update: Some(Available {
                latest: "0.4.0".into(),
                url: "https://github.com/jollaman999/synergy-middle/releases/tag/v0.4.0".into(),
            }),
            update_state: Phase::Available,
        }
    }

    #[test]
    fn every_update_state_reads_back() {
        for phase in [
            Phase::NotChecked,
            Phase::Off,
            Phase::Checking,
            Phase::UpToDate,
            Phase::Available,
            Phase::Installing,
            Phase::Failed("checksum mismatch for \"x\"".into()),
        ] {
            for update in [None, snapshot().update] {
                let s = Snapshot {
                    update,
                    update_state: phase.clone(),
                    ..snapshot()
                };
                assert_eq!(Snapshot::from_json(&s.to_json()), Ok(s));
            }
        }
        let json = snapshot().to_json();
        assert!(json.contains(
            "\"update\": {\"latest\": \"0.4.0\", \"url\": \"https://github.com/jollaman999/synergy-middle/releases/tag/v0.4.0\"},"
        ), "{json}");
        assert!(
            json.ends_with("\"update_state\": {\"state\": \"available\", \"why\": null}\n}\n"),
            "{json}"
        );
        let i = json.find(",\n  \"update\"").unwrap();
        let old = format!("{}\n}}\n", &json[..i]);
        let read = Snapshot::from_json(&old).unwrap();
        assert_eq!(
            (read.update, read.update_state),
            (None, Phase::NotChecked),
            "a file of an older relay"
        );
        let bad = json.replace("\"available\"", "\"later\"");
        assert!(
            Snapshot::from_json(&bad)
                .unwrap_err()
                .contains("update_state.state")
        );
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "synergy-middle-status-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn json_reads_back_the_same() {
        let s = snapshot();
        assert_eq!(Snapshot::from_json(&s.to_json()), Ok(s.clone()));

        let odd = "a \"quoted\" back\\slash\nnew\tline \u{1}\u{7f}\u{85}\u{2028}\u{feff} 한글 ✓ \u{1F600} : # - [x] {y} 'z'";
        for state in [
            State::WaitingForClient,
            State::Connected,
            State::UpstreamUnreachable,
            State::ConfigError,
        ] {
            for clip in [
                None,
                Some(ClipState::Off),
                Some(ClipState::Opening),
                Some(ClipState::WaitingForPermission),
                Some(ClipState::Ready),
                Some(ClipState::Reconnecting(odd.into())),
                Some(ClipState::Stopped("portal closed".into())),
            ] {
                let t = Snapshot {
                    state,
                    mode: Mode::Fixed,
                    lang: Lang::ZhTw,
                    error: Some(odd.into()),
                    signal: None,
                    thread_priority: None,
                    clipboard: clip,
                    started: String::new(),
                    clients: Vec::new(),
                    upstream: odd.into(),
                    ..s.clone()
                };
                let json = t.to_json();
                assert_eq!(Snapshot::from_json(&json), Ok(t), "{json}");
            }
        }
    }

    #[test]
    fn the_text_is_plain_json() {
        let json = Snapshot {
            clients: vec![Client {
                address: "127.0.0.1:1".into(),
                process: None,
            }],
            clipboard: Some(ClipState::Stopped("x\"y".into())),
            ..snapshot()
        }
        .to_json();
        assert!(json.starts_with("{\n  \"pid\": 4242,\n  \"version\": \"0.3.0\",\n"));
        assert!(json.contains(
            "\"clients\": [\n    {\"address\": \"127.0.0.1:1\", \"process\": null}\n  ],\n  \"update\": "
        ));
        assert!(json.contains("\"clipboard\": {\"state\": \"stopped\", \"why\": \"x\\\"y\"},"));
        assert!(json.contains("\"state\": \"connected\","));
        assert!(json.contains("\"error\": null,"));
        assert_eq!(quote("\u{1}\u{2029}"), "\"\\u0001\\u2029\"");
    }

    #[test]
    fn broken_or_partial_text_is_an_error() {
        let good = snapshot().to_json();
        for (bad, want) in [
            ("", "0 documents"),
            ("[1, 2]", "not an object"),
            ("{\"pid\": 1}", "is missing"),
            (&good.replace("\"connected\"", "\"busy\""), "state \"busy\""),
            (&good.replace("\"adaptive\"", "\"auto\""), "mode \"auto\""),
            (&good.replace("\"ko\"", "\"kr\""), "language \"kr\""),
            (&good.replace("4242", "-1"), "pid is missing"),
            (&good.replace("4242", "99999999999"), "pid is too big"),
            (&good.replace("\"ready\"", "\"lost\""), "clipboard.state"),
            (&good[..good.len() / 2], ""),
        ] {
            let got = Snapshot::from_json(bad);
            match got {
                Err(e) => assert!(e.contains(want), "{bad:?}: {e}"),
                Ok(s) => panic!("{bad:?} read as {s:?}"),
            }
        }
    }

    #[test]
    fn a_missing_file_or_a_gone_process_is_no_relay() {
        let dir = temp_dir("read");
        let path = dir.join(FILE);
        assert_eq!(read(&path, |_| true), Found::NotRunning);
        write_atomic(&path, &snapshot().to_json()).unwrap();
        assert_eq!(read(&path, |p| p == 4242), Found::Running(snapshot()));
        assert_eq!(read(&path, |_| false), Found::NotRunning);
        std::fs::write(&path, "{\"pid\": ").unwrap();
        assert!(matches!(read(&path, |_| true), Found::Unreadable(_)));
        assert!(!dir.join("status.json.tmp").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn this_process_is_alive_and_a_reaped_one_is_not() {
        if !cfg!(any(target_os = "linux", target_os = "macos", windows)) {
            return;
        }
        assert!(alive(std::process::id()));
        let exe = std::env::current_exe().unwrap();
        let mut child = std::process::Command::new(exe)
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!alive(pid), "{pid} still alive");
    }

    #[test]
    fn only_this_program_counts_as_a_relay() {
        let me = Path::new("/build/deps/synergy_middle-0123abcd");
        for (program, want) in [
            ("/home/u/.local/bin/synergy-middle", true),
            ("/home/u/.local/bin/synergy-middle (deleted)", true),
            (
                "C:\\Users\\u\\AppData\\Local\\synergy-middle\\Synergy-Middle.exe",
                true,
            ),
            (
                "C:\\Users\\u\\AppData\\Local\\synergy-middle\\synergy-middle.old.exe",
                true,
            ),
            (
                "/Users/u/Applications/synergy-middle.app/Contents/MacOS/synergy-middle",
                true,
            ),
            ("/other/place/synergy_middle-0123abcd", true),
            ("/usr/bin/sleep", false),
            ("/usr/bin/synergy-middle-helper", false),
            ("/usr/lib/firefox/firefox", false),
            ("", false),
        ] {
            let program = program.replace("\\", std::path::MAIN_SEPARATOR_STR);
            assert_eq!(
                is_this_program(Path::new(&program), Some(me)),
                want,
                "{program}"
            );
        }
        assert!(!is_this_program(
            Path::new("/build/deps/synergy_middle-0123abcd"),
            None
        ));
    }

    /// A relay killed without removing its file, whose pid another program
    /// got since, is no relay.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn another_program_on_the_pid_of_a_killed_relay_is_no_relay() {
        let dir = temp_dir("reused");
        let path = dir.join(FILE);
        let mut other = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut s = snapshot();
        s.pid = other.id();
        write_atomic(&path, &s.to_json()).unwrap();
        let found = read(&path, alive);
        let _ = other.kill();
        let _ = other.wait();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found, Found::NotRunning);
    }

    #[test]
    fn writes_are_held_back_for_a_second_and_skipped_when_unchanged() {
        let dir = temp_dir("writer");
        let path = dir.join("sub").join(FILE);
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut w = Writer::new(Some(path.clone()));
        let a = snapshot();
        assert!(w.offer(&a, at(0)), "the first is written at once");
        assert_eq!(read(&path, |_| true), Found::Running(a.clone()));
        assert!(!w.offer(&a, at(1500)), "unchanged");

        let b = Snapshot {
            polling_rate_hz: 500,
            ..a.clone()
        };
        let c = Snapshot {
            polling_rate_hz: 750,
            ..a.clone()
        };
        assert!(w.offer(&b, at(1600)));
        assert!(!w.offer(&c, at(2000)), "within a second of the last");
        assert!(!w.offer(&c, at(2599)));
        assert_eq!(read(&path, |_| true), Found::Running(b));
        assert!(w.offer(&c, at(2600)));
        assert_eq!(read(&path, |_| true), Found::Running(c));

        w.remove();
        assert!(!path.exists());
        assert_eq!(read(&path, |_| true), Found::NotRunning);
        let mut none = Writer::new(None);
        assert!(!none.offer(&a, at(0)));
        none.remove();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn uptime_is_hours_minutes_seconds() {
        assert_eq!(uptime(0), "0:00:00");
        assert_eq!(uptime(59), "0:00:59");
        assert_eq!(uptime(3_661), "1:01:01");
        assert_eq!(uptime(90_061), "25:01:01");
    }
}
