//! Installs this program for the current user, or removes it again: from
//! the tray, whose window (`setup_ui`) calls `run`, or from the command line
//! (`--install`, `--uninstall`, `--uninstall --purge`, see `cli`).
//!
//! The files go where install.sh, install.ps1 and install-mac.sh put them,
//! so either way removes what the other installed. What those scripts take
//! from the release archive (the example config, the icons, the desktop
//! entries, the LaunchAgent) is built into the program, so the binary alone
//! installs itself.
//!
//! What touches the system besides files (stopping processes, systemd,
//! the registry, the Start menu shortcut, launchd) goes through `System`,
//! so tests run the whole install and uninstall in a folder of their own.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::i18n::{Key, Lang, fill};

pub const INSTALL_FLAG: &str = "--install";
pub const UNINSTALL_FLAG: &str = "--uninstall";
pub const PURGE_FLAG: &str = "--purge";

/// The program's name, and its file name on Linux and macOS.
pub const NAME: &str = "synergy-middle";
/// The label of the macOS LaunchAgent.
pub const AGENT_LABEL: &str = "io.github.jollaman999.synergy-middle";
/// The Windows registry key whose value `RUN_VALUE` starts the program at
/// login, under HKEY_CURRENT_USER.
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const RUN_VALUE: &str = NAME;
/// `RUN_KEY` and `RUN_VALUE` as the window and the command line show them.
pub const RUN_SHOWN: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run\synergy-middle";

const EXAMPLE_CONFIG: &str = include_str!("../contrib/config.example.yaml");
const SVG_ICON: &[u8] = include_bytes!("../contrib/synergy-middle.svg");
const ICO_ICON: &[u8] = include_bytes!("../contrib/synergy-middle.ico");
const AUTOSTART_ENTRY: &str = include_str!("../contrib/synergy-middle.desktop");
const MENU_ENTRY: &str = include_str!("../contrib/synergy-middle-menu.desktop");
const LAUNCH_AGENT: &str =
    include_str!("../contrib/macos/io.github.jollaman999.synergy-middle.plist");
const SERVICE: &str = "synergy-middle.service";
/// What the systemd unit's `[Install]` section links it from when enabled.
const SERVICE_WANTED_BY: &str = "default.target.wants";

/// A system whose layout `layout` knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    Windows,
    Macos,
}

impl Os {
    /// The system this build runs on; other Unix systems take the Linux
    /// layout.
    pub const THIS: Os = if cfg!(windows) {
        Os::Windows
    } else if cfg!(target_os = "macos") {
        Os::Macos
    } else {
        Os::Linux
    };

    /// `base` with `parts` added, with the separator of this system, so a
    /// layout of any system can be checked on any other.
    fn join(self, base: &Path, parts: &[&str]) -> PathBuf {
        let sep = if self == Os::Windows { '\\' } else { '/' };
        let mut out: OsString = base.as_os_str().to_owned();
        for part in parts {
            if !out.to_string_lossy().ends_with(['/', '\\']) {
                out.push(sep.to_string());
            }
            out.push(part);
        }
        PathBuf::from(out)
    }
}

/// Where everything goes, as the install scripts have it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub os: Os,
    /// The installed program that runs; inside `app` on macOS.
    pub program: PathBuf,
    /// macOS: the installed app bundle.
    pub app: Option<PathBuf>,
    /// What starts the program at login: the XDG autostart entry on Linux,
    /// the LaunchAgent on macOS; the registry (`RUN_KEY`) on Windows.
    pub login: Option<PathBuf>,
    /// The "synergy-middle settings" entry: the application menu entry on
    /// Linux, the Start menu shortcut on Windows.
    pub menu: Option<PathBuf>,
    /// The svg on Linux, the ico beside the program on Windows.
    pub icon: Option<PathBuf>,
    pub config: PathBuf,
    /// Linux: the systemd user unit `install.sh --systemd` writes.
    pub service: Option<PathBuf>,
    /// Folders of logs and state, removed on uninstall. A config file in one
    /// of them stays unless it is purged.
    pub state: Vec<PathBuf>,
    /// Windows: where a program that cannot be deleted while it runs is
    /// moved to.
    pub temp: Option<PathBuf>,
}

/// A variable of `env` that is set and not empty.
fn var(env: &impl Fn(&str) -> Option<OsString>, name: &str) -> Option<PathBuf> {
    env(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

impl Layout {
    /// The layout on `os` with the environment `env`; `None` when the home
    /// folder (`HOME`, or `LOCALAPPDATA` and `APPDATA` on Windows) is not set.
    /// The `XDG_*` variables move the folders as they do for the scripts.
    pub fn of(os: Os, env: impl Fn(&str) -> Option<OsString>) -> Option<Layout> {
        match os {
            Os::Linux => {
                let home = var(&env, "HOME")?;
                let conf = var(&env, "XDG_CONFIG_HOME").unwrap_or(os.join(&home, &[".config"]));
                let data =
                    var(&env, "XDG_DATA_HOME").unwrap_or(os.join(&home, &[".local", "share"]));
                let state =
                    var(&env, "XDG_STATE_HOME").unwrap_or(os.join(&home, &[".local", "state"]));
                Some(Layout {
                    os,
                    program: os.join(&home, &[".local", "bin", NAME]),
                    app: None,
                    login: Some(os.join(&conf, &["autostart", "synergy-middle.desktop"])),
                    menu: Some(os.join(&data, &["applications", "synergy-middle.desktop"])),
                    icon: Some(os.join(
                        &data,
                        &["icons", "hicolor", "scalable", "apps", "synergy-middle.svg"],
                    )),
                    config: os.join(&conf, &[NAME, "config.yaml"]),
                    service: Some(os.join(&conf, &["systemd", "user", SERVICE])),
                    state: vec![os.join(&state, &[NAME])],
                    temp: None,
                })
            }
            Os::Windows => {
                let local = var(&env, "LOCALAPPDATA")?;
                let roaming = var(&env, "APPDATA")?;
                let dir = os.join(&local, &["Programs", NAME]);
                let temp = var(&env, "TEMP")
                    .or_else(|| var(&env, "TMP"))
                    .unwrap_or(os.join(&local, &["Temp"]));
                Some(Layout {
                    os,
                    program: os.join(&dir, &["synergy-middle.exe"]),
                    app: None,
                    login: None,
                    menu: Some(os.join(
                        &roaming,
                        &[
                            "Microsoft",
                            "Windows",
                            "Start Menu",
                            "Programs",
                            "synergy-middle.lnk",
                        ],
                    )),
                    icon: Some(os.join(&dir, &["synergy-middle.ico"])),
                    config: os.join(&roaming, &[NAME, "config.yaml"]),
                    service: None,
                    state: vec![os.join(&local, &[NAME])],
                    temp: Some(temp),
                })
            }
            Os::Macos => {
                let home = var(&env, "HOME")?;
                let library = |xdg: &str, folder: &str| {
                    var(&env, xdg)
                        .map(|d| os.join(&d, &[NAME]))
                        .unwrap_or(os.join(&home, &["Library", folder, NAME]))
                };
                let app = os.join(&home, &["Applications", "synergy-middle.app"]);
                let mut state = vec![library("XDG_STATE_HOME", "Application Support")];
                let logs = library("XDG_STATE_HOME", "Logs");
                if !state.contains(&logs) {
                    state.push(logs);
                }
                Some(Layout {
                    os,
                    program: os.join(&app, &["Contents", "MacOS", NAME]),
                    app: Some(app),
                    login: Some(os.join(
                        &home,
                        &["Library", "LaunchAgents", &format!("{AGENT_LABEL}.plist")],
                    )),
                    menu: None,
                    icon: None,
                    config: os.join(
                        &library("XDG_CONFIG_HOME", "Application Support"),
                        &["config.yaml"],
                    ),
                    service: None,
                    state,
                    temp: None,
                })
            }
        }
    }

    /// The layout of this system and this process's environment.
    pub fn current() -> Option<Layout> {
        Layout::of(Os::THIS, |k| std::env::var_os(k))
    }

    /// What being installed means: the program, or the app on macOS.
    pub fn installed_item(&self) -> &Path {
        self.app.as_deref().unwrap_or(&self.program)
    }

    pub fn is_installed(&self) -> bool {
        self.installed_item().exists()
    }

    /// What a running copy is copied from for this layout: the program
    /// `exe`, or on macOS the app bundle it runs from.
    pub fn source_of(&self, exe: &Path) -> Result<PathBuf, String> {
        if self.os != Os::Macos {
            return Ok(exe.to_path_buf());
        }
        crate::update::app_bundle_of(exe).ok_or_else(|| {
            format!(
                "{} does not run from synergy-middle.app; install from the app",
                exe.display()
            )
        })
    }
}

/// The Windows program `path` under `%SystemRoot%\System32`: started by a
/// bare name, Windows looks for it beside this program first.
pub fn windows_program(path: &str) -> PathBuf {
    windows_program_in(std::env::var_os("SystemRoot"), path)
}

fn windows_program_in(root: Option<OsString>, path: &str) -> PathBuf {
    let root = root
        .filter(|r| !r.is_empty())
        .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    Os::Windows.join(&root, &["System32", path])
}

/// True when this program is installed for this user.
pub fn is_installed() -> bool {
    Layout::current().is_some_and(|l| l.is_installed())
}

/// The installed program to start in place of this one, when this one is
/// not it.
pub fn other_installed_program() -> Option<PathBuf> {
    let layout = Layout::current()?;
    let exe = std::env::current_exe().ok()?;
    (layout.program.is_file() && !same_file(&exe, &layout.program)).then_some(layout.program)
}

/// True when `a` and `b` name the same existing file.
pub fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) if cfg!(windows) => {
            x.to_string_lossy().to_lowercase() == y.to_string_lossy().to_lowercase()
        }
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Install,
    /// `purge` deletes the config file too.
    Uninstall {
        purge: bool,
    },
}

impl Action {
    /// The command line options that run this action.
    pub fn args(self) -> Vec<&'static str> {
        match self {
            Action::Install => vec![INSTALL_FLAG],
            Action::Uninstall { purge: false } => vec![UNINSTALL_FLAG],
            Action::Uninstall { purge: true } => vec![UNINSTALL_FLAG, PURGE_FLAG],
        }
    }
}

/// One thing install or uninstall did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Done {
    Installed(PathBuf),
    /// The program to install is the one already in place.
    InPlace(PathBuf),
    Created(PathBuf),
    KeptExisting(PathBuf),
    Kept(PathBuf),
    Removed(PathBuf),
    NotRemoved(PathBuf, String),
    /// The logs and state in a folder are gone (a config file there stays).
    StateRemoved(PathBuf),
    Stopped(u32),
    LoginOn(String),
    LoginOff(String),
    /// The systemd user service runs on: it is not stopped.
    ServiceRunning,
    /// Windows: a program in use moved to `to`, deleted at the next restart
    /// when `at_reboot`.
    MovedAside {
        from: PathBuf,
        to: PathBuf,
        at_reboot: bool,
    },
    /// macOS: started through launchd.
    Launched,
    /// macOS: not started now, for this reason; it starts at the next login.
    NotLaunched(String),
}

impl Done {
    /// The line for it in `lang`; `Lang::En` on the command line.
    pub fn text(&self, lang: Lang) -> String {
        let path = |key: Key, p: &Path| fill(key.text(lang), &[("path", &p.display())]);
        match self {
            Done::Installed(p) => path(Key::DoneInstalled, p),
            Done::InPlace(p) => path(Key::DoneInPlace, p),
            Done::Created(p) => path(Key::DoneCreated, p),
            Done::KeptExisting(p) => path(Key::DoneKeptExisting, p),
            Done::Kept(p) => path(Key::DoneKept, p),
            Done::Removed(p) => path(Key::DoneRemoved, p),
            Done::NotRemoved(p, why) => fill(
                Key::DoneNotRemoved.text(lang),
                &[("path", &p.display()), ("why", why)],
            ),
            Done::StateRemoved(p) => path(Key::DoneStateRemoved, p),
            Done::Stopped(pid) => fill(Key::DoneStopped.text(lang), &[("pid", pid)]),
            Done::LoginOn(what) => fill(Key::DoneLoginOn.text(lang), &[("what", what)]),
            Done::LoginOff(what) => fill(Key::DoneLoginOff.text(lang), &[("what", what)]),
            Done::ServiceRunning => Key::DoneServiceRunning.text(lang).to_string(),
            Done::MovedAside {
                from,
                to,
                at_reboot,
            } => {
                let key = if *at_reboot {
                    Key::DoneMovedAside
                } else {
                    Key::DoneMovedAsideLeft
                };
                fill(
                    key.text(lang),
                    &[("path", &from.display()), ("to", &to.display())],
                )
            }
            Done::Launched => Key::DoneLaunched.text(lang).to_string(),
            Done::NotLaunched(why) => fill(Key::DoneNotLaunched.text(lang), &[("why", why)]),
        }
    }
}

/// What install or uninstall did, and the error it stopped at.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outcome {
    pub done: Vec<Done>,
    pub error: Option<String>,
}

impl Outcome {
    pub fn ok(&self) -> bool {
        self.error.is_none()
    }
}

/// One line of what an action will do: what it is and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub what: Key,
    pub target: String,
}

/// What `action` will install or remove, for the window.
pub fn plan(layout: &Layout, action: Action) -> Vec<Row> {
    let row = |what: Key, p: &Path| Row {
        what,
        target: p.display().to_string(),
    };
    let mut rows = Vec::new();
    let install = action == Action::Install;
    let wanted = |p: &Path| install || p.exists();
    if wanted(layout.installed_item()) {
        rows.push(row(Key::SetupProgram, layout.installed_item()));
    }
    match &layout.login {
        Some(p) if wanted(p) => rows.push(row(Key::SetupLogin, p)),
        Some(_) => {}
        None => rows.push(Row {
            what: Key::SetupLogin,
            target: RUN_SHOWN.into(),
        }),
    }
    for (what, p) in [
        (Key::SetupMenu, &layout.menu),
        (Key::SetupIcon, &layout.icon),
    ] {
        if let Some(p) = p
            && wanted(p)
        {
            rows.push(row(what, p));
        }
    }
    if !install {
        if let Some(p) = &layout.service
            && p.exists()
        {
            rows.push(row(Key::SetupService, p));
        }
        for dir in &layout.state {
            if dir.exists() {
                rows.push(row(Key::SetupState, dir));
            }
        }
    }
    if wanted(&layout.config) {
        rows.push(row(Key::SetupConfig, &layout.config));
    }
    rows
}

/// The example config for `os`: on Windows and macOS the Synergy client
/// shares the clipboard itself and the relay refuses `clipboard: true`.
pub fn config_text(os: Os) -> String {
    if os == Os::Linux {
        return EXAMPLE_CONFIG.to_string();
    }
    let mut out = String::with_capacity(EXAMPLE_CONFIG.len());
    for line in EXAMPLE_CONFIG.lines() {
        let key = line.trim_start().strip_prefix("clipboard");
        if key.is_some_and(|rest| rest.trim_start().starts_with(':')) {
            out.push_str("clipboard: false");
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

/// A desktop entry of `template` that runs `program`, as install.sh writes
/// it: `Exec=synergy-middle` becomes `Exec="<program>"`.
pub fn desktop_entry(template: &str, program: &Path) -> String {
    let mut quoted = String::new();
    for c in program.display().to_string().chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    let mut out = String::with_capacity(template.len() + quoted.len());
    for line in template.lines() {
        match line.strip_prefix("Exec=synergy-middle") {
            Some(rest) => out.push_str(&format!("Exec=\"{quoted}\"{rest}")),
            None => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

/// The LaunchAgent of `template` that starts `program`.
pub fn launch_agent(template: &str, program: &Path) -> String {
    let escaped = program
        .display()
        .to_string()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    template.replace("@PROGRAM@", &escaped)
}

/// The Start menu shortcut to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcut {
    pub link: PathBuf,
    pub program: PathBuf,
    pub icon: PathBuf,
}

/// How many processes up `ancestors` looks.
const MAX_ANCESTORS: usize = 64;

/// The processes `pid` was started from, its parent first, as `parent_of`
/// gives each one's parent. Uninstall leaves them running: the setup window
/// that ran it as administrator runs the same program, and so does the
/// relay that opened the window.
fn ancestors(pid: u32, parent_of: impl Fn(u32) -> Option<u32>) -> Vec<u32> {
    let mut out = Vec::new();
    let mut at = pid;
    while out.len() < MAX_ANCESTORS {
        match parent_of(at) {
            Some(p) if p != 0 && p != pid && !out.contains(&p) => {
                out.push(p);
                at = p;
            }
            _ => break,
        }
    }
    out
}

/// The processes `stop` leaves running: this one, those it was started
/// from and `keep`.
fn spared(keep: &[u32], parent_of: impl Fn(u32) -> Option<u32>) -> Vec<u32> {
    let me = std::process::id();
    let mut out = ancestors(me, parent_of);
    out.push(me);
    out.extend(keep);
    out
}

/// What install and uninstall ask of the system besides files. `system`
/// gives the real one; tests put in their own.
#[derive(Clone, Copy)]
pub struct System {
    /// Stops the processes of this user running `program`, other than this
    /// one, the ones it was started from (`ancestors`) and `keep`; gives the
    /// ids of those stopped.
    pub stop: fn(program: &Path, keep: &[u32]) -> Vec<u32>,
    /// Linux: whether the systemd user service runs, and a daemon-reload.
    pub service_active: fn() -> bool,
    pub service_reload: fn(),
    /// Linux: stops the systemd user service when it runs; gives its main
    /// process when that is known and it stopped.
    pub service_stop: fn() -> Option<u32>,
    /// Windows: the `RUN_KEY` value, set to the quoted program, and
    /// removed (true when there was one).
    pub set_run_value: fn(&Path) -> Result<(), String>,
    pub remove_run_value: fn() -> Result<bool, String>,
    pub shortcut: fn(&Shortcut) -> Result<(), String>,
    /// Windows: has the moved program deleted at the next restart.
    pub delete_at_reboot: fn(&Path) -> bool,
    /// macOS: launchd. `agent_unload` stops the copy launchd started and
    /// gives whether the agent was loaded.
    pub agent_unload: fn() -> bool,
    pub agent_load: fn(&Path) -> Result<(), String>,
    pub unquarantine: fn(&Path),
    /// Whether a relay runs (holds `instance::RELAY`).
    pub relay_running: fn() -> bool,
}

/// The system calls of this system.
pub fn system() -> System {
    System {
        stop: sys::stop,
        service_active: sys::service_active,
        service_reload: sys::service_reload,
        service_stop: sys::service_stop,
        set_run_value: sys::set_run_value,
        remove_run_value: sys::remove_run_value,
        shortcut: sys::shortcut,
        delete_at_reboot: sys::delete_at_reboot,
        agent_unload: sys::agent_unload,
        agent_load: sys::agent_load,
        unquarantine: sys::unquarantine,
        relay_running: || {
            matches!(
                crate::instance::hold_named(crate::instance::RELAY),
                crate::instance::Hold::Taken
            )
        },
    }
}

/// Writes files, giving them to the owner of the home folder when run as
/// root (pkexec, sudo, an administrator prompt on macOS), so the user can
/// still change and remove them.
struct Files {
    owner: Option<(u32, u32)>,
}

impl Files {
    fn new() -> Files {
        Files {
            owner: sys::owner_for_root(),
        }
    }

    #[cfg(unix)]
    fn own(&self, path: &Path) {
        if let Some((uid, gid)) = self.owner {
            let _ = std::os::unix::fs::lchown(path, Some(uid), Some(gid));
        }
    }

    #[cfg(not(unix))]
    fn own(&self, _path: &Path) {
        let _ = self.owner;
    }

    /// Makes `dir` and the folders above it that are missing.
    fn mkdirs(&self, dir: &Path) -> Result<(), String> {
        let mut missing = Vec::new();
        let mut at = Some(dir);
        while let Some(d) = at {
            if d.as_os_str().is_empty() || d.exists() {
                break;
            }
            missing.push(d);
            at = d.parent();
        }
        for d in missing.into_iter().rev() {
            match std::fs::create_dir(d) {
                Ok(()) => self.own(d),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(format!("cannot create {}: {e}", d.display())),
            }
        }
        Ok(())
    }

    /// Writes `bytes` to `path` through a new file beside it, readable by
    /// all and executable when `exec`.
    fn write(&self, path: &Path, bytes: &[u8], exec: bool) -> Result<(), String> {
        let dir = path
            .parent()
            .ok_or_else(|| format!("{} has no folder", path.display()))?;
        self.mkdirs(dir)?;
        let tmp = dir.join(format!(".synergy-middle-setup-{}.tmp", std::process::id()));
        let cannot = |e: io::Error| format!("cannot write {}: {e}", path.display());
        let _ = std::fs::remove_file(&tmp);
        let written = (|| {
            std::fs::write(&tmp, bytes)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = if exec { 0o755 } else { 0o644 };
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
            }
            #[cfg(not(unix))]
            let _ = exec;
            std::fs::rename(&tmp, path)
        })();
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(cannot(e));
        }
        self.own(path);
        Ok(())
    }

    /// Copies the folder `from` to the new folder `to`, links as links.
    fn copy_tree(&self, from: &Path, to: &Path) -> Result<(), String> {
        let cannot = |p: &Path, e: io::Error| format!("cannot copy to {}: {e}", p.display());
        std::fs::create_dir(to).map_err(|e| cannot(to, e))?;
        self.own(to);
        let entries =
            std::fs::read_dir(from).map_err(|e| format!("cannot read {}: {e}", from.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("cannot read {}: {e}", from.display()))?;
            let src = entry.path();
            let dst = to.join(entry.file_name());
            let kind = entry.file_type().map_err(|e| cannot(&dst, e))?;
            if kind.is_dir() {
                self.copy_tree(&src, &dst)?;
                continue;
            }
            if kind.is_symlink() {
                #[cfg(unix)]
                {
                    let target = std::fs::read_link(&src).map_err(|e| cannot(&dst, e))?;
                    std::os::unix::fs::symlink(target, &dst).map_err(|e| cannot(&dst, e))?;
                    self.own(&dst);
                    continue;
                }
                #[cfg(not(unix))]
                return Err(format!("cannot copy the link {}", src.display()));
            }
            std::fs::copy(&src, &dst).map_err(|e| cannot(&dst, e))?;
            self.own(&dst);
        }
        Ok(())
    }
}

/// Removes the file or folder `path`; false when there was none.
fn remove_any(path: &Path) -> io::Result<bool> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if meta.is_dir() {
        std::fs::remove_dir_all(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(true)
}

/// Removes `path` and says so.
/// The menu entry as it was named before 0.4.3, when it opened the settings
/// window: install and uninstall remove it.
fn old_menu(layout: &Layout) -> Option<PathBuf> {
    let name = match layout.os {
        Os::Linux => "synergy-middle-settings.desktop",
        Os::Windows => "synergy-middle settings.lnk",
        Os::Macos => return None,
    };
    layout.menu.as_ref().map(|m| m.with_file_name(name))
}

/// Makes the desktop see an icon just written under an icon theme folder
/// that has a cache (`icon-theme.cache`, often left there by other
/// programs): a cache without the icon hides it, and the dock shows a
/// generic one. The cache is rebuilt, or, without the tool, marked out of
/// date by touching the theme folder.
fn refresh_icon_cache(icon: &Path) {
    // .../hicolor/scalable/apps/synergy-middle.svg
    let Some(theme) = icon.ancestors().nth(3) else {
        return;
    };
    if !theme.join("icon-theme.cache").exists() {
        return;
    }
    let rebuilt = std::process::Command::new("gtk-update-icon-cache")
        .args(["--force", "--ignore-theme-index", "--quiet"])
        .arg(theme)
        .status()
        .is_ok_and(|s| s.success());
    if !rebuilt && let Ok(dir) = std::fs::File::open(theme) {
        let _ = dir.set_modified(std::time::SystemTime::now());
    }
}

fn remove(path: &Path, done: &mut Vec<Done>) -> Result<(), String> {
    match remove_any(path) {
        Ok(true) => {
            done.push(Done::Removed(path.to_path_buf()));
            Ok(())
        }
        Ok(false) => Ok(()),
        Err(e) => Err(format!("cannot remove {}: {e}", path.display())),
    }
}

/// The folder a write to `path` needs, or the nearest one above it that
/// exists.
fn existing_folder(path: &Path) -> Option<PathBuf> {
    let mut at = path.parent();
    while let Some(d) = at {
        if d.is_dir() {
            return Some(d.to_path_buf());
        }
        at = d.parent();
    }
    None
}

/// True when a file can be made in `dir`.
fn can_write_in(dir: &Path) -> bool {
    let probe = dir.join(format!(".synergy-middle-write-test-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(e) => e.kind() == io::ErrorKind::AlreadyExists,
    }
}

/// The folders `action` writes in that this user cannot write in. When
/// there are any, it has to run as administrator.
pub fn unwritable(layout: &Layout, action: Action) -> Vec<PathBuf> {
    let mut targets: Vec<&Path> = vec![layout.installed_item(), &layout.config];
    targets.extend(
        [&layout.login, &layout.menu, &layout.icon]
            .into_iter()
            .flatten()
            .map(PathBuf::as_path),
    );
    if let Action::Uninstall { purge } = action {
        targets.retain(|p| p.exists() && (purge || *p != layout.config));
        targets.extend(
            layout
                .service
                .iter()
                .map(PathBuf::as_path)
                .filter(|p| p.exists()),
        );
        targets.extend(
            layout
                .state
                .iter()
                .map(PathBuf::as_path)
                .filter(|p| p.exists()),
        );
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for dir in targets.into_iter().filter_map(existing_folder) {
        if !out.contains(&dir) && !can_write_in(&dir) {
            out.push(dir);
        }
    }
    out
}

/// Runs `action` for the program running now. `keep` is a process that is
/// not stopped on uninstall: the relay that opened the window, which quits
/// by itself once it is done.
pub fn run(layout: &Layout, action: Action, keep: Option<u32>) -> Outcome {
    run_keeping(layout, action, keep.as_slice())
}

/// `run`, leaving the processes `keep` running on uninstall.
fn run_keeping(layout: &Layout, action: Action, keep: &[u32]) -> Outcome {
    let sys = system();
    match action {
        Action::Install => {
            let source = std::env::current_exe()
                .map_err(|e| format!("cannot find this program: {e}"))
                .and_then(|exe| layout.source_of(&exe));
            match source {
                Ok(src) => install(layout, &src, &sys),
                Err(e) => Outcome {
                    done: Vec::new(),
                    error: Some(e),
                },
            }
        }
        Action::Uninstall { purge } => uninstall(layout, purge, keep, &sys),
    }
}

/// Installs `source` (the program, or the app bundle on macOS) as `layout`
/// has it.
pub fn install(layout: &Layout, source: &Path, sys: &System) -> Outcome {
    let mut out = Outcome::default();
    if let Err(e) = install_steps(layout, source, sys, &mut out.done) {
        out.error = Some(e);
    }
    out
}

fn install_steps(
    layout: &Layout,
    source: &Path,
    sys: &System,
    done: &mut Vec<Done>,
) -> Result<(), String> {
    let files = Files::new();
    if layout.os == Os::Macos {
        (sys.agent_unload)();
    }
    let item = layout.installed_item();
    if same_file(source, item) {
        done.push(Done::InPlace(item.to_path_buf()));
    } else if let Some(app) = &layout.app {
        install_app(&files, source, app, sys)?;
        done.push(Done::Installed(app.clone()));
    } else {
        let bytes =
            std::fs::read(source).map_err(|e| format!("cannot read {}: {e}", source.display()))?;
        if let Some(dir) = layout.program.parent() {
            files.mkdirs(dir)?;
        }
        crate::update::replace(&layout.program, &bytes, crate::update::SWAP)?;
        files.own(&layout.program);
        done.push(Done::Installed(layout.program.clone()));
    }

    if layout.config.exists() {
        done.push(Done::KeptExisting(layout.config.clone()));
    } else {
        files.write(&layout.config, config_text(layout.os).as_bytes(), false)?;
        done.push(Done::Created(layout.config.clone()));
    }

    match layout.os {
        Os::Linux => {
            let program = &layout.program;
            let pairs = [
                (&layout.icon, SVG_ICON.to_vec()),
                (
                    &layout.menu,
                    desktop_entry(MENU_ENTRY, program).into_bytes(),
                ),
                (
                    &layout.login,
                    desktop_entry(AUTOSTART_ENTRY, program).into_bytes(),
                ),
            ];
            for (path, bytes) in pairs {
                if let Some(p) = path {
                    files.write(p, &bytes, false)?;
                    done.push(Done::Installed(p.clone()));
                }
            }
            if let Some(old) = old_menu(layout) {
                remove(&old, done)?;
            }
            if let Some(icon) = &layout.icon {
                refresh_icon_cache(icon);
            }
            retire_service(layout, sys, done)?;
        }
        Os::Windows => {
            remove_moved_aside(layout, done);
            if let Some(old) = old_menu(layout) {
                remove(&old, done)?;
            }
            if let Some(icon) = &layout.icon {
                files.write(icon, ICO_ICON, false)?;
                done.push(Done::Installed(icon.clone()));
            }
            (sys.set_run_value)(&layout.program)?;
            done.push(Done::LoginOn(RUN_SHOWN.into()));
            if let (Some(link), Some(icon)) = (&layout.menu, &layout.icon) {
                if let Some(dir) = link.parent() {
                    files.mkdirs(dir)?;
                }
                (sys.shortcut)(&Shortcut {
                    link: link.clone(),
                    program: layout.program.clone(),
                    icon: icon.clone(),
                })?;
                done.push(Done::Installed(link.clone()));
            }
        }
        Os::Macos => {
            if let Some(agent) = &layout.login {
                let bundled = layout
                    .app
                    .as_ref()
                    .map(|a| {
                        Os::Macos.join(
                            a,
                            &["Contents", "Resources", &format!("{AGENT_LABEL}.plist")],
                        )
                    })
                    .and_then(|p| std::fs::read_to_string(p).ok());
                let template = bundled.as_deref().unwrap_or(LAUNCH_AGENT);
                let text = launch_agent(template, &layout.program);
                files.write(agent, text.as_bytes(), false)?;
                done.push(Done::Installed(agent.clone()));
                if (sys.relay_running)() {
                    done.push(Done::NotLaunched("synergy-middle is running".into()));
                } else {
                    match (sys.agent_load)(agent) {
                        Ok(()) => done.push(Done::Launched),
                        Err(e) => done.push(Done::NotLaunched(e)),
                    }
                }
            }
        }
    }
    Ok(())
}

/// Copies the app bundle `source` in place of `app`.
fn install_app(files: &Files, source: &Path, app: &Path, sys: &System) -> Result<(), String> {
    let dir = app
        .parent()
        .ok_or_else(|| format!("{} has no folder", app.display()))?;
    files.mkdirs(dir)?;
    let pid = std::process::id();
    let new = dir.join(format!(".synergy-middle-setup-{pid}.app"));
    let old = dir.join(format!(".synergy-middle-old-{pid}.app"));
    let _ = remove_any(&new);
    let _ = remove_any(&old);
    if let Err(e) = files.copy_tree(source, &new) {
        let _ = remove_any(&new);
        return Err(e);
    }
    (sys.unquarantine)(&new);
    let had = app.exists();
    if had && let Err(e) = std::fs::rename(app, &old) {
        let _ = remove_any(&new);
        return Err(format!("cannot move {} aside: {e}", app.display()));
    }
    if let Err(e) = std::fs::rename(&new, app) {
        if had {
            let _ = std::fs::rename(&old, app);
        }
        let _ = remove_any(&new);
        return Err(format!("cannot write {}: {e}", app.display()));
    }
    let _ = remove_any(&old);
    Ok(())
}

/// Turns off and removes the systemd user unit, if there is one. A running
/// service is not stopped; that is said instead.
fn retire_service(layout: &Layout, sys: &System, done: &mut Vec<Done>) -> Result<(), String> {
    let Some(unit) = &layout.service else {
        return Ok(());
    };
    if !unit.exists() {
        return Ok(());
    }
    if let Some(dir) = unit.parent() {
        remove(&dir.join(SERVICE_WANTED_BY).join(SERVICE), done)?;
    }
    remove(unit, done)?;
    (sys.service_reload)();
    if (sys.service_active)() {
        done.push(Done::ServiceRunning);
    }
    Ok(())
}

/// Removes what `install` put in place; the config file only with `purge`.
/// Unlike install, it stops the systemd user service before removing its
/// unit, as install.sh does: the program it runs goes.
pub fn uninstall(layout: &Layout, purge: bool, keep: &[u32], sys: &System) -> Outcome {
    let mut out = Outcome::default();
    if let Err(e) = uninstall_steps(layout, purge, keep, sys, &mut out.done) {
        out.error = Some(e);
    }
    out
}

fn uninstall_steps(
    layout: &Layout,
    purge: bool,
    keep: &[u32],
    sys: &System,
    done: &mut Vec<Done>,
) -> Result<(), String> {
    if layout.os == Os::Macos {
        (sys.agent_unload)();
    }
    if layout.program.exists() {
        done.extend(
            (sys.stop)(&layout.program, keep)
                .into_iter()
                .map(Done::Stopped),
        );
    }
    if layout.service.as_ref().is_some_and(|u| u.exists())
        && let Some(pid) = (sys.service_stop)()
    {
        done.push(Done::Stopped(pid));
    }
    match &layout.app {
        Some(app) => remove(app, done)?,
        None => {
            if layout.os == Os::Windows {
                remove_moved_aside(layout, done);
            }
            remove_program(layout, sys, done)?
        }
    }
    retire_service(layout, sys, done)?;
    if layout.os == Os::Windows && (sys.remove_run_value)()? {
        done.push(Done::LoginOff(RUN_SHOWN.into()));
    }
    for p in [&layout.login, &layout.menu].into_iter().flatten() {
        remove(p, done)?;
    }
    if let Some(old) = old_menu(layout) {
        remove(&old, done)?;
    }
    if let Some(icon) = &layout.icon {
        remove(icon, done)?;
    }
    if layout.os == Os::Windows
        && let Some(dir) = layout.program.parent()
    {
        let _ = std::fs::remove_dir(dir);
    }
    for dir in &layout.state {
        done.extend(remove_state(dir, &layout.config));
    }
    if purge {
        remove(&layout.config, done)?;
        if let Some(dir) = layout.config.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    } else if layout.config.exists() {
        done.push(Done::Kept(layout.config.clone()));
    }
    Ok(())
}

/// Removes the program, before anything else, so that what starts it stays
/// when it cannot go. On Windows one still running (this one, say) is
/// moved aside instead (`move_aside`) and deleted at the next restart.
/// The copy an update left beside it goes too.
fn remove_program(layout: &Layout, sys: &System, done: &mut Vec<Done>) -> Result<(), String> {
    let mut paths = vec![layout.program.clone()];
    if layout.os == Os::Windows {
        paths.push(crate::update::old_path(&layout.program));
    }
    for (n, path) in paths.iter().enumerate() {
        let error = match remove_any(path) {
            Ok(true) => {
                done.push(Done::Removed(path.clone()));
                continue;
            }
            Ok(false) => continue,
            Err(e) => format!("cannot remove {}: {e}", path.display()),
        };
        if layout.os != Os::Windows {
            return Err(error);
        }
        let to = move_aside(layout.os, path, layout.temp.as_deref(), n)
            .map_err(|e| format!("{error}; {e}"))?;
        let at_reboot = (sys.delete_at_reboot)(&to);
        done.push(Done::MovedAside {
            from: path.clone(),
            to,
            at_reboot,
        });
    }
    Ok(())
}

/// How `move_aside` names the programs it moves, before the process id.
const MOVED_ASIDE: &str = "synergy-middle-removed-";

/// Deletes the programs an earlier uninstall moved aside (`move_aside`), in
/// the program's folder and the temporary folder: Windows deletes them at
/// the next restart only for an administrator. One still running stays.
fn remove_moved_aside(layout: &Layout, done: &mut Vec<Done>) {
    let dirs = layout
        .program
        .parent()
        .into_iter()
        .chain(layout.temp.as_deref());
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(MOVED_ASIDE)
                && name.ends_with(".exe")
                && std::fs::remove_file(entry.path()).is_ok()
            {
                done.push(Done::Removed(entry.path()));
            }
        }
    }
}

/// Moves the program `path`, which cannot be deleted while it runs, out of
/// the way under a name of its own (`n` tells the copies apart): to the
/// temporary folder `temp`, or beside itself when `temp` is on another
/// drive, where a file cannot be renamed to. Gives where it went.
fn move_aside(os: Os, path: &Path, temp: Option<&Path>, n: usize) -> Result<PathBuf, String> {
    let name = format!("{MOVED_ASIDE}{}-{n}.exe", std::process::id());
    let places = temp
        .map(|t| os.join(t, &[&name]))
        .into_iter()
        .chain(Some(path.with_file_name(&name)));
    let mut failed = Vec::new();
    for to in places {
        let _ = std::fs::remove_file(&to);
        match std::fs::rename(path, &to) {
            Ok(()) => return Ok(to),
            Err(e) => failed.push(format!("to {}: {e}", to.display())),
        }
    }
    Err(format!("moving it away failed too ({})", failed.join("; ")))
}

/// Removes the logs and state in `dir`, all but `config` when that is in
/// it. Gives what happened, if there was anything.
pub fn remove_state(dir: &Path, config: &Path) -> Option<Done> {
    if !dir.is_dir() {
        return None;
    }
    let keep = config.parent() == Some(dir) && config.exists();
    let result = if keep {
        std::fs::read_dir(dir).and_then(|entries| {
            for entry in entries {
                let path = entry?.path();
                if path != config {
                    remove_any(&path)?;
                }
            }
            Ok(())
        })
    } else {
        std::fs::remove_dir_all(dir)
    };
    Some(match result {
        Ok(()) => Done::StateRemoved(dir.to_path_buf()),
        Err(e) => Done::NotRemoved(dir.to_path_buf(), e.to_string()),
    })
}

/// Removes the logs and state again once the relay quit after an uninstall:
/// it may have written some after the window removed them.
pub fn forget_state() {
    if let Some(layout) = Layout::current() {
        for dir in &layout.state {
            let _ = remove_state(dir, &layout.config);
        }
    }
}

/// Hidden options the setup window gives the program it runs as
/// administrator: the window and the relay that opened it, which are left
/// running, and the profile of the user at the window (`own_profile`).
pub const WINDOW_PID_FLAG: &str = "--window-pid";
pub const RELAY_PID_FLAG: &str = "--relay-pid";
pub const PROFILE_FLAG: &str = "--for-profile";

/// What the setup window hands to the program it runs as administrator.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Handoff {
    pub window: Option<u32>,
    pub relay: Option<u32>,
    pub profile: Option<String>,
}

impl Handoff {
    /// The hidden options that give it.
    pub fn args(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (flag, pid) in [(WINDOW_PID_FLAG, self.window), (RELAY_PID_FLAG, self.relay)] {
            if let Some(pid) = pid {
                out.extend([flag.to_string(), pid.to_string()]);
            }
        }
        if let Some(p) = &self.profile {
            out.extend([PROFILE_FLAG.to_string(), p.clone()]);
        }
        out
    }

    /// The processes to leave running.
    fn keep(&self) -> Vec<u32> {
        self.window.into_iter().chain(self.relay).collect()
    }
}

/// The variable `Layout::of` places the folders by: whose they are.
fn profile_var(os: Os) -> &'static str {
    if os == Os::Windows {
        "LOCALAPPDATA"
    } else {
        "HOME"
    }
}

/// The profile of this process's user, as this process sees it.
fn own_profile() -> Option<String> {
    std::env::var_os(profile_var(Os::THIS))
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string_lossy().into_owned())
}

/// Why the program run as administrator must change nothing: the user at
/// the window has the profile `given`, and this one has `own`, so an
/// administrator who is another user approved it. It would change that
/// user's folders and registry.
fn refusal(given: Option<&str>, own: Option<&str>, os: Os) -> Option<String> {
    let given = given?;
    let same = match own {
        Some(own) if os == Os::Windows => own.to_lowercase() == given.to_lowercase(),
        Some(own) => own == given,
        None => false,
    };
    (!same).then(|| {
        format!(
            "nothing was changed: this runs as another user ({} {}) than the one \
             who asked ({given}). Approve it as that user, or sign in as this one \
             and run it there",
            profile_var(os),
            own.unwrap_or("not set")
        )
    })
}

/// `--install`, `--uninstall` and `--uninstall --purge`: prints each step
/// and exits with 0 when all went well, 1 otherwise. Run for the setup
/// window as administrator (`handoff`), it leaves the window and the relay
/// that opened it running, as the window does, and changes nothing when it
/// runs as another user than the one at the window.
pub fn cli(action: Action, handoff: &Handoff) -> ExitCode {
    if let Some(why) = refusal(
        handoff.profile.as_deref(),
        own_profile().as_deref(),
        Os::THIS,
    ) {
        eprintln!("{why}");
        return ExitCode::FAILURE;
    }
    let Some(layout) = Layout::current() else {
        eprintln!("no home folder: HOME (on Windows LOCALAPPDATA and APPDATA) is not set");
        return ExitCode::FAILURE;
    };
    let blocked = unwritable(&layout, action);
    if !blocked.is_empty() {
        let dirs: Vec<String> = blocked.iter().map(|d| d.display().to_string()).collect();
        eprintln!(
            "cannot write in {}: run {} as administrator",
            dirs.join(", "),
            action.args().join(" ")
        );
        return ExitCode::FAILURE;
    }
    let out = run_keeping(&layout, action, &handoff.keep());
    for d in &out.done {
        println!("{}", d.text(Lang::En));
    }
    match out.error {
        Some(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
        None => ExitCode::SUCCESS,
    }
}

/// What running an action as administrator gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Elevated {
    /// The exit code; none when it was killed by a signal.
    pub code: Option<i32>,
    /// What it printed, where that can be had (not on Windows).
    pub output: String,
}

/// Runs this program with `action`'s options as administrator, after the
/// system asked for the password, and waits for it. It gets the hidden
/// options of `Handoff`: this window, the relay that opened it and this
/// user's profile.
pub fn elevate(action: Action) -> Result<Elevated, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this program: {e}"))?;
    let handoff = Handoff {
        window: Some(std::process::id()),
        relay: crate::setup_ui::relay_pid(),
        profile: own_profile(),
    };
    let mut args: Vec<String> = action.args().into_iter().map(String::from).collect();
    args.extend(handoff.args());
    sys::elevate(&exe, &args)
}

/// `arg` quoted for a Windows command line, the way programs split one.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '"']) {
        return arg.to_string();
    }
    let mut out = String::from('"');
    let mut slashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            slashes += 1;
            continue;
        }
        let n = if c == '"' { slashes * 2 + 1 } else { slashes };
        out.extend(std::iter::repeat_n('\\', n));
        out.push(c);
        slashes = 0;
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

/// The variables that place the folders, passed on to the program run as
/// administrator, whose own environment would put them elsewhere.
#[cfg(unix)]
fn placing_vars() -> Vec<(&'static str, OsString)> {
    ["HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"]
        .into_iter()
        .filter_map(|k| {
            std::env::var_os(k)
                .filter(|v| !v.is_empty())
                .map(|v| (k, v))
        })
        .collect()
}

/// `s` quoted for sh.
#[cfg(unix)]
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The command `osascript` runs as administrator on macOS.
#[cfg(unix)]
pub fn admin_script(exe: &Path, args: &[&str], vars: &[(&str, OsString)]) -> String {
    let mut words = vec!["env".to_string()];
    for (k, v) in vars {
        words.push(sh_quote(&format!("{k}={}", v.to_string_lossy())));
    }
    words.push(sh_quote(&exe.display().to_string()));
    words.extend(args.iter().map(|a| sh_quote(a)));
    let command = format!("{} 2>&1", words.join(" "));
    let escaped = command.replace('\\', "\\\\").replace('"', "\\\"");
    format!("do shell script \"{escaped}\" with administrator privileges")
}

#[cfg(all(unix, not(target_os = "macos")))]
mod sys {
    use std::ffi::OsString;
    use std::path::Path;
    use std::process::Command;

    use super::{Elevated, SERVICE, Shortcut, unix};

    pub use unix::owner_for_root;

    /// The parent of process `pid`, from /proc.
    pub(super) fn parent_of(pid: u32) -> Option<u32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, rest) = stat.rsplit_once(')')?;
        rest.split_whitespace().nth(1)?.parse().ok()
    }

    /// Processes whose program is `program`, read from /proc. Processes of
    /// other users cannot be read and are left out, as is the systemd user
    /// service, which is not to be stopped.
    fn running(program: &Path, keep: &[u32]) -> Vec<u32> {
        let target = std::fs::canonicalize(program).unwrap_or_else(|_| program.to_path_buf());
        let spared = super::spared(keep, parent_of);
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if spared.contains(&pid) || !runs(pid, &target) {
                continue;
            }
            let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
            if cgroup.contains(&format!("/{SERVICE}")) {
                continue;
            }
            out.push(pid);
        }
        out
    }

    /// True when process `pid` runs `target` (also after the file was
    /// replaced or deleted).
    fn runs(pid: u32, target: &Path) -> bool {
        let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) else {
            return false;
        };
        let exe = exe.to_string_lossy();
        let exe = exe.strip_suffix(" (deleted)").unwrap_or(&exe);
        Path::new(exe) == target
    }

    pub fn stop(program: &Path, keep: &[u32]) -> Vec<u32> {
        let target = std::fs::canonicalize(program).unwrap_or_else(|_| program.to_path_buf());
        unix::stop(running(program, keep), |pid| runs(pid, &target))
    }

    /// The options that reach the systemd user manager of `owner`, the
    /// owner of the home folder when this runs as root (pkexec): plain
    /// `--user` would reach root's own.
    pub(super) fn user_scope(owner: Option<(u32, u32)>) -> Vec<String> {
        let mut out = vec!["--user".to_string()];
        if let Some((uid, _)) = owner {
            out.push(format!("--machine={uid}@"));
        }
        out
    }

    fn systemctl(args: &[&str]) -> bool {
        Command::new("systemctl")
            .args(user_scope(owner_for_root()))
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    pub fn service_active() -> bool {
        systemctl(&["is-active", "--quiet", "synergy-middle"])
    }

    pub fn service_reload() {
        systemctl(&["daemon-reload"]);
    }

    pub fn service_stop() -> Option<u32> {
        if !service_active() {
            return None;
        }
        let pid = Command::new("systemctl")
            .args(user_scope(owner_for_root()))
            .args(["show", "--property=MainPID", "--value", "synergy-middle"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .parse::<u32>()
                    .ok()
            })
            .filter(|&p| p != 0);
        if !systemctl(&["stop", "synergy-middle"]) {
            return None;
        }
        pid
    }

    pub fn set_run_value(_: &Path) -> Result<(), String> {
        Err("no registry here".into())
    }

    pub fn remove_run_value() -> Result<bool, String> {
        Ok(false)
    }

    pub fn shortcut(_: &Shortcut) -> Result<(), String> {
        Err("no Start menu here".into())
    }

    pub fn delete_at_reboot(_: &Path) -> bool {
        false
    }

    pub fn agent_unload() -> bool {
        false
    }

    pub fn agent_load(_: &Path) -> Result<(), String> {
        Err("no launchd here".into())
    }

    pub fn unquarantine(_: &Path) {}

    /// pkexec, with the folders of this user: pkexec clears the environment.
    pub fn elevate(exe: &Path, args: &[String]) -> Result<Elevated, String> {
        let mut cmd = Command::new("pkexec");
        cmd.arg("env");
        for (k, v) in super::placing_vars() {
            let mut pair = OsString::from(format!("{k}="));
            pair.push(v);
            cmd.arg(pair);
        }
        let out = cmd
            .arg(exe)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| format!("cannot run pkexec: {e}"))?;
        Ok(Elevated {
            code: out.status.code(),
            output: format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        })
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use std::ffi::c_void;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use super::{AGENT_LABEL, Elevated, Shortcut, unix};

    pub use unix::owner_for_root;

    unsafe extern "C" {
        fn proc_listallpids(buffer: *mut c_void, buffersize: i32) -> i32;
        fn proc_pidpath(pid: i32, buffer: *mut c_void, buffersize: u32) -> i32;
        fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut c_void, size: i32) -> i32;
    }

    /// PROC_PIDTBSDINFO: `proc_pidinfo` gives a struct proc_bsdinfo, of
    /// `BSDINFO_SIZE` bytes, with the parent's id at `BSDINFO_PPID`.
    const PROC_PIDTBSDINFO: i32 = 3;
    const BSDINFO_SIZE: usize = 136;
    const BSDINFO_PPID: usize = 16;

    /// PROC_PIDPATHINFO_MAXSIZE.
    const PATH_MAX: usize = 4096;

    fn path_of(pid: u32) -> Option<std::path::PathBuf> {
        let mut buf = vec![0u8; PATH_MAX];
        // SAFETY: the buffer holds PATH_MAX bytes.
        let n = unsafe { proc_pidpath(pid as i32, buf.as_mut_ptr().cast(), PATH_MAX as u32) };
        if n <= 0 {
            return None;
        }
        buf.truncate(n as usize);
        use std::os::unix::ffi::OsStringExt;
        Some(std::ffi::OsString::from_vec(buf).into())
    }

    fn parent_of(pid: u32) -> Option<u32> {
        let mut buf = [0u32; BSDINFO_SIZE / 4];
        // SAFETY: the buffer holds BSDINFO_SIZE bytes.
        let n = unsafe {
            proc_pidinfo(
                pid as i32,
                PROC_PIDTBSDINFO,
                0,
                buf.as_mut_ptr().cast(),
                BSDINFO_SIZE as i32,
            )
        };
        (n == BSDINFO_SIZE as i32).then_some(buf[BSDINFO_PPID / 4])
    }

    fn all_pids() -> Vec<u32> {
        // SAFETY: with no buffer it gives the number of processes.
        let n = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
        if n <= 0 {
            return Vec::new();
        }
        let mut pids = vec![0i32; n as usize + 64];
        let bytes = (pids.len() * std::mem::size_of::<i32>()) as i32;
        // SAFETY: the buffer holds `bytes` bytes.
        let got = unsafe { proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        if got <= 0 {
            return Vec::new();
        }
        pids.truncate((got as usize).min(pids.len()));
        pids.into_iter()
            .filter(|&p| p > 0)
            .map(|p| p as u32)
            .collect()
    }

    pub fn stop(program: &Path, keep: &[u32]) -> Vec<u32> {
        let target = std::fs::canonicalize(program).unwrap_or_else(|_| program.to_path_buf());
        let spared = super::spared(keep, parent_of);
        let runs = |pid: u32| path_of(pid).is_some_and(|p| p == target);
        let found = all_pids()
            .into_iter()
            .filter(|&p| !spared.contains(&p) && runs(p))
            .collect();
        unix::stop(found, runs)
    }

    pub fn service_active() -> bool {
        false
    }

    pub fn service_reload() {}

    pub fn service_stop() -> Option<u32> {
        None
    }

    pub fn set_run_value(_: &Path) -> Result<(), String> {
        Err("no registry here".into())
    }

    pub fn remove_run_value() -> Result<bool, String> {
        Ok(false)
    }

    pub fn shortcut(_: &Shortcut) -> Result<(), String> {
        Err("no Start menu here".into())
    }

    pub fn delete_at_reboot(_: &Path) -> bool {
        false
    }

    /// `gui/<uid>` of the user who owns the home folder.
    fn domain() -> String {
        format!("gui/{}", unix::target_uid())
    }

    fn launchctl(args: &[&str]) -> Result<(), String> {
        let out = Command::new("launchctl")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run launchctl: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(format!("launchctl {} failed: {err}", args[0]))
    }

    pub fn agent_unload() -> bool {
        let job = format!("{}/{AGENT_LABEL}", domain());
        if launchctl(&["print", &job]).is_err() {
            return false;
        }
        let _ = launchctl(&["bootout", &job]);
        true
    }

    pub fn agent_load(plist: &Path) -> Result<(), String> {
        launchctl(&["bootstrap", &domain(), &plist.display().to_string()])
    }

    pub fn unquarantine(app: &Path) {
        let _ = Command::new("xattr")
            .args(["-dr", "com.apple.quarantine"])
            .arg(app)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    /// osascript's administrator prompt.
    pub fn elevate(exe: &Path, args: &[String]) -> Result<Elevated, String> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        let script = super::admin_script(exe, &words, &super::placing_vars());
        let out = Command::new("osascript")
            .arg("-e")
            .arg(script)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run osascript: {e}"))?;
        Ok(Elevated {
            code: out.status.code(),
            output: format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        })
    }
}

/// What Linux and macOS share: signals and the owner of files written as
/// root.
#[cfg(unix)]
mod unix {
    use std::os::unix::fs::MetadataExt;
    use std::time::{Duration, Instant};

    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
        fn geteuid() -> u32;
        #[cfg(target_os = "macos")]
        fn getuid() -> u32;
    }

    const SIGTERM: i32 = 15;
    const SIGKILL: i32 = 9;
    /// How long stopped processes get to end before they are killed.
    const STOP_WAIT: Duration = Duration::from_secs(3);
    const STOP_STEP: Duration = Duration::from_millis(50);

    /// Asks `pids` to end, waits for those `alive` still finds, then kills
    /// the rest. Gives the ones that could be signalled.
    pub fn stop(pids: Vec<u32>, alive: impl Fn(u32) -> bool) -> Vec<u32> {
        // SAFETY: plain system calls on process ids.
        let sent: Vec<u32> = pids
            .into_iter()
            .filter(|&p| unsafe { kill(p as i32, SIGTERM) } == 0)
            .collect();
        let end = Instant::now() + STOP_WAIT;
        while sent.iter().any(|&p| alive(p)) && Instant::now() < end {
            std::thread::sleep(STOP_STEP);
        }
        for &p in &sent {
            if alive(p) {
                // SAFETY: as above.
                unsafe { kill(p as i32, SIGKILL) };
            }
        }
        sent
    }

    /// The user the files are for: the owner of the home folder when this
    /// runs as root, else this user.
    #[cfg(target_os = "macos")]
    pub fn target_uid() -> u32 {
        // SAFETY: plain system calls.
        let (euid, uid) = unsafe { (geteuid(), getuid()) };
        if euid != 0 {
            return uid;
        }
        std::env::var_os("HOME")
            .and_then(|h| std::fs::metadata(h).ok())
            .map_or(uid, |m| m.uid())
    }

    /// The owner of the home folder when this runs as root for another
    /// user, so the files written are theirs.
    pub fn owner_for_root() -> Option<(u32, u32)> {
        // SAFETY: plain system call.
        if unsafe { geteuid() } != 0 {
            return None;
        }
        let home = std::env::var_os("HOME")?;
        let m = std::fs::metadata(home).ok()?;
        (m.uid() != 0).then_some((m.uid(), m.gid()))
    }
}

#[cfg(windows)]
mod sys {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_FILE_NOT_FOUND, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, OpenProcess, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    use super::{Elevated, RUN_KEY, RUN_VALUE, Shortcut};

    /// Keeps a console window from flashing up for a command started by
    /// the window.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// How long a stopped process gets to end.
    const STOP_WAIT_MS: u32 = 3000;

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn wide_str(s: &str) -> Vec<u16> {
        wide(std::ffi::OsStr::new(s))
    }

    pub fn owner_for_root() -> Option<(u32, u32)> {
        None
    }

    /// The program of process `pid`, if it may be read.
    fn image_of(handle: HANDLE) -> Option<String> {
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        // SAFETY: `len` is the buffer's size in characters.
        let ok = unsafe {
            QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len)
        };
        (ok != 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }

    /// The processes running now: their ids, their parents' ids and their
    /// file names in lower case.
    fn processes() -> Vec<(u32, u32, String)> {
        let mut out = Vec::new();
        // SAFETY: a snapshot of the process list, closed below.
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        // SAFETY: `entry` has its size set.
        let mut more = unsafe { Process32FirstW(snap, &mut entry) } != 0;
        while more {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let exe = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
            out.push((entry.th32ProcessID, entry.th32ParentProcessID, exe));
            // SAFETY: as above.
            more = unsafe { Process32NextW(snap, &mut entry) } != 0;
        }
        // SAFETY: opened above.
        unsafe { CloseHandle(snap) };
        out
    }

    /// The parent of process `pid` among `procs`.
    fn parent_in(procs: &[(u32, u32, String)], pid: u32) -> Option<u32> {
        procs.iter().find(|p| p.0 == pid).map(|p| p.1)
    }

    /// Ends the processes running `program` that this user may end.
    pub fn stop(program: &Path, keep: &[u32]) -> Vec<u32> {
        let target = program.display().to_string().to_lowercase();
        let name = program
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let procs = processes();
        let spared = super::spared(keep, |pid| parent_in(&procs, pid));
        let mut stopped = Vec::new();
        for (pid, _, exe) in &procs {
            if *exe != name || spared.contains(pid) {
                continue;
            }
            // SAFETY: the handle is closed below.
            let h = unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
                    0,
                    *pid,
                )
            };
            if h.is_null() {
                continue;
            }
            if image_of(h).is_some_and(|p| p.to_lowercase() == target)
                // SAFETY: an open process handle.
                && unsafe { TerminateProcess(h, 1) } != 0
            {
                // SAFETY: as above.
                unsafe { WaitForSingleObject(h, STOP_WAIT_MS) };
                stopped.push(*pid);
            }
            // SAFETY: opened above.
            unsafe { CloseHandle(h) };
        }
        stopped
    }

    pub fn service_active() -> bool {
        false
    }

    pub fn service_reload() {}

    pub fn service_stop() -> Option<u32> {
        None
    }

    pub fn set_run_value(program: &Path) -> Result<(), String> {
        let key_name = wide_str(RUN_KEY);
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: `key` receives an open key, closed below.
        let r = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                key_name.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                std::ptr::null(),
                &mut key,
                std::ptr::null_mut(),
            )
        };
        if r != 0 {
            return Err(format!(
                "cannot open HKCU\\{RUN_KEY}: {}",
                std::io::Error::from_raw_os_error(r as i32)
            ));
        }
        let value = wide_str(&format!("\"{}\"", program.display()));
        let name = wide_str(RUN_VALUE);
        // SAFETY: `value` is a NUL terminated UTF-16 string of the size given.
        let r = unsafe {
            RegSetValueExW(
                key,
                name.as_ptr(),
                0,
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            )
        };
        // SAFETY: opened above.
        unsafe { RegCloseKey(key) };
        if r != 0 {
            return Err(format!(
                "cannot set HKCU\\{RUN_KEY}\\{RUN_VALUE}: {}",
                std::io::Error::from_raw_os_error(r as i32)
            ));
        }
        Ok(())
    }

    pub fn remove_run_value() -> Result<bool, String> {
        let key_name = wide_str(RUN_KEY);
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: `key` receives an open key, closed below.
        let r = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                key_name.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut key,
            )
        };
        if r == ERROR_FILE_NOT_FOUND {
            return Ok(false);
        }
        if r != 0 {
            return Err(format!(
                "cannot open HKCU\\{RUN_KEY}: {}",
                std::io::Error::from_raw_os_error(r as i32)
            ));
        }
        let name = wide_str(RUN_VALUE);
        // SAFETY: an open key and a NUL terminated name.
        let r = unsafe { RegDeleteValueW(key, name.as_ptr()) };
        // SAFETY: opened above.
        unsafe { RegCloseKey(key) };
        match r {
            0 => Ok(true),
            ERROR_FILE_NOT_FOUND => Ok(false),
            e => Err(format!(
                "cannot remove HKCU\\{RUN_KEY}\\{RUN_VALUE}: {}",
                std::io::Error::from_raw_os_error(e as i32)
            )),
        }
    }

    /// Writes the shortcut through WScript.Shell, as install.ps1 does. The
    /// paths go in through the environment, so no quoting is needed.
    pub fn shortcut(s: &Shortcut) -> Result<(), String> {
        let script = "$l = (New-Object -ComObject WScript.Shell).CreateShortcut($env:SM_LINK); \
             $l.TargetPath = $env:SM_PROGRAM; \
             $l.WorkingDirectory = $env:SM_DIR; $l.IconLocation = $env:SM_ICON + ',0'; \
             $l.Description = 'Use Synergy with your high-end, high polling rate mouse'; \
             $l.Save()";
        let dir = s.program.parent().unwrap_or(Path::new(""));
        let powershell = super::windows_program(r"WindowsPowerShell\v1.0\powershell.exe");
        let out = Command::new(powershell)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                script,
            ])
            .env("SM_LINK", &s.link)
            .env("SM_PROGRAM", &s.program)
            .env("SM_DIR", dir)
            .env("SM_ICON", &s.icon)
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("cannot run powershell: {e}"))?;
        if out.status.success() && s.link.exists() {
            return Ok(());
        }
        Err(format!(
            "cannot write {}: {}",
            s.link.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }

    pub fn delete_at_reboot(path: &Path) -> bool {
        let p = wide(path.as_os_str());
        // SAFETY: a NUL terminated path; no new name deletes it.
        unsafe { MoveFileExW(p.as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) != 0 }
    }

    pub fn agent_unload() -> bool {
        false
    }

    pub fn agent_load(_: &Path) -> Result<(), String> {
        Err("no launchd here".into())
    }

    pub fn unquarantine(_: &Path) {}

    /// The "runas" verb: Windows asks for consent or an administrator's
    /// password. The output of the program run so cannot be had.
    pub fn elevate(exe: &Path, args: &[String]) -> Result<Elevated, String> {
        let verb = wide_str("runas");
        let file = wide(exe.as_os_str());
        let words: Vec<String> = args.iter().map(|a| super::windows_arg(a)).collect();
        let params = wide_str(&words.join(" "));
        let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = params.as_ptr();
        info.nShow = SW_HIDE;
        // SAFETY: the strings live until the call returns.
        if unsafe { ShellExecuteExW(&mut info) } == 0 {
            return Err(format!(
                "cannot run as administrator: {}",
                std::io::Error::last_os_error()
            ));
        }
        if info.hProcess.is_null() {
            return Err("cannot run as administrator: no process".into());
        }
        let mut code = 1u32;
        // SAFETY: the process handle is closed below.
        unsafe {
            if WaitForSingleObject(info.hProcess, INFINITE) == WAIT_OBJECT_0 {
                GetExitCodeProcess(info.hProcess, &mut code);
            }
            CloseHandle(info.hProcess);
        }
        Ok(Elevated {
            code: Some(code as i32),
            output: String::new(),
        })
    }
}

#[cfg(not(any(unix, windows)))]
mod sys {
    use std::path::Path;

    use super::{Elevated, Shortcut};

    pub fn owner_for_root() -> Option<(u32, u32)> {
        None
    }
    pub fn stop(_: &Path, _: &[u32]) -> Vec<u32> {
        Vec::new()
    }
    pub fn service_active() -> bool {
        false
    }
    pub fn service_reload() {}
    pub fn service_stop() -> Option<u32> {
        None
    }
    pub fn set_run_value(_: &Path) -> Result<(), String> {
        Err("not supported here".into())
    }
    pub fn remove_run_value() -> Result<bool, String> {
        Ok(false)
    }
    pub fn shortcut(_: &Shortcut) -> Result<(), String> {
        Err("not supported here".into())
    }
    pub fn delete_at_reboot(_: &Path) -> bool {
        false
    }
    pub fn agent_unload() -> bool {
        false
    }
    pub fn agent_load(_: &Path) -> Result<(), String> {
        Err("not supported here".into())
    }
    pub fn unquarantine(_: &Path) {}
    pub fn elevate(_: &Path, _: &[String]) -> Result<Elevated, String> {
        Err("not supported here".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "synergy-middle-setup-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| OsString::from(v))
        }
    }

    fn linux(home: &Path) -> Layout {
        let home = home.as_os_str().to_owned();
        Layout::of(Os::Linux, move |k| (k == "HOME").then(|| home.clone())).unwrap()
    }

    fn s(p: &Option<PathBuf>) -> String {
        p.as_ref().unwrap().display().to_string()
    }

    /// A system where nothing runs and every call works.
    fn quiet() -> System {
        System {
            stop: |_, _| Vec::new(),
            service_active: || false,
            service_reload: || {},
            service_stop: || None,
            set_run_value: |_| Ok(()),
            remove_run_value: || Ok(true),
            shortcut: |s| std::fs::write(&s.link, "lnk").map_err(|e| e.to_string()),
            delete_at_reboot: |_| true,
            agent_unload: || false,
            agent_load: |_| Ok(()),
            unquarantine: |_| {},
            relay_running: || false,
        }
    }

    fn fake_program(dir: &Path, text: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join("synergy-middle");
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn the_linux_layout_is_the_one_of_install_sh() {
        let l = Layout::of(Os::Linux, env_of(&[("HOME", "/home/u")])).unwrap();
        assert_eq!(
            l.program,
            PathBuf::from("/home/u/.local/bin/synergy-middle")
        );
        assert_eq!(l.installed_item(), l.program);
        assert_eq!(
            s(&l.login),
            "/home/u/.config/autostart/synergy-middle.desktop"
        );
        assert_eq!(
            s(&l.menu),
            "/home/u/.local/share/applications/synergy-middle.desktop"
        );
        assert_eq!(
            s(&l.icon),
            "/home/u/.local/share/icons/hicolor/scalable/apps/synergy-middle.svg"
        );
        assert_eq!(
            l.config,
            PathBuf::from("/home/u/.config/synergy-middle/config.yaml")
        );
        assert_eq!(
            s(&l.service),
            "/home/u/.config/systemd/user/synergy-middle.service"
        );
        assert_eq!(
            l.state,
            [PathBuf::from("/home/u/.local/state/synergy-middle")]
        );

        let x = Layout::of(
            Os::Linux,
            env_of(&[
                ("HOME", "/home/u"),
                ("XDG_CONFIG_HOME", "/c"),
                ("XDG_DATA_HOME", "/d"),
                ("XDG_STATE_HOME", "/s"),
            ]),
        )
        .unwrap();
        assert_eq!(x.program, l.program, "~/.local/bin, as install.sh");
        assert_eq!(s(&x.login), "/c/autostart/synergy-middle.desktop");
        assert_eq!(s(&x.menu), "/d/applications/synergy-middle.desktop");
        assert_eq!(x.config, PathBuf::from("/c/synergy-middle/config.yaml"));
        assert_eq!(x.state, [PathBuf::from("/s/synergy-middle")]);

        let empty = Layout::of(
            Os::Linux,
            env_of(&[("HOME", "/home/u"), ("XDG_CONFIG_HOME", "")]),
        )
        .unwrap();
        assert_eq!(empty, l, "an empty variable counts as unset");
        assert_eq!(Layout::of(Os::Linux, env_of(&[])), None);
    }

    #[test]
    fn the_windows_layout_is_the_one_of_install_ps1() {
        let l = Layout::of(
            Os::Windows,
            env_of(&[
                ("LOCALAPPDATA", r"C:\Users\u\AppData\Local"),
                ("APPDATA", r"C:\Users\u\AppData\Roaming"),
                ("TEMP", r"C:\Users\u\AppData\Local\Temp"),
            ]),
        )
        .unwrap();
        let shown = |p: &Path| p.display().to_string();
        assert_eq!(
            shown(&l.program),
            r"C:\Users\u\AppData\Local\Programs\synergy-middle\synergy-middle.exe"
        );
        assert_eq!(
            s(&l.icon),
            r"C:\Users\u\AppData\Local\Programs\synergy-middle\synergy-middle.ico"
        );
        assert_eq!(
            s(&l.menu),
            r"C:\Users\u\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\synergy-middle.lnk"
        );
        assert_eq!(
            shown(&l.config),
            r"C:\Users\u\AppData\Roaming\synergy-middle\config.yaml"
        );
        assert_eq!(l.login, None, "the registry instead");
        assert_eq!(l.service, None);
        assert_eq!(
            l.state,
            [PathBuf::from(r"C:\Users\u\AppData\Local\synergy-middle")]
        );
        assert_eq!(s(&l.temp), r"C:\Users\u\AppData\Local\Temp");
        let plan = plan(&l, Action::Install);
        assert!(plan.contains(&Row {
            what: Key::SetupLogin,
            target: RUN_SHOWN.into()
        }));
        assert_eq!(
            RUN_SHOWN,
            format!("HKCU\\{RUN_KEY}\\{RUN_VALUE}"),
            "what is shown is what is set"
        );
        let no_temp = Layout::of(
            Os::Windows,
            env_of(&[("LOCALAPPDATA", r"C:\L"), ("APPDATA", r"C:\R")]),
        )
        .unwrap();
        assert_eq!(s(&no_temp.temp), r"C:\L\Temp");
        assert_eq!(
            Layout::of(Os::Windows, env_of(&[("LOCALAPPDATA", r"C:\L")])),
            None
        );
    }

    #[test]
    fn windows_programs_are_started_by_their_full_path() {
        assert_eq!(
            windows_program_in(Some(r"D:\Win".into()), "rundll32.exe"),
            PathBuf::from(r"D:\Win\System32\rundll32.exe")
        );
        assert_eq!(
            windows_program_in(None, r"WindowsPowerShell\v1.0\powershell.exe"),
            PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe")
        );
        assert_eq!(
            windows_program_in(Some("".into()), "rundll32.exe"),
            PathBuf::from(r"C:\Windows\System32\rundll32.exe")
        );
    }

    #[test]
    fn the_macos_layout_is_the_one_of_install_mac_sh() {
        let l = Layout::of(Os::Macos, env_of(&[("HOME", "/Users/u")])).unwrap();
        assert_eq!(s(&l.app), "/Users/u/Applications/synergy-middle.app");
        assert_eq!(
            l.installed_item(),
            Path::new("/Users/u/Applications/synergy-middle.app")
        );
        assert_eq!(
            l.program,
            PathBuf::from("/Users/u/Applications/synergy-middle.app/Contents/MacOS/synergy-middle")
        );
        assert_eq!(
            s(&l.login),
            "/Users/u/Library/LaunchAgents/io.github.jollaman999.synergy-middle.plist"
        );
        assert_eq!(
            l.config,
            PathBuf::from("/Users/u/Library/Application Support/synergy-middle/config.yaml")
        );
        assert_eq!(
            l.state,
            [
                PathBuf::from("/Users/u/Library/Application Support/synergy-middle"),
                PathBuf::from("/Users/u/Library/Logs/synergy-middle"),
            ]
        );
        assert_eq!((l.menu, l.icon, l.service), (None, None, None));
        let x = Layout::of(
            Os::Macos,
            env_of(&[
                ("HOME", "/Users/u"),
                ("XDG_CONFIG_HOME", "/c"),
                ("XDG_STATE_HOME", "/s"),
            ]),
        )
        .unwrap();
        assert_eq!(x.config, PathBuf::from("/c/synergy-middle/config.yaml"));
        assert_eq!(x.state, [PathBuf::from("/s/synergy-middle")], "logs too");
    }

    #[test]
    fn the_layout_of_this_system_matches_the_programs_own_paths() {
        let Some(l) = Layout::current() else {
            return;
        };
        assert_eq!(Some(l.config.clone()), crate::config::default_path());
        let state = crate::trace::default_dir().unwrap();
        assert_eq!(l.state[0], state);
        let log = crate::log_file::path().unwrap();
        assert!(
            l.state.iter().any(|d| log.parent() == Some(d.as_path())),
            "{log:?} not in {:?}",
            l.state
        );
    }

    #[test]
    fn windows_and_macos_configs_turn_the_clipboard_off() {
        assert_eq!(config_text(Os::Linux), EXAMPLE_CONFIG);
        assert!(EXAMPLE_CONFIG.contains("\nclipboard: true\n"));
        for os in [Os::Windows, Os::Macos] {
            let text = config_text(os);
            assert!(text.contains("\nclipboard: false\n"), "{os:?}");
            assert!(!text.contains("\nclipboard: true"), "{os:?}");
            assert_eq!(text.lines().count(), EXAMPLE_CONFIG.lines().count());
            let raw = crate::config::parse(&text).unwrap();
            assert_eq!(raw.clipboard, Some(false));
        }
        assert_eq!(
            crate::config::parse(&config_text(Os::Linux))
                .unwrap()
                .clipboard,
            Some(true)
        );
    }

    #[test]
    fn desktop_entries_run_the_installed_program() {
        let menu = desktop_entry(MENU_ENTRY, Path::new("/home/u/.local/bin/synergy-middle"));
        assert!(
            menu.contains("\nExec=\"/home/u/.local/bin/synergy-middle\"\n"),
            "{menu}"
        );
        assert!(menu.contains("\nName=synergy-middle\n"));
        // The windows name themselves after the menu entry, so the desktop
        // shows them under it, with its icon.
        let class = format!("\nStartupWMClass={}\n", crate::settings_ui::APP_ID);
        assert!(menu.contains(&class), "{menu}");
        assert_eq!(
            format!("{}.desktop", crate::settings_ui::APP_ID),
            "synergy-middle.desktop"
        );
        let auto = desktop_entry(AUTOSTART_ENTRY, Path::new("/h/a b/synergy-middle"));
        assert!(
            auto.contains("\nExec=\"/h/a b/synergy-middle\"\n"),
            "{auto}"
        );
        assert!(auto.contains("X-GNOME-Autostart-enabled=true"));
        let odd = desktop_entry("Exec=synergy-middle\n", Path::new("/h/$x\"y/p"));
        assert_eq!(odd, "Exec=\"/h/\\$x\\\"y/p\"\n");
    }

    #[test]
    fn the_launch_agent_starts_the_installed_program() {
        let text = launch_agent(
            LAUNCH_AGENT,
            Path::new("/Users/u/Applications/synergy-middle.app/Contents/MacOS/synergy-middle"),
        );
        assert!(text.contains(
            "<string>/Users/u/Applications/synergy-middle.app/Contents/MacOS/synergy-middle</string>"
        ));
        assert!(!text.contains("@PROGRAM@"));
        assert!(text.contains(&format!("<string>{AGENT_LABEL}</string>")));
        assert_eq!(launch_agent("@PROGRAM@", Path::new("/a&b")), "/a&amp;b");
    }

    #[test]
    fn done_lines_read_like_the_install_scripts() {
        let p = PathBuf::from("/x/y");
        for (d, want) in [
            (Done::Installed(p.clone()), "installed /x/y"),
            (Done::Created(p.clone()), "created /x/y"),
            (Done::KeptExisting(p.clone()), "kept existing /x/y"),
            (Done::Kept(p.clone()), "kept /x/y"),
            (Done::Removed(p.clone()), "removed /x/y"),
            (Done::Stopped(42), "stopped synergy-middle (process 42)"),
            (
                Done::LoginOn(RUN_SHOWN.into()),
                r"starts at login (HKCU\Software\Microsoft\Windows\CurrentVersion\Run\synergy-middle)",
            ),
            (
                Done::MovedAside {
                    from: p.clone(),
                    to: PathBuf::from("/t/z"),
                    at_reboot: false,
                },
                "moved /x/y to /t/z; the next install or uninstall deletes it",
            ),
        ] {
            assert_eq!(d.text(Lang::En), want);
        }
        assert_eq!(Done::Removed(p).text(Lang::Ko), "지움: /x/y");
    }

    #[test]
    fn linux_install_then_uninstall_keeping_the_config() {
        let home = temp_home("linux");
        let l = linux(&home);
        let src = fake_program(&home.join("download"), "new program");
        assert!(!l.is_installed());
        assert!(unwritable(&l, Action::Install).is_empty());

        let out = install(&l, &src, &quiet());
        assert_eq!(out.error, None);
        assert_eq!(
            out.done,
            [
                Done::Installed(l.program.clone()),
                Done::Created(l.config.clone()),
                Done::Installed(l.icon.clone().unwrap()),
                Done::Installed(l.menu.clone().unwrap()),
                Done::Installed(l.login.clone().unwrap()),
            ]
        );
        assert!(l.is_installed());
        assert_eq!(std::fs::read_to_string(&l.program).unwrap(), "new program");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&l.program), 0o755);
            assert_eq!(mode(&l.config), 0o644);
            assert_eq!(mode(l.login.as_ref().unwrap()), 0o644);
        }
        assert_eq!(std::fs::read_to_string(&l.config).unwrap(), EXAMPLE_CONFIG);
        assert_eq!(std::fs::read(l.icon.as_ref().unwrap()).unwrap(), SVG_ICON);
        let exec = format!("Exec=\"{}\"", l.program.display());
        let menu = std::fs::read_to_string(l.menu.as_ref().unwrap()).unwrap();
        assert!(menu.contains(&format!("{exec}\n")), "{menu}");
        let auto = std::fs::read_to_string(l.login.as_ref().unwrap()).unwrap();
        assert!(auto.contains(&format!("{exec}\n")), "{auto}");
        let left: Vec<_> = std::fs::read_dir(l.program.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            left,
            [OsString::from("synergy-middle")],
            "no temporary files"
        );

        // Again, after the config was edited and with a newer program.
        std::fs::write(&l.config, "upstream: 192.0.2.1:24800\n").unwrap();
        std::fs::write(&src, "newer program").unwrap();
        let again = install(&l, &src, &quiet());
        assert_eq!(again.error, None);
        assert_eq!(again.done[1], Done::KeptExisting(l.config.clone()));
        assert_eq!(again.done.len(), 5);
        assert_eq!(
            std::fs::read_to_string(&l.program).unwrap(),
            "newer program"
        );
        assert_eq!(
            std::fs::read_to_string(&l.config).unwrap(),
            "upstream: 192.0.2.1:24800\n"
        );
        // From the installed program itself.
        let in_place = install(&l, &l.program, &quiet());
        assert_eq!(in_place.done[0], Done::InPlace(l.program.clone()));
        assert_eq!(
            std::fs::read_to_string(&l.program).unwrap(),
            "newer program"
        );

        let state = l.state[0].clone();
        std::fs::create_dir_all(state.join("update")).unwrap();
        std::fs::write(state.join("synergy-middle.log"), "log").unwrap();
        let rows = plan(&l, Action::Uninstall { purge: false });
        let whats: Vec<Key> = rows.iter().map(|r| r.what).collect();
        assert_eq!(
            whats,
            [
                Key::SetupProgram,
                Key::SetupLogin,
                Key::SetupMenu,
                Key::SetupIcon,
                Key::SetupState,
                Key::SetupConfig
            ]
        );

        let out = uninstall(&l, false, &[], &quiet());
        assert_eq!(out.error, None);
        assert_eq!(
            out.done,
            [
                Done::Removed(l.program.clone()),
                Done::Removed(l.login.clone().unwrap()),
                Done::Removed(l.menu.clone().unwrap()),
                Done::Removed(l.icon.clone().unwrap()),
                Done::StateRemoved(state.clone()),
                Done::Kept(l.config.clone()),
            ]
        );
        assert!(!l.is_installed());
        for p in [
            &l.program,
            l.login.as_ref().unwrap(),
            l.menu.as_ref().unwrap(),
        ] {
            assert!(!p.exists(), "{p:?}");
        }
        assert!(!state.exists());
        assert!(l.config.exists());
        let twice = uninstall(&l, false, &[], &quiet());
        assert_eq!(twice.done, [Done::Kept(l.config.clone())]);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn purge_deletes_the_config_file_too() {
        let home = temp_home("purge");
        let l = linux(&home);
        let src = fake_program(&home.join("download"), "p");
        assert!(install(&l, &src, &quiet()).ok());
        let out = uninstall(&l, true, &[], &quiet());
        assert_eq!(out.error, None);
        assert_eq!(out.done.last(), Some(&Done::Removed(l.config.clone())));
        assert!(!l.config.exists());
        assert!(!l.config.parent().unwrap().exists(), "its empty folder too");
        assert!(plan(&l, Action::Uninstall { purge: true }).is_empty());
        std::fs::remove_dir_all(&home).unwrap();
    }

    static RELOADS: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn a_systemd_unit_is_turned_off_and_removed_but_not_stopped() {
        let home = temp_home("unit");
        let l = linux(&home);
        let unit = l.service.clone().unwrap();
        let wants = unit.parent().unwrap().join(SERVICE_WANTED_BY);
        std::fs::create_dir_all(&wants).unwrap();
        std::fs::write(&unit, "[Service]\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&unit, wants.join(SERVICE)).unwrap();
        #[cfg(not(unix))]
        std::fs::write(wants.join(SERVICE), "").unwrap();
        let sys = System {
            service_active: || true,
            service_reload: || {
                RELOADS.fetch_add(1, Ordering::SeqCst);
            },
            ..quiet()
        };
        let src = fake_program(&home.join("download"), "p");
        let out = install(&l, &src, &sys);
        assert_eq!(out.error, None);
        assert_eq!(
            &out.done[5..],
            [
                Done::Removed(wants.join(SERVICE)),
                Done::Removed(unit.clone()),
                Done::ServiceRunning,
            ]
        );
        assert!(!unit.exists() && !wants.join(SERVICE).exists());
        assert_eq!(RELOADS.load(Ordering::SeqCst), 1);
        assert_eq!(
            Done::ServiceRunning.text(Lang::En),
            "the systemd user service still runs; it was not stopped. \
             Stop it with: systemctl --user stop synergy-middle"
        );

        std::fs::write(&unit, "[Service]\n").unwrap();
        assert!(
            plan(&l, Action::Uninstall { purge: false })
                .iter()
                .any(|r| r.what == Key::SetupService)
        );
        let out = uninstall(&l, false, &[], &sys);
        assert_eq!(out.error, None);
        assert!(out.done.contains(&Done::Removed(unit.clone())));
        assert!(out.done.contains(&Done::ServiceRunning));
        assert_eq!(RELOADS.load(Ordering::SeqCst), 2);
        std::fs::remove_dir_all(&home).unwrap();
    }

    static SERVICE_STOPS: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn uninstall_stops_the_systemd_service_before_removing_its_unit() {
        let home = temp_home("unit-stop");
        let l = linux(&home);
        let unit = l.service.clone().unwrap();
        let src = fake_program(&home.join("download"), "p");
        let sys = System {
            service_stop: || {
                SERVICE_STOPS.fetch_add(1, Ordering::SeqCst);
                Some(42)
            },
            ..quiet()
        };
        assert!(install(&l, &src, &sys).ok());
        assert_eq!(SERVICE_STOPS.load(Ordering::SeqCst), 0, "install leaves it");
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        std::fs::write(&unit, "[Service]\n").unwrap();
        let out = uninstall(&l, false, &[], &sys);
        assert_eq!(out.error, None);
        assert_eq!(SERVICE_STOPS.load(Ordering::SeqCst), 1);
        let at = |d: &Done| out.done.iter().position(|x| x == d);
        let stopped = at(&Done::Stopped(42)).expect("the service was stopped");
        let removed = at(&Done::Removed(unit.clone())).expect("the unit was removed");
        assert!(stopped < removed, "{:?}", out.done);
        assert!(!out.done.contains(&Done::ServiceRunning));

        let again = uninstall(&l, false, &[], &sys);
        assert_eq!(again.error, None);
        assert_eq!(SERVICE_STOPS.load(Ordering::SeqCst), 1, "no unit, no stop");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn uninstall_stops_the_running_copies_it_is_told_of() {
        let home = temp_home("stop");
        let l = linux(&home);
        let src = fake_program(&home.join("download"), "p");
        assert!(install(&l, &src, &quiet()).ok());
        let sys = System {
            stop: |_, keep| [7, 8].into_iter().filter(|p| !keep.contains(p)).collect(),
            ..quiet()
        };
        let out = uninstall(&l, false, &[8], &sys);
        assert_eq!(out.done[0], Done::Stopped(7));
        assert!(!out.done.contains(&Done::Stopped(8)));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn folders_that_cannot_be_written_are_named() {
        use std::os::unix::fs::PermissionsExt;
        let home = temp_home("readonly");
        let l = linux(&home);
        let bin = l.program.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(bin.join("probe"), "").is_ok() {
            // Root writes anywhere.
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::remove_dir_all(&home).unwrap();
            return;
        }
        assert_eq!(unwritable(&l, Action::Install), [bin.clone()]);
        assert!(
            unwritable(&l, Action::Uninstall { purge: false }).is_empty(),
            "nothing to remove there"
        );
        let src = fake_program(&home.join("download"), "p");
        let out = install(&l, &src, &quiet());
        assert!(out.error.unwrap().starts_with("cannot write in"));
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_program_in_use_moves_to_the_temporary_folder_or_beside_itself() {
        let home = temp_home("aside");
        let prog = fake_program(&home.join("bin"), "running");
        let temp = home.join("temp");
        std::fs::create_dir_all(&temp).unwrap();
        let name = format!("synergy-middle-removed-{}-0.exe", std::process::id());

        let to = move_aside(Os::Linux, &prog, Some(&temp), 0).unwrap();
        assert_eq!(to, temp.join(&name));
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "running");
        assert!(!prog.exists());

        // A temporary folder it cannot be renamed to, as one on another drive.
        std::fs::write(&prog, "running").unwrap();
        let other = home.join("no-such-drive");
        let to = move_aside(Os::Linux, &prog, Some(&other), 0).unwrap();
        assert_eq!(to, home.join("bin").join(&name));
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "running");
        assert!(!prog.exists());

        let gone = home.join("bin").join("gone");
        let e = move_aside(Os::Linux, &gone, Some(&temp), 1).unwrap_err();
        assert!(e.starts_with("moving it away failed too (to "), "{e}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn programs_moved_aside_before_are_deleted_later() {
        let home = temp_home("moved");
        let prog = fake_program(&home.join("bin"), "installed");
        let temp = home.join("temp");
        std::fs::create_dir_all(&temp).unwrap();
        let beside = home.join("bin").join("synergy-middle-removed-11-0.exe");
        let in_temp = temp.join("synergy-middle-removed-12-1.exe");
        let other = temp.join("other.exe");
        for p in [&beside, &in_temp, &other] {
            std::fs::write(p, "x").unwrap();
        }
        let l = Layout {
            program: prog.clone(),
            temp: Some(temp.clone()),
            ..linux(&home)
        };
        let mut done = Vec::new();
        remove_moved_aside(&l, &mut done);
        assert_eq!(
            done,
            [
                Done::Removed(beside.clone()),
                Done::Removed(in_temp.clone())
            ]
        );
        assert!(!beside.exists() && !in_temp.exists());
        assert!(other.exists() && prog.exists(), "nothing else");
        let mut again = Vec::new();
        remove_moved_aside(&l, &mut again);
        assert!(again.is_empty());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_program_that_cannot_go_leaves_what_starts_it() {
        use std::os::unix::fs::PermissionsExt;
        let home = temp_home("stuck");
        let l = linux(&home);
        let src = fake_program(&home.join("download"), "p");
        assert!(install(&l, &src, &quiet()).ok());
        let bin = l.program.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(bin.join("probe"), "").is_ok() {
            // Root writes anywhere.
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::remove_dir_all(&home).unwrap();
            return;
        }
        let out = uninstall(&l, false, &[], &quiet());
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(out.error.unwrap().starts_with("cannot remove"));
        assert!(l.program.exists());
        assert!(
            l.login.as_ref().unwrap().exists(),
            "it still starts at login"
        );
        assert!(l.menu.as_ref().unwrap().exists());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn macos_install_copies_the_app_and_loads_the_agent() {
        let home = temp_home("macos");
        let home_s = home.as_os_str().to_owned();
        let l = Layout::of(Os::Macos, move |k| (k == "HOME").then(|| home_s.clone())).unwrap();
        let src = home.join("download").join("synergy-middle.app");
        let contents = src.join("Contents");
        fake_program(&contents.join("MacOS"), "mac program");
        std::fs::create_dir_all(contents.join("Resources")).unwrap();
        std::fs::write(
            contents
                .join("Resources")
                .join(format!("{AGENT_LABEL}.plist")),
            "<string>@PROGRAM@</string> from the bundle",
        )
        .unwrap();
        std::fs::write(contents.join("Info.plist"), "info").unwrap();

        let out = install(&l, &src, &quiet());
        assert_eq!(out.error, None);
        let app = l.app.clone().unwrap();
        let agent = l.login.clone().unwrap();
        assert_eq!(
            out.done,
            [
                Done::Installed(app.clone()),
                Done::Created(l.config.clone()),
                Done::Installed(agent.clone()),
                Done::Launched,
            ]
        );
        assert_eq!(std::fs::read_to_string(&l.program).unwrap(), "mac program");
        assert_eq!(
            std::fs::read_to_string(&agent).unwrap(),
            format!("<string>{}</string> from the bundle", l.program.display())
        );
        assert!(
            std::fs::read_to_string(&l.config)
                .unwrap()
                .contains("\nclipboard: false\n")
        );
        assert_eq!(l.source_of(&l.program).unwrap(), app);

        let busy = System {
            relay_running: || true,
            ..quiet()
        };
        let again = install(&l, &src, &busy);
        assert_eq!(
            again.done.last(),
            Some(&Done::NotLaunched("synergy-middle is running".into()))
        );
        assert_eq!(again.done[1], Done::KeptExisting(l.config.clone()));
        let in_place = install(&l, &app, &quiet());
        assert_eq!(in_place.done[0], Done::InPlace(app.clone()));

        let support = l.state[0].clone();
        std::fs::write(support.join("status.json"), "{}").unwrap();
        std::fs::create_dir_all(&l.state[1]).unwrap();
        std::fs::write(l.state[1].join("synergy-middle.log"), "log").unwrap();
        let out = uninstall(&l, false, &[], &quiet());
        assert_eq!(out.error, None);
        assert_eq!(
            out.done,
            [
                Done::Removed(app.clone()),
                Done::Removed(agent.clone()),
                Done::StateRemoved(support.clone()),
                Done::StateRemoved(l.state[1].clone()),
                Done::Kept(l.config.clone()),
            ]
        );
        assert!(!app.exists() && !agent.exists() && !l.state[1].exists());
        let kept: Vec<_> = std::fs::read_dir(&support)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(kept, [OsString::from("config.yaml")], "only the config");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_bare_program_on_macos_cannot_install_itself() {
        let l = Layout::of(Os::Macos, env_of(&[("HOME", "/Users/u")])).unwrap();
        let e = l.source_of(Path::new("/tmp/synergy-middle")).unwrap_err();
        assert!(e.contains("does not run from synergy-middle.app"), "{e}");
        let lin = Layout::of(Os::Linux, env_of(&[("HOME", "/h")])).unwrap();
        assert_eq!(
            lin.source_of(Path::new("/tmp/x")).unwrap(),
            PathBuf::from("/tmp/x")
        );
    }

    #[test]
    fn the_state_folder_keeps_only_a_config_file_in_it() {
        let home = temp_home("state");
        let dir = home.join("synergy-middle");
        std::fs::create_dir_all(dir.join("update")).unwrap();
        std::fs::write(dir.join("config.yaml"), "x").unwrap();
        std::fs::write(dir.join("instance.lock"), "").unwrap();
        assert_eq!(
            remove_state(&dir, &dir.join("config.yaml")),
            Some(Done::StateRemoved(dir.clone()))
        );
        assert!(dir.join("config.yaml").exists() && !dir.join("update").exists());
        assert_eq!(
            remove_state(&dir, &home.join("elsewhere.yaml")),
            Some(Done::StateRemoved(dir.clone()))
        );
        assert!(!dir.exists());
        assert_eq!(remove_state(&dir, &home.join("x")), None);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_admin_script_quotes_every_word() {
        let script = admin_script(
            Path::new("/Users/u/A p's/synergy-middle"),
            &["--uninstall", "--purge"],
            &[("HOME", OsString::from("/Users/u"))],
        );
        assert_eq!(
            script,
            "do shell script \"env 'HOME=/Users/u' '/Users/u/A p'\\\\''s/synergy-middle' \
             '--uninstall' '--purge' 2>&1\" with administrator privileges"
        );
    }

    #[test]
    fn actions_give_their_options() {
        assert_eq!(Action::Install.args(), ["--install"]);
        assert_eq!(Action::Uninstall { purge: false }.args(), ["--uninstall"]);
        assert_eq!(
            Action::Uninstall { purge: true }.args(),
            ["--uninstall", "--purge"]
        );
    }

    #[test]
    fn the_window_hands_itself_the_relay_and_its_profile_over() {
        let h = Handoff {
            window: Some(12),
            relay: Some(34),
            profile: Some(r"C:\Users\a b\AppData\Local".into()),
        };
        assert_eq!(
            h.args(),
            [
                "--window-pid",
                "12",
                "--relay-pid",
                "34",
                "--for-profile",
                r"C:\Users\a b\AppData\Local"
            ]
        );
        assert_eq!(h.keep(), [12, 34]);
        assert!(Handoff::default().args().is_empty());
        assert_eq!(spared(&h.keep(), |_| None), [std::process::id(), 12, 34]);
    }

    #[test]
    fn the_processes_this_one_was_started_from_are_spared() {
        let tree = |pid: u32| match pid {
            10 => Some(5),
            5 => Some(3),
            3 => Some(1),
            1 => Some(0),
            _ => None,
        };
        assert_eq!(ancestors(10, tree), [5, 3, 1]);
        assert_eq!(ancestors(3, tree), [1]);
        assert_eq!(ancestors(1, tree), Vec::<u32>::new(), "0 is no process");
        assert_eq!(ancestors(99, tree), Vec::<u32>::new());
        let looped = |pid: u32| Some(if pid == 10 { 5 } else { 10 });
        assert_eq!(ancestors(10, looped), [5], "a reused id does not loop");
        let long = |pid: u32| Some(pid + 1);
        assert_eq!(ancestors(1, long).len(), MAX_ANCESTORS);

        let me = std::process::id();
        let parent = |pid: u32| (pid == me).then_some(7);
        assert_eq!(spared(&[8], parent), [7, me, 8]);
        assert_eq!(spared(&[], |_| None), [me]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_parent_of_a_process_is_read_from_proc() {
        use std::process::{Command, Stdio};
        let me = std::process::id();
        assert_eq!(
            sys::parent_of(me),
            Some(std::os::unix::process::parent_id())
        );
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read x"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        assert_eq!(sys::parent_of(child.id()), Some(me));
        assert!(spared(&[], sys::parent_of).contains(&std::os::unix::process::parent_id()));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn another_users_profile_is_refused() {
        let w = Os::Windows;
        assert_eq!(
            refusal(None, Some(r"C:\Users\b"), w),
            None,
            "not from a window"
        );
        assert_eq!(
            refusal(
                Some(r"C:\Users\a\AppData\Local"),
                Some(r"c:\users\A\AppData\Local"),
                w
            ),
            None
        );
        let e = refusal(
            Some(r"C:\Users\a\AppData\Local"),
            Some(r"C:\Users\admin\AppData\Local"),
            w,
        )
        .unwrap();
        assert!(e.starts_with("nothing was changed"), "{e}");
        assert!(
            e.contains(r"LOCALAPPDATA C:\Users\admin\AppData\Local"),
            "{e}"
        );
        assert!(refusal(Some("/home/a"), None, Os::Linux).is_some());
        assert!(refusal(Some("/home/a"), Some("/home/A"), Os::Linux).is_some());
        assert_eq!(refusal(Some("/home/a"), Some("/home/a"), Os::Linux), None);
    }

    #[test]
    fn arguments_are_quoted_for_a_windows_command_line() {
        assert_eq!(windows_arg("--uninstall"), "--uninstall");
        assert_eq!(
            windows_arg(r"C:\Users\a b\AppData\Local"),
            r#""C:\Users\a b\AppData\Local""#
        );
        assert_eq!(windows_arg(r"C:\a b\"), r#""C:\a b\\""#);
        assert_eq!(windows_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(windows_arg(r#"a b\"c"#), r#""a b\\\"c""#);
        assert_eq!(windows_arg(""), r#""""#);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn systemctl_as_root_reaches_the_manager_of_the_home_folders_owner() {
        assert_eq!(sys::user_scope(None), ["--user"]);
        assert_eq!(
            sys::user_scope(Some((1000, 1000))),
            ["--user", "--machine=1000@"]
        );
    }

    /// Starts copies of `sh` named as the installed program, waiting on
    /// their input, and lets `sys::stop` find and end them.
    #[cfg(target_os = "linux")]
    #[test]
    fn running_copies_of_the_installed_program_are_stopped() {
        use std::process::{Command, Stdio};
        let sh = PathBuf::from("/bin/sh");
        if !sh.exists() {
            return;
        }
        let home = temp_home("running");
        let l = linux(&home);
        std::fs::create_dir_all(l.program.parent().unwrap()).unwrap();
        std::fs::copy(&sh, &l.program).unwrap();
        let start = |p: &Path| {
            Command::new(p)
                .args(["-c", "read x"])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let mut kept = start(&l.program);
        let mut other = start(&l.program);
        let mut stray = start(&sh);
        std::thread::sleep(std::time::Duration::from_millis(200));
        let t0 = std::time::Instant::now();
        let stopped = sys::stop(&l.program, &[kept.id()]);
        assert_eq!(stopped, [other.id()]);
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(3),
            "SIGTERM ends it"
        );
        assert!(!other.wait().unwrap().success());
        assert_eq!(kept.try_wait().unwrap(), None, "the kept one runs on");
        assert_eq!(stray.try_wait().unwrap(), None, "another program runs on");
        for c in [&mut kept, &mut stray] {
            c.kill().unwrap();
            c.wait().unwrap();
        }
        std::fs::remove_dir_all(&home).unwrap();
    }
}
