//! Updates from the project's GitHub releases.
//!
//! The relay asks GitHub for the latest release `FIRST_CHECK_AFTER` after
//! it starts and every `CHECK_EVERY` after that (when `update` is
//! `notify`), and when the info window asks. A newer release is offered in
//! the tray menu and the info window; nothing is installed until it is
//! chosen there.
//!
//! Installing downloads the archive for this system and `SHA256SUMS` of the
//! release into `DOWNLOAD_DIR` in the state folder, checks the archive's
//! SHA-256 against its line in `SHA256SUMS`, takes the binary out of it and
//! puts it in place of the running one: on Linux and macOS (the program
//! inside the app bundle) through a file beside it
//! renamed over it, on Windows by moving the running file aside to
//! `synergy-middle.old.exe` (removed at the next start), as a running
//! program cannot be overwritten there. The relay then ends the way Quit
//! does and the new binary starts with the same arguments: on Linux and
//! macOS in the same process (exec), so systemd and the login session keep following
//! it; on Windows as a new process that waits for the old one's lock.
//! There is no signature check: the checksum guards against a broken
//! download, not against a release that is not the project's.
//!
//! The requests run on a thread of their own at ordinary priority; the
//! main loop only looks at what came back.

use std::fmt;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use yaml_rust2::{Yaml, YamlLoader};

/// The latest release of the project, as GitHub's API gives it.
pub const LATEST_URL: &str =
    "https://api.github.com/repos/jollaman999/synergy-middle/releases/latest";

/// Replaces `LATEST_URL`, for tests and debugging only: a local server can
/// then stand in for GitHub. With it set, plain `http://` is accepted for
/// the release and its files too; without it only `https://` is.
pub const URL_ENV: &str = "SYNERGY_MIDDLE_UPDATE_URL";

/// When the first automatic check runs after the relay starts.
pub const FIRST_CHECK_AFTER: Duration = Duration::from_secs(60);

/// How often the automatic check runs after the first.
pub const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// A failure the same as the one logged last is logged again only after
/// this long.
pub const SAME_FAILURE_EVERY: Duration = CHECK_EVERY;

/// The largest archive downloaded.
pub const MAX_BUNDLE: u64 = 64 << 20;

/// The largest release description and `SHA256SUMS` read.
const MAX_TEXT: u64 = 1 << 20;

/// The largest binary taken out of an archive.
const MAX_BINARY: u64 = 256 << 20;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest time for the release description or `SHA256SUMS`.
const TEXT_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest time for the archive.
const BUNDLE_TIMEOUT: Duration = Duration::from_secs(600);

/// The file in the state folder the info window writes to ask the relay to
/// check (`check`) or install (`install`). The relay removes it once read.
pub const REQUEST_FILE: &str = "update-request";

/// The folder in the state folder downloads go to.
pub const DOWNLOAD_DIR: &str = "update";

/// The checksum file every release carries.
pub const SUMS: &str = "SHA256SUMS";

/// Given to the binary started after an update: it waits up to
/// `AFTER_UPDATE_WAIT` for the old relay to let go of its lock.
pub const AFTER_UPDATE: &str = "--after-update";
pub const AFTER_UPDATE_WAIT: Duration = Duration::from_secs(15);

/// Where the binary is in the release archive for `os`
/// (`std::env::consts::OS`), below the one folder the archive may have:
/// the program itself, or on macOS the program inside its app bundle.
pub fn binary_path(os: &str) -> &'static [&'static str] {
    match os {
        "windows" => &["synergy-middle.exe"],
        "macos" => &["synergy-middle.app", "Contents", "MacOS", "synergy-middle"],
        _ => &["synergy-middle"],
    }
}

/// `binary_path` of this system.
pub fn this_binary_path() -> &'static [&'static str] {
    binary_path(std::env::consts::OS)
}

/// The `update` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Policy {
    /// Check by itself and offer what is found.
    #[default]
    Notify,
    /// Check only when asked to in the info window.
    Off,
}

impl Policy {
    pub const ALL: [Policy; 2] = [Policy::Notify, Policy::Off];

    pub fn as_str(self) -> &'static str {
        match self {
            Policy::Notify => "notify",
            Policy::Off => "off",
        }
    }

    /// Parses the value of `update`, written exactly as `as_str` does.
    pub fn parse(name: &str, raw: &str) -> Result<Policy, String> {
        Policy::ALL
            .into_iter()
            .find(|p| p.as_str() == raw)
            .ok_or_else(|| format!("{name} must be notify or off, got {raw}"))
    }
}

/// A release version, MAJOR.MINOR.PATCH.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    /// Reads "1.2.3" or "v1.2.3"; build metadata ("+...") is left out.
    /// A pre-release ("1.2.3-rc.1") and anything else gives `None`.
    pub fn parse(tag: &str) -> Option<Version> {
        let s = tag.strip_prefix('v').unwrap_or(tag);
        let s = s.split_once('+').map_or(s, |(v, _)| v);
        let mut parts = s.split('.');
        let mut next = || -> Option<u64> {
            let p = parts.next()?;
            let ok = !p.is_empty()
                && p.bytes().all(|b| b.is_ascii_digit())
                && (p == "0" || !p.starts_with('0'));
            ok.then(|| p.parse().ok()).flatten()
        };
        let v = Version {
            major: next()?,
            minor: next()?,
            patch: next()?,
        };
        parts.next().is_none().then_some(v)
    }

    /// The version of this program.
    pub fn current() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).expect("the package version is MAJOR.MINOR.PATCH")
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// A file of a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub url: String,
}

/// What the latest release holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// The release's page on GitHub, which the info window opens in the
    /// browser (see `release_page`).
    pub page: String,
    pub assets: Vec<Asset>,
}

impl Release {
    pub fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|a| a.name == name)
    }
}

/// `json` with what JSON writes and YAML does not read rewritten: a
/// character outside the Basic Multilingual Plane escaped as a UTF-16
/// surrogate pair (`\ud83d\ude00`) becomes one `\U0001f600`, a surrogate
/// without its pair becomes U+FFFD.
fn surrogates_for_yaml(json: &str) -> String {
    fn unit(s: &str) -> Option<u32> {
        let hex = s.strip_prefix("\\u")?.get(..4)?;
        u32::from_str_radix(hex, 16).ok()
    }
    let mut out = String::with_capacity(json.len());
    let mut rest = json;
    let mut in_string = false;
    while let Some(c) = rest.chars().next() {
        if in_string && c == '\\' {
            match unit(rest) {
                Some(hi @ 0xd800..=0xdbff) => {
                    let lo = unit(&rest[6..]).filter(|lo| (0xdc00..=0xdfff).contains(lo));
                    match lo {
                        Some(lo) => {
                            let c = 0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00);
                            out.push_str(&format!("\\U{c:08x}"));
                            rest = &rest[12..];
                        }
                        None => {
                            out.push_str("\\ufffd");
                            rest = &rest[6..];
                        }
                    }
                }
                Some(0xdc00..=0xdfff) => {
                    out.push_str("\\ufffd");
                    rest = &rest[6..];
                }
                _ => {
                    let take = rest.chars().take(2).map(char::len_utf8).sum();
                    out.push_str(&rest[..take]);
                    rest = &rest[take..];
                }
            }
            continue;
        }
        if c == '"' {
            in_string = !in_string;
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// How deep objects and arrays may nest in the release description. GitHub's
/// is 4 deep (release, `assets`, an asset, its `uploader`); the YAML parser
/// recurses once or more per level, and at 64 its stack stays far inside
/// the update thread's.
const MAX_DEPTH: usize = 64;

/// Refuses `json` when it has outside its strings what YAML reads and JSON
/// does not have: an anchor and its aliases (`&a`, `*a`, which the parser
/// copies out, so a few hundred bytes can stand for billions of nodes), a
/// tag, a single-quoted string, a comment or a bare word. Outside strings
/// only white space, `{}[],:`, numbers, `true`, `false` and `null` are
/// taken, each only where JSON has it, so every `"` that starts a string
/// here starts one for the YAML parser too. Everything is inside one
/// `{...}` or `[...]`, `MAX_DEPTH` deep at most: the parser nests by
/// recursion, and outside brackets indented keys nest it as deep as the
/// text allows.
fn only_json_outside_strings(json: &str) -> Result<(), String> {
    #[derive(PartialEq)]
    enum After {
        /// The start, `{`, `[`, `,` or `:`: a value or a key comes.
        Start,
        /// A string, which may be a key.
        Str,
        /// A number, a word, `}` or `]`.
        Value,
    }
    let bad = |what: &str| Err(format!("release: {what} outside a string is not JSON"));
    let mut after = After::Start;
    let mut depth = 0;
    let mut chars = json.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let blank = matches!(c, ' ' | '\t' | '\r' | '\n');
        if depth == 0 && !blank && !matches!(c, '{' | '[') {
            return bad(&format!("{c:?}"));
        }
        match c {
            _ if blank => {}
            '{' | '[' if after == After::Start => {
                depth += 1;
                if depth > MAX_DEPTH {
                    return Err(format!("release: nested more than {MAX_DEPTH} deep"));
                }
            }
            '}' | ']' => {
                depth -= 1;
                after = After::Value;
            }
            ',' if after != After::Start => after = After::Start,
            ':' if after == After::Str => after = After::Start,
            '"' if after == After::Start => {
                while let Some((_, c)) = chars.next() {
                    match c {
                        '\\' => _ = chars.next(),
                        '"' => break,
                        _ => {}
                    }
                }
                after = After::Str;
            }
            '-' | '0'..='9' | 'a'..='z' if after == After::Start => {
                let mut end = i + c.len_utf8();
                while let Some(&(j, c)) = chars.peek() {
                    if !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
                        break;
                    }
                    end = j + c.len_utf8();
                    chars.next();
                }
                let word = &json[i..end];
                let number = word.bytes().any(|b| b.is_ascii_digit())
                    && !word.starts_with(['+', '.', 'e', 'E'])
                    && word
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E'));
                if !number && !matches!(word, "true" | "false" | "null") {
                    return bad(&format!("{word:?}"));
                }
                after = After::Value;
            }
            _ => return bad(&format!("{c:?}")),
        }
    }
    Ok(())
}

/// The page of the release `version`: `html_url` when it is a plain URL on
/// GitHub, else the project's own page of the release. The page is handed
/// to the desktop's opener, so a changed response must not make it a file,
/// a program or another scheme.
fn release_page(html_url: Option<&str>, version: Version) -> String {
    let on_github = |url: &&str| {
        url.starts_with("https://github.com/")
            && url
                .bytes()
                .all(|b| b.is_ascii_graphic() && !b"\"\\<>^`{|}".contains(&b))
    };
    match html_url.filter(on_github) {
        Some(url) => url.to_string(),
        None => format!("{}/releases/tag/v{version}", crate::info_ui::REPOSITORY),
    }
}

/// Reads GitHub's description of a release. JSON is YAML (once
/// `surrogates_for_yaml` rewrote what is not), so the YAML parser the
/// config file uses reads it, after `only_json_outside_strings` refused
/// what is YAML but not JSON.
pub fn parse_release(json: &str) -> Result<Release, String> {
    only_json_outside_strings(json)?;
    let docs = YamlLoader::load_from_str(&surrogates_for_yaml(json))
        .map_err(|e| format!("release: {e}"))?;
    let [doc] = docs.as_slice() else {
        return Err("release: not one JSON object".into());
    };
    if doc.as_hash().is_none() {
        return Err("release: not a JSON object".into());
    }
    let tag = doc["tag_name"]
        .as_str()
        .ok_or("release: tag_name is missing")?;
    if doc["draft"].as_bool() == Some(true) || doc["prerelease"].as_bool() == Some(true) {
        return Err(format!("release {tag} is a draft or a pre-release"));
    }
    let version =
        Version::parse(tag).ok_or_else(|| format!("release tag {tag} is not a version"))?;
    let page = release_page(doc["html_url"].as_str(), version);
    let assets = match &doc["assets"] {
        Yaml::Array(a) => a
            .iter()
            .filter_map(|a| {
                Some(Asset {
                    name: a["name"].as_str()?.to_string(),
                    url: a["browser_download_url"].as_str()?.to_string(),
                })
            })
            .collect(),
        _ => return Err("release: assets is missing".into()),
    };
    Ok(Release {
        version,
        page,
        assets,
    })
}

/// The archive name for `arch` (`std::env::consts::ARCH`) and `os`
/// (`std::env::consts::OS`), as the release script names it:
/// `synergy-middle-v0.3.0-x86_64-linux.tar.gz`. None for a system there are
/// no releases for.
pub fn bundle_name(v: Version, arch: &str, os: &str) -> Option<String> {
    if !matches!(arch, "x86_64" | "aarch64") {
        return None;
    }
    let ext = match os {
        "linux" | "macos" => "tar.gz",
        "windows" => "zip",
        _ => return None,
    };
    Some(format!("synergy-middle-v{v}-{arch}-{os}.{ext}"))
}

/// The archive name for this system.
pub fn this_bundle(v: Version) -> Option<String> {
    bundle_name(v, std::env::consts::ARCH, std::env::consts::OS)
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The SHA-256 `sums` (the text of `SHA256SUMS`, as `sha256sum` writes it:
/// "HEX  NAME" or "HEX *NAME") gives for `name`. Exactly one line must name
/// it.
pub fn expected_sha256(sums: &str, name: &str) -> Result<[u8; 32], String> {
    let mut found: Option<[u8; 32]> = None;
    for line in sums.lines() {
        let line = line.trim_end_matches('\r');
        let Some((hash, file)) = line.split_once(' ') else {
            continue;
        };
        let file = file.strip_prefix(' ').or_else(|| file.strip_prefix('*'));
        if file != Some(name) {
            continue;
        }
        if found.is_some() {
            return Err(format!("{SUMS} names {name} more than once"));
        }
        let ok = hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit());
        if !ok {
            return Err(format!("{SUMS}: the hash of {name} is not SHA-256"));
        }
        let mut out = [0u8; 32];
        for (i, o) in out.iter_mut().enumerate() {
            *o = u8::from_str_radix(&hash[2 * i..2 * i + 2], 16).expect("checked hex");
        }
        found = Some(out);
    }
    found.ok_or_else(|| format!("{SUMS} has no line for {name}"))
}

/// Checks `bytes`, the file `name`, against its line in `sums`.
pub fn verify(bytes: &[u8], sums: &str, name: &str) -> Result<(), String> {
    let want = expected_sha256(sums, name)?;
    let got = sha256(bytes);
    if got != want {
        return Err(format!(
            "checksum mismatch for {name}: {SUMS} says {}, the download is {}",
            hex(&want),
            hex(&got)
        ));
    }
    Ok(())
}

/// The parts of an archive entry's path. An absolute path, a drive letter
/// or a `..` would place the entry outside the folder it is unpacked in,
/// and refuses the whole archive.
fn entry_parts(name: &str) -> Result<Vec<&str>, String> {
    let unsafe_path = || format!("the archive has an unsafe path: {name:?}");
    if name.starts_with(['/', '\\']) {
        return Err(unsafe_path());
    }
    let parts: Vec<&str> = name
        .split(['/', '\\'])
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.iter().any(|p| *p == ".." || p.contains(':')) {
        return Err(unsafe_path());
    }
    Ok(parts)
}

/// True for the binary itself: `bin` (see `binary_path`) at the top or in
/// the one folder the release archives have.
fn is_binary(parts: &[&str], bin: &[&str]) -> bool {
    parts.len() <= bin.len() + 1 && parts.ends_with(bin)
}

fn shown(bin: &[&str]) -> String {
    bin.join("/")
}

fn read_limited(r: impl Read, what: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    r.take(MAX_BINARY + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("cannot unpack {what}: {e}"))?;
    if out.len() as u64 > MAX_BINARY {
        return Err(format!("{what} is larger than {} MB", MAX_BINARY >> 20));
    }
    if out.is_empty() {
        return Err(format!("{what} is empty"));
    }
    Ok(out)
}

fn one_binary(found: Option<Vec<u8>>, bin: &[&str]) -> Result<Vec<u8>, String> {
    found.ok_or_else(|| format!("the archive has no {}", shown(bin)))
}

/// The bytes of `bin` in a `.tar.gz` archive.
pub fn binary_from_tar_gz(bytes: &[u8], bin: &[&str]) -> Result<Vec<u8>, String> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    let bad = |e: io::Error| format!("cannot read the archive: {e}");
    let mut found = None;
    for entry in archive.entries().map_err(bad)? {
        let entry = entry.map_err(bad)?;
        let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        let parts = entry_parts(&name)?;
        if !is_binary(&parts, bin) || !entry.header().entry_type().is_file() {
            continue;
        }
        if found.is_some() {
            return Err(format!("the archive has more than one {}", shown(bin)));
        }
        found = Some(read_limited(entry, &shown(bin))?);
    }
    one_binary(found, bin)
}

/// The bytes of `bin` in a `.zip` archive.
pub fn binary_from_zip(bytes: &[u8], bin: &[&str]) -> Result<Vec<u8>, String> {
    let bad = |e: zip::result::ZipError| format!("cannot read the archive: {e}");
    let mut archive = zip::ZipArchive::new(io::Cursor::new(bytes)).map_err(bad)?;
    let mut found = None;
    for i in 0..archive.len() {
        let file = archive.by_index(i).map_err(bad)?;
        let name = file.name().map_err(bad)?.into_owned();
        let parts = entry_parts(&name)?;
        if !is_binary(&parts, bin) || !file.is_file() {
            continue;
        }
        if found.is_some() {
            return Err(format!("the archive has more than one {}", shown(bin)));
        }
        found = Some(read_limited(file, &shown(bin))?);
    }
    one_binary(found, bin)
}

/// The bytes of `bin` in the archive `name`, by its extension.
pub fn binary_from(name: &str, bytes: &[u8], bin: &[&str]) -> Result<Vec<u8>, String> {
    if name.ends_with(".tar.gz") {
        binary_from_tar_gz(bytes, bin)
    } else if name.ends_with(".zip") {
        binary_from_zip(bytes, bin)
    } else {
        Err(format!("{name} is not a .tar.gz or .zip archive"))
    }
}

/// How the running binary is replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Swap {
    /// A file beside it is renamed over it (Linux and macOS: the running
    /// program keeps the old file open).
    Rename,
    /// It is renamed to `old_path` and the new one takes its name (Windows:
    /// a running program cannot be replaced, only renamed).
    MoveAside,
}

/// The way of this system.
pub const SWAP: Swap = if cfg!(windows) {
    Swap::MoveAside
} else {
    Swap::Rename
};

/// Where `Swap::MoveAside` puts the old binary.
pub fn old_path(exe: &Path) -> PathBuf {
    exe.with_file_name("synergy-middle.old.exe")
}

/// Removes what `Swap::MoveAside` left beside `exe`, quietly when there is
/// nothing or it is still in use.
pub fn remove_old(exe: &Path) {
    let old = old_path(exe);
    match std::fs::remove_file(&old) {
        Ok(()) => eprintln!("update: removed {}", old.display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => eprintln!("update: cannot remove {} yet: {e}", old.display()),
    }
}

/// Writes `bytes` to a new file at `path`, executable on Unix.
fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o755);
    }
    let mut f = opts.open(path)?;
    f.write_all(bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    }
    f.sync_all()
}

/// Puts `bytes` in place of the binary at `exe`.
pub fn replace(exe: &Path, bytes: &[u8], swap: Swap) -> Result<(), String> {
    let dir = exe
        .parent()
        .ok_or_else(|| format!("{} has no folder", exe.display()))?;
    let tmp = dir.join(format!(".synergy-middle-update-{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    if let Err(e) = write_new(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        let hint = if e.kind() == io::ErrorKind::PermissionDenied {
            ": update it the way it was installed"
        } else {
            ""
        };
        return Err(format!("cannot write in {}: {e}{hint}", dir.display()));
    }
    let fail = |what: String| {
        let _ = std::fs::remove_file(&tmp);
        Err(what)
    };
    match swap {
        Swap::Rename => {
            if let Err(e) = std::fs::rename(&tmp, exe) {
                return fail(format!("cannot replace {}: {e}", exe.display()));
            }
        }
        Swap::MoveAside => {
            let old = old_path(exe);
            let _ = std::fs::remove_file(&old);
            if let Err(e) = std::fs::rename(exe, &old) {
                return fail(format!(
                    "cannot move {} to {}: {e}",
                    exe.display(),
                    old.display()
                ));
            }
            if let Err(e) = std::fs::rename(&tmp, exe) {
                let back = std::fs::rename(&old, exe)
                    .err()
                    .map_or_else(String::new, |b| format!("; moving it back failed too: {b}"));
                return fail(format!("cannot replace {}: {e}{back}", exe.display()));
            }
        }
    }
    Ok(())
}

/// The app bundle `exe` runs from, when it is the program of one
/// (`NAME.app/Contents/MacOS/PROGRAM`).
pub fn app_bundle_of(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let app = contents.parent()?;
    let named = |p: &Path, name: &str| p.file_name().is_some_and(|n| n == name);
    let is_app = app.extension().is_some_and(|e| e == "app");
    (named(macos, "MacOS") && named(contents, "Contents") && is_app).then(|| app.to_path_buf())
}

/// Unpacks the `synergy-middle.app` folder of a `.tar.gz` release archive,
/// at the top or in its one folder, as the new folder `dest`. Only folders
/// and plain files are taken; a link in the bundle refuses the archive.
pub fn unpack_app_from_tar_gz(bytes: &[u8], dest: &Path) -> Result<(), String> {
    let app = MACOS_APP;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    let bad = |e: io::Error| format!("cannot read the archive: {e}");
    let cannot = |p: &Path, e: io::Error| format!("cannot write {}: {e}", p.display());
    std::fs::create_dir(dest).map_err(|e| cannot(dest, e))?;
    for entry in archive.entries().map_err(bad)? {
        let mut entry = entry.map_err(bad)?;
        let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        let parts = entry_parts(&name)?;
        let rel = match parts.iter().position(|p| *p == app) {
            Some(i) if i <= 1 => &parts[i + 1..],
            _ => continue,
        };
        let path = rel.iter().fold(dest.to_path_buf(), |p, part| p.join(part));
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            std::fs::create_dir_all(&path).map_err(|e| cannot(&path, e))?;
            continue;
        }
        if !kind.is_file() || rel.is_empty() {
            return Err(format!(
                "the app in the archive has a link or device: {name:?}"
            ));
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| cannot(dir, e))?;
        }
        let mode = entry.header().mode().unwrap_or(0o644) & 0o777 | 0o644;
        let data = read_limited(&mut entry, &name)?;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = mode;
        let mut f = opts.open(&path).map_err(|e| cannot(&path, e))?;
        f.write_all(&data).map_err(|e| cannot(&path, e))?;
        f.sync_all().map_err(|e| cannot(&path, e))?;
    }
    let program = binary_path("macos")[1..]
        .iter()
        .fold(dest.to_path_buf(), |p, part| p.join(part));
    if !program.is_file() {
        return Err(format!(
            "the archive has no {}",
            shown(binary_path("macos"))
        ));
    }
    Ok(())
}

/// Puts the app bundle in the `.tar.gz` release archive `bytes` in place of
/// the bundle `app`, so its program, its Info.plist and its signature all
/// come from the new release. The running program keeps the old files open.
pub fn replace_app(app: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = app
        .parent()
        .ok_or_else(|| format!("{} has no folder", app.display()))?;
    let pid = std::process::id();
    let new = dir.join(format!(".synergy-middle-update-{pid}.app"));
    let old = dir.join(format!(".synergy-middle-old-{pid}.app"));
    let _ = std::fs::remove_dir_all(&new);
    let _ = std::fs::remove_dir_all(&old);
    if let Err(e) = unpack_app_from_tar_gz(bytes, &new) {
        let _ = std::fs::remove_dir_all(&new);
        let hint = if e.contains("Permission denied") {
            ": update it the way it was installed"
        } else {
            ""
        };
        return Err(format!("{e}{hint}"));
    }
    if let Err(e) = std::fs::rename(app, &old) {
        let _ = std::fs::remove_dir_all(&new);
        return Err(format!(
            "cannot move {} to {}: {e}",
            app.display(),
            old.display()
        ));
    }
    if let Err(e) = std::fs::rename(&new, app) {
        let back = std::fs::rename(&old, app)
            .err()
            .map_or_else(String::new, |b| format!("; moving it back failed too: {b}"));
        let _ = std::fs::remove_dir_all(&new);
        return Err(format!("cannot replace {}: {e}{back}", app.display()));
    }
    if let Err(e) = std::fs::remove_dir_all(&old) {
        eprintln!("update: cannot remove {}: {e}", old.display());
    }
    Ok(())
}

/// The app bundle's folder in the macOS release archives.
const MACOS_APP: &str = "synergy-middle.app";

/// Talks to GitHub, or to what `URL_ENV` names.
pub struct Client {
    agent: ureq::Agent,
    /// Only `https://` URLs are fetched.
    https_only: bool,
}

impl Client {
    /// `https_only` is false only for a test server.
    pub fn new(https_only: bool) -> Client {
        use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(provider)
            .build();
        let agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .user_agent(format!("synergy-middle/{}", env!("CARGO_PKG_VERSION")))
            .https_only(https_only)
            .build()
            .new_agent();
        Client { agent, https_only }
    }

    /// The client for `URL_ENV`, or for GitHub when it is not set, and the
    /// URL of the latest release.
    pub fn from_env() -> (Client, String) {
        match std::env::var(URL_ENV) {
            Ok(url) if !url.is_empty() => (Client::new(false), url),
            _ => (Client::new(true), LATEST_URL.to_string()),
        }
    }

    fn get(&self, url: &str, limit: u64, timeout: Duration) -> Result<Vec<u8>, String> {
        if self.https_only && !url.starts_with("https://") {
            return Err(format!("refusing {url}: not https"));
        }
        let mut resp = self
            .agent
            .get(url)
            .header(
                "Accept",
                "application/vnd.github+json, application/octet-stream",
            )
            .config()
            .timeout_global(Some(timeout))
            .build()
            .call()
            .map_err(|e| format!("cannot get {url}: {e}"))?;
        resp.body_mut()
            .with_config()
            .limit(limit)
            .read_to_vec()
            .map_err(|e| format!("cannot read {url}: {e}"))
    }

    /// The latest release at `url`.
    pub fn check(&self, url: &str) -> Result<Release, String> {
        let body = self.get(url, MAX_TEXT, TEXT_TIMEOUT)?;
        let text = String::from_utf8(body).map_err(|_| format!("{url} is not UTF-8"))?;
        parse_release(&text)
    }

    /// Downloads the archive of `release` for this system and `SHA256SUMS`
    /// to `dir`, checks the archive and gives the binary in it.
    pub fn download(&self, release: &Release, dir: &Path) -> Result<Vec<u8>, String> {
        let (name, bytes) = self.download_archive(release, dir)?;
        binary_from(&name, &bytes, this_binary_path())
    }

    /// Downloads the archive of `release` for this system and `SHA256SUMS`
    /// to `dir`, checks the archive and gives its name and bytes.
    pub fn download_archive(
        &self,
        release: &Release,
        dir: &Path,
    ) -> Result<(String, Vec<u8>), String> {
        let name = this_bundle(release.version).ok_or_else(|| {
            format!(
                "no release archive for {} {}",
                std::env::consts::ARCH,
                std::env::consts::OS
            )
        })?;
        let bundle = release
            .asset(&name)
            .ok_or_else(|| format!("release {} has no {name}", release.version))?;
        let sums = release
            .asset(SUMS)
            .ok_or_else(|| format!("release {} has no {SUMS}", release.version))?;
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let sums_path = dir.join(SUMS);
        let bundle_path = dir.join(&name);
        let result = (|| {
            let text = self.get(&sums.url, MAX_TEXT, TEXT_TIMEOUT)?;
            save(&sums_path, &text)?;
            let bytes = self.get(&bundle.url, MAX_BUNDLE, BUNDLE_TIMEOUT)?;
            save(&bundle_path, &bytes)?;
            let text = std::fs::read_to_string(&sums_path)
                .map_err(|e| format!("cannot read {}: {e}", sums_path.display()))?;
            let bytes = std::fs::read(&bundle_path)
                .map_err(|e| format!("cannot read {}: {e}", bundle_path.display()))?;
            verify(&bytes, &text, &name)?;
            Ok(bytes)
        })();
        let _ = std::fs::remove_file(&sums_path);
        let _ = std::fs::remove_file(&bundle_path);
        let _ = std::fs::remove_dir(dir);
        result.map(|bytes| (name, bytes))
    }

    /// Downloads `release` and puts its binary in place of `exe`; on macOS,
    /// when `exe` runs from an app bundle, its whole bundle in place of
    /// that bundle.
    pub fn install(&self, release: &Release, exe: &Path, dir: &Path) -> Result<(), String> {
        let (name, bytes) = self.download_archive(release, dir)?;
        match app_bundle_of(exe) {
            Some(app) if cfg!(target_os = "macos") => replace_app(&app, &bytes),
            _ => replace(exe, &binary_from(&name, &bytes, this_binary_path())?, SWAP),
        }
    }
}

fn save(path: &Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// What the info window asks for through `REQUEST_FILE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    Check,
    Install,
}

impl Request {
    fn as_str(self) -> &'static str {
        match self {
            Request::Check => "check",
            Request::Install => "install",
        }
    }
}

/// Asks the relay for `req` through `path`.
pub fn write_request(path: &Path, req: Request) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, format!("{}\n", req.as_str()))
}

/// Reads and removes the request at `path`. A file that is not a request
/// is removed too and gives `Err` with its text.
pub fn take_request(path: &Path) -> Option<Result<Request, String>> {
    let text = std::fs::read_to_string(path).ok()?;
    let _ = std::fs::remove_file(path);
    let word = text.trim();
    Some(
        [Request::Check, Request::Install]
            .into_iter()
            .find(|r| r.as_str() == word)
            .ok_or_else(|| word.to_string()),
    )
}

/// Where updates stand, for the tray and the info window.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Phase {
    /// No check yet.
    #[default]
    NotChecked,
    /// No check yet, and none runs by itself (`update: off`).
    Off,
    Checking,
    /// The last check found nothing newer.
    UpToDate,
    /// The last check found `Status::available`.
    Available,
    Installing,
    /// The last check or install failed; says why.
    Failed(String),
}

/// A newer release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Available {
    /// "0.4.0".
    pub latest: String,
    /// The release's page.
    pub url: String,
}

/// What the tray and the info window show of updates.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Status {
    pub phase: Phase,
    pub available: Option<Available>,
}

/// Logs a failure, and the same failure again only `SAME_FAILURE_EVERY`
/// later.
#[derive(Debug, Default)]
pub struct FailureLog {
    last: Option<(String, Instant)>,
}

impl FailureLog {
    /// True when `why` is to be logged at `now`.
    pub fn should_log(&mut self, why: &str, now: Instant) -> bool {
        if let Some((last, at)) = &self.last
            && last == why
            && now.duration_since(*at) < SAME_FAILURE_EVERY
        {
            return false;
        }
        self.last = Some((why.to_string(), now));
        true
    }

    pub fn clear(&mut self) {
        self.last = None;
    }
}

enum Done {
    Checked(Result<Release, String>),
    Installed(Result<(), String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Work {
    Checking,
    /// Checking first, then installing what was found.
    CheckingToInstall,
    Installing,
}

/// The relay's side: when to check, what was found, installing it.
pub struct Updater {
    url: String,
    client: Arc<Client>,
    policy: Policy,
    next_check: Instant,
    /// Called from the worker thread when it is done.
    wake: Arc<dyn Fn() + Send + Sync>,
    work: Option<(Work, mpsc::Receiver<Done>)>,
    /// The newer release last found.
    found: Option<Release>,
    checked: bool,
    failed: Option<String>,
    failures: FailureLog,
    request: Option<PathBuf>,
    dir: Option<PathBuf>,
    /// The binary being replaced while an install runs.
    pending_exe: Option<PathBuf>,
    /// The binary to start: set once an update is in place.
    installed: Option<PathBuf>,
}

impl Updater {
    /// Checks `url` with `client`, first at `now + FIRST_CHECK_AFTER`.
    /// `state` is the state folder, for the request file and downloads.
    pub fn new(
        client: Client,
        url: String,
        policy: Policy,
        now: Instant,
        state: Option<&Path>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Updater {
        Updater {
            url,
            client: Arc::new(client),
            policy,
            next_check: now + FIRST_CHECK_AFTER,
            wake,
            work: None,
            found: None,
            checked: false,
            failed: None,
            failures: FailureLog::default(),
            request: state.map(|d| d.join(REQUEST_FILE)),
            dir: state.map(|d| d.join(DOWNLOAD_DIR)),
            pending_exe: None,
            installed: None,
        }
    }

    /// Takes the setting; it counts from the next check on.
    pub fn set_policy(&mut self, policy: Policy) {
        self.policy = policy;
    }

    pub fn status(&self) -> Status {
        let phase = match (self.work.as_ref().map(|w| w.0), &self.failed) {
            (Some(Work::Installing), _) => Phase::Installing,
            (Some(_), _) => Phase::Checking,
            (None, Some(why)) => Phase::Failed(why.clone()),
            (None, None) if self.found.is_some() => Phase::Available,
            (None, None) if self.checked => Phase::UpToDate,
            (None, None) if self.policy == Policy::Off => Phase::Off,
            (None, None) => Phase::NotChecked,
        };
        Status {
            phase,
            available: self.found.as_ref().map(|r| Available {
                latest: r.version.to_string(),
                url: r.page.clone(),
            }),
        }
    }

    /// Looks at what the worker brought back, the info window's request and
    /// the time. Gives the binary to start once an update is in place.
    pub fn poll(&mut self, now: Instant) -> Option<PathBuf> {
        self.collect(now);
        if let Some(req) = self.request.as_deref().and_then(take_request) {
            match req {
                Ok(Request::Check) => self.check(Work::Checking),
                Ok(Request::Install) => self.install(),
                Err(text) => eprintln!("update: unknown request {text:?} ignored"),
            }
        }
        if now >= self.next_check {
            self.next_check = now + CHECK_EVERY;
            if self.policy == Policy::Notify {
                self.check(Work::Checking);
            }
        }
        self.installed.clone()
    }

    /// Checks now, as the info window asks.
    pub fn check_now(&mut self) {
        self.check(Work::Checking);
    }

    fn busy(&self) -> bool {
        if self.work.is_some() {
            eprintln!("update: busy, request ignored");
            return true;
        }
        false
    }

    fn check(&mut self, work: Work) {
        if self.busy() {
            return;
        }
        let client = Arc::clone(&self.client);
        let url = self.url.clone();
        self.spawn(work, move || Done::Checked(client.check(&url)));
    }

    /// Installs the release found last, or checks first when none was.
    pub fn install(&mut self) {
        if self.busy() {
            return;
        }
        let Some(release) = self.found.clone() else {
            self.check(Work::CheckingToInstall);
            return;
        };
        let (exe, dir) = match (std::env::current_exe(), &self.dir) {
            (Ok(exe), Some(dir)) => (exe, dir.clone()),
            (Err(e), _) => return self.fail(format!("cannot find this program: {e}")),
            (_, None) => return self.fail("no state folder to download to".into()),
        };
        eprintln!(
            "update: installing {} over {}",
            release.version,
            exe.display()
        );
        self.installed = None;
        let client = Arc::clone(&self.client);
        let target = exe.clone();
        self.spawn(Work::Installing, move || {
            Done::Installed(client.install(&release, &target, &dir))
        });
        self.pending_exe = Some(exe);
    }

    fn spawn(&mut self, work: Work, job: impl FnOnce() -> Done + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        let wake = Arc::clone(&self.wake);
        let started = thread::Builder::new().name("update".into()).spawn(move || {
            let _ = tx.send(job());
            wake();
        });
        match started {
            Ok(_) => self.work = Some((work, rx)),
            Err(e) => self.fail(format!("cannot start a thread: {e}")),
        }
    }

    fn fail(&mut self, why: String) {
        if self.failures.should_log(&why, Instant::now()) {
            eprintln!("update: {why}");
        }
        self.failed = Some(why);
    }

    fn collect(&mut self, now: Instant) {
        let Some((work, rx)) = &self.work else {
            return;
        };
        let work = *work;
        let done = match rx.try_recv() {
            Ok(d) => d,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Done::Checked(Err("the update thread ended early".into()))
            }
        };
        self.work = None;
        match done {
            Done::Checked(Err(why)) | Done::Installed(Err(why)) => {
                if self.failures.should_log(&why, now) {
                    eprintln!("update: {why}");
                }
                self.failed = Some(why);
            }
            Done::Checked(Ok(release)) => {
                self.failed = None;
                self.failures.clear();
                self.checked = true;
                let current = Version::current();
                if release.version > current {
                    if self.found.as_ref().map(|r| r.version) != Some(release.version) {
                        eprintln!("update: {} is out (this is {current})", release.version);
                    }
                    self.found = Some(release);
                    if work == Work::CheckingToInstall {
                        self.install();
                    }
                } else {
                    self.found = None;
                    eprintln!("update: up to date ({current}; latest {})", release.version);
                }
            }
            Done::Installed(Ok(())) => {
                self.failed = None;
                self.installed = self.pending_exe.take();
            }
        }
    }
}

/// Starts `exe`, the binary just put in place, with this process's
/// arguments and `AFTER_UPDATE`. On Unix it replaces this process and
/// returns only when that fails; elsewhere it starts a new process and
/// returns for this one to end.
pub fn restart(exe: &Path) -> ExitCode {
    let args: Vec<std::ffi::OsString> = std::env::args_os()
        .skip(1)
        .filter(|a| a != AFTER_UPDATE)
        .collect();
    let mut cmd = std::process::Command::new(exe);
    cmd.args(&args).arg(AFTER_UPDATE);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec();
        eprintln!("update: cannot start {}: {e}", exe.display());
        ExitCode::FAILURE
    }
    #[cfg(not(unix))]
    match cmd.spawn() {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("update: cannot start {}: {e}", exe.display());
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(major: u64, minor: u64, patch: u64) -> Version {
        Version {
            major,
            minor,
            patch,
        }
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert_eq!(Version::parse("v0.3.0"), Some(v(0, 3, 0)));
        assert_eq!(Version::parse("0.10.2"), Some(v(0, 10, 2)));
        assert_eq!(Version::parse("v1.2.3+build.5"), Some(v(1, 2, 3)));
        for bad in [
            "",
            "v",
            "1.2",
            "1.2.3.4",
            "v1.2.3-rc.1",
            "1.02.3",
            "1.2.x",
            "V1.2.3",
            " 1.2.3",
            "1..3",
            "-1.2.3",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        assert!(v(0, 10, 0) > v(0, 9, 9));
        assert!(v(1, 0, 0) > v(0, 99, 99));
        assert!(v(0, 3, 1) > v(0, 3, 0));
        assert_eq!(v(0, 3, 0).to_string(), "0.3.0");
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn the_bundle_is_named_as_the_release_script_names_it() {
        let ver = v(0, 4, 0);
        for (arch, os, want) in [
            (
                "x86_64",
                "linux",
                Some("synergy-middle-v0.4.0-x86_64-linux.tar.gz"),
            ),
            (
                "aarch64",
                "linux",
                Some("synergy-middle-v0.4.0-aarch64-linux.tar.gz"),
            ),
            (
                "x86_64",
                "windows",
                Some("synergy-middle-v0.4.0-x86_64-windows.zip"),
            ),
            (
                "aarch64",
                "windows",
                Some("synergy-middle-v0.4.0-aarch64-windows.zip"),
            ),
            (
                "aarch64",
                "macos",
                Some("synergy-middle-v0.4.0-aarch64-macos.tar.gz"),
            ),
            (
                "x86_64",
                "macos",
                Some("synergy-middle-v0.4.0-x86_64-macos.tar.gz"),
            ),
            ("x86", "linux", None),
            ("arm", "linux", None),
            ("x86_64", "freebsd", None),
        ] {
            assert_eq!(bundle_name(ver, arch, os).as_deref(), want, "{arch} {os}");
        }
        assert_eq!(binary_path("linux"), ["synergy-middle"]);
        assert_eq!(binary_path("windows"), ["synergy-middle.exe"]);
        assert_eq!(
            binary_path("macos"),
            ["synergy-middle.app", "Contents", "MacOS", "synergy-middle"]
        );
    }

    #[test]
    fn the_policy_is_notify_or_off() {
        assert_eq!(Policy::parse("update", "notify"), Ok(Policy::Notify));
        assert_eq!(Policy::parse("update", "off"), Ok(Policy::Off));
        assert_eq!(
            Policy::parse("--update", "on"),
            Err("--update must be notify or off, got on".into())
        );
        assert_eq!(Policy::default(), Policy::Notify);
    }

    const RELEASE: &str = r#"{
  "url": "https://api.github.com/repos/o/r/releases/1",
  "html_url": "https://github.com/o/r/releases/tag/v0.4.0",
  "tag_name": "v0.4.0",
  "name": "v0.4.0: \"quotes\", tabs\t and \/ slashes",
  "draft": false,
  "prerelease": false,
  "body": "line one\r\n- [x] item: yes # not a comment\n\u00e9 \ud83d\ude00",
  "assets": [
    {"name": "SHA256SUMS", "size": 10, "browser_download_url": "https://github.com/o/r/releases/download/v0.4.0/SHA256SUMS"},
    {"name": "synergy-middle-v0.4.0-x86_64-linux.tar.gz", "size": 2, "browser_download_url": "https://github.com/o/r/releases/download/v0.4.0/a.tar.gz"}
  ]
}"#;

    #[test]
    fn surrogate_pairs_become_one_escape() {
        let r = |s: &str| surrogates_for_yaml(s);
        assert_eq!(r(r#"{"a": "\ud83d\ude00"}"#), r#"{"a": "\U0001f600"}"#);
        assert_eq!(r(r#""\ud83d x""#), r#""\ufffd x""#);
        assert_eq!(r(r#""\ude00\u00e9""#), r#""\ufffd\u00e9""#);
        assert_eq!(
            r(r#""\\ud83d\\ude00""#),
            r#""\\ud83d\\ude00""#,
            "escaped backslashes"
        );
        assert_eq!(r(r#""a\"\ud83d\ude00""#), r#""a\"\U0001f600""#);
        assert_eq!(r("\\ud83d"), "\\ud83d", "outside a string");
        assert_eq!(r("\"한글 \\u"), "\"한글 \\u");
        let docs = YamlLoader::load_from_str(&r(r#"{"a": "x\ud83d\ude00y\u00e9"}"#)).unwrap();
        assert_eq!(docs[0]["a"].as_str(), Some("x\u{1f600}y\u{e9}"));
    }

    #[test]
    fn the_release_is_read_from_githubs_json() {
        let r = parse_release(RELEASE).unwrap();
        assert_eq!(r.version, v(0, 4, 0));
        assert_eq!(r.page, "https://github.com/o/r/releases/tag/v0.4.0");
        assert_eq!(r.assets.len(), 2);
        assert_eq!(
            r.asset("SHA256SUMS").unwrap().url,
            "https://github.com/o/r/releases/download/v0.4.0/SHA256SUMS"
        );
        assert!(r.asset("nothing").is_none());

        let pre = RELEASE.replace("\"prerelease\": false", "\"prerelease\": true");
        assert!(parse_release(&pre).unwrap_err().contains("pre-release"));
        let rc = RELEASE.replace("\"tag_name\": \"v0.4.0\"", "\"tag_name\": \"v0.4.0-rc.1\"");
        assert!(parse_release(&rc).unwrap_err().contains("not a version"));
        let none = RELEASE.replace("\"tag_name\"", "\"tag\"");
        assert!(parse_release(&none).unwrap_err().contains("tag_name"));
        assert!(parse_release("[1]").is_err());
        assert!(parse_release("{\"message\": \"Not Found\"}").is_err());
        assert!(parse_release(&RELEASE[..RELEASE.len() / 2]).is_err());
    }

    #[test]
    fn the_release_page_is_a_page_on_github() {
        let own = format!("{}/releases/tag/v0.4.0", crate::info_ui::REPOSITORY);
        let page = |url: &str| {
            let text = RELEASE.replace(
                "https://github.com/o/r/releases/tag/v0.4.0",
                &url.replace('\\', "\\\\").replace('"', "\\\""),
            );
            parse_release(&text).unwrap().page
        };
        assert_eq!(
            page("https://github.com/o/r/x?a=1#b"),
            "https://github.com/o/r/x?a=1#b"
        );
        for bad in [
            "file:///C:/Windows/System32/calc.exe",
            "C:\\Windows\\System32\\calc.exe",
            "http://github.com/o/r",
            "https://github.com.example.com/o/r",
            "https://example.com/https://github.com/",
            "https://github.com/o/r\" --x",
            "https://github.com/o/r --x",
            "https://github.com/o/r\nx",
            "https://github.com/o/r\u{e9}",
            "",
        ] {
            assert_eq!(page(bad), own, "{bad:?}");
        }
        let none = RELEASE.replace("\"html_url\"", "\"page\"");
        assert_eq!(parse_release(&none).unwrap().page, own);
        let built = RELEASE.replace("\"v0.4.0\"", "\"v0.4.0+a/../../b\"");
        let built = built.replace("https://github.com/o/r/releases/tag/v0.4.0", "x");
        assert_eq!(parse_release(&built).unwrap().page, own);
    }

    /// A release whose `bomb` holds `10^levels` copies of one string once
    /// its aliases are copied out.
    fn alias_bomb(levels: usize) -> String {
        let mut s = String::from(r#"{"tag_name": "v1.0.0", "assets": [], "a0": &a0 ["x"]"#);
        for i in 1..levels {
            let refs = vec![format!("*a{}", i - 1); 10].join(", ");
            s += &format!(r#", "a{i}": &a{i} [{refs}]"#);
        }
        s + &format!(r#", "bomb": *a{}}}"#, levels - 1)
    }

    #[test]
    fn yaml_beyond_json_is_refused() {
        let err = parse_release(&alias_bomb(6)).unwrap_err();
        assert!(err.contains("'&'"), "{err}");
        for (text, what) in [
            (
                r#"{"tag_name": "v1.0.0", "assets": [], "x": "&a", "y": "*a"}"#,
                "",
            ),
            (
                r#"{"tag_name": "v1.0.0", "assets": [], "x": [1, *a]}"#,
                "'*'",
            ),
            (r#"{"tag_name": "v1.0.0", "assets": !!seq []}"#, "'!'"),
            (r#"{"tag_name": "v1.0.0", "assets": [], 'k': 1}"#, "'\\''"),
            (r#"{"tag_name": "v1.0.0", "assets": []} # c"#, "'#'"),
            (
                r#"{"tag_name": "v1.0.0", "assets": [], a:"b, "x": &a [1], "z": c"}"#,
                "\"a\"",
            ),
            (
                r#"{"tag_name": "v1.0.0", "assets": [], true:"b, "x": &a [1], "z": c"}"#,
                "':'",
            ),
            (r#"{"tag_name": "v1.0.0", "assets": [1 "x]}"#, "'\"'"),
            (r#"{"tag_name": "v1.0.0", "assets": [], "x": - 1}"#, "\"-\""),
            ("---\n{\"tag_name\": \"v1.0.0\", \"assets\": []}", "'-'"),
        ] {
            match parse_release(text) {
                Ok(_) => assert_eq!(what, "", "{text}"),
                Err(e) => assert!(!what.is_empty() && e.contains(what), "{text}: {e}"),
            }
        }
        let ok = r#"{"tag_name":"v1.0.0","assets":[{"size":-1.5e+3,"x":null,"y":true,"z":false}],"a":{}}"#;
        assert!(parse_release(ok).is_ok());
    }

    #[test]
    fn deep_nesting_is_refused() {
        let nested = |depth: usize| {
            let inner = depth - 1;
            format!(
                r#"{{"tag_name": "v1.0.0", "assets": [], "x": {}{}}}"#,
                "[".repeat(inner),
                "]".repeat(inner)
            )
        };
        assert!(parse_release(&nested(MAX_DEPTH)).is_ok());
        let err = parse_release(&nested(MAX_DEPTH + 1)).unwrap_err();
        assert!(err.contains("nested more than 64"), "{err}");

        let mut indented = String::from("\"tag_name\": \"v1.0.0\"\n\"assets\": []\n\"x\":\n");
        for i in 1..100 {
            indented += &format!("{}\"k\":\n", " ".repeat(i));
        }
        indented += &format!("{}1\n", " ".repeat(100));
        let err = parse_release(&indented).unwrap_err();
        assert!(err.contains("'\"'"), "{err}");
        assert!(parse_release("{}\n{}").unwrap_err().contains("'{'"));
        assert!(parse_release("{}}").unwrap_err().contains("'}'"));

        let uploader = RELEASE.replace(
            r#""size": 10,"#,
            r#""size": 10, "uploader": {"login": "u", "id": 1},"#,
        );
        assert_ne!(uploader, RELEASE);
        assert_eq!(parse_release(&uploader).unwrap().version, v(0, 4, 0));
    }

    fn sums_for(files: &[(&str, &[u8])]) -> String {
        files
            .iter()
            .map(|(name, bytes)| format!("{}  {name}\n", hex(&sha256(bytes))))
            .collect()
    }

    #[test]
    fn the_checksum_must_match_its_line() {
        let name = "synergy-middle-v0.4.0-x86_64-linux.tar.gz";
        let sums = sums_for(&[("other.zip", b"zzz"), (name, b"archive")]);
        assert_eq!(verify(b"archive", &sums, name), Ok(()));
        let e = verify(b"archivE", &sums, name).unwrap_err();
        assert!(e.starts_with("checksum mismatch for"), "{e}");
        assert!(e.contains(&hex(&sha256(b"archive"))), "{e}");
        assert_eq!(
            verify(b"archive", &sums, "missing.zip"),
            Err("SHA256SUMS has no line for missing.zip".into())
        );
        let star = format!("{} *{name}\r\n", hex(&sha256(b"archive")));
        assert_eq!(verify(b"archive", &star, name), Ok(()));
        let twice = format!("{sums}{sums}");
        assert!(
            verify(b"archive", &twice, name)
                .unwrap_err()
                .contains("more than once")
        );
        let short = format!("abcd  {name}\n");
        assert!(
            verify(b"archive", &short, name)
                .unwrap_err()
                .contains("not SHA-256")
        );
        let prefix = sums_for(&[(&format!("x{name}"), b"archive")]);
        assert!(
            verify(b"archive", &prefix, name)
                .unwrap_err()
                .contains("no line")
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// A .tar.gz of `entries`; names are written as they are, `..` too.
    fn tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut b = tar::Builder::new(gz);
        for (name, bytes) in entries {
            let mut h = tar::Header::new_gnu();
            let raw = &mut h.as_gnu_mut().unwrap().name;
            raw[..name.len()].copy_from_slice(name.as_bytes());
            h.set_size(bytes.len() as u64);
            h.set_mode(0o755);
            h.set_entry_type(tar::EntryType::Regular);
            h.set_cksum();
            b.append(&h, *bytes).unwrap();
        }
        b.into_inner().unwrap().finish().unwrap()
    }

    fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in entries {
            w.start_file(*name, opts).unwrap();
            w.write_all(bytes).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    const LINUX: &[&str] = &["synergy-middle"];
    const WINDOWS: &[&str] = &["synergy-middle.exe"];
    const MACOS: &[&str] = &["synergy-middle.app", "Contents", "MacOS", "synergy-middle"];

    #[test]
    fn the_binary_comes_out_of_a_tar_gz() {
        let dir = "synergy-middle-v0.4.0-x86_64-linux";
        let a = tar_gz(&[
            (&format!("{dir}/README.md"), b"readme"),
            (&format!("{dir}/synergy-middle"), b"ELF new binary"),
            (&format!("{dir}/contrib/synergy-middle"), b"not this one"),
        ]);
        assert_eq!(binary_from_tar_gz(&a, LINUX).unwrap(), b"ELF new binary");
        assert_eq!(
            binary_from("x.tar.gz", &a, LINUX).unwrap(),
            b"ELF new binary"
        );
        let top = tar_gz(&[("synergy-middle", b"top")]);
        assert_eq!(binary_from_tar_gz(&top, LINUX).unwrap(), b"top");

        let none = tar_gz(&[(&format!("{dir}/install.sh"), b"#!/bin/sh")]);
        assert_eq!(
            binary_from_tar_gz(&none, LINUX),
            Err("the archive has no synergy-middle".into())
        );
        let two = tar_gz(&[("a/synergy-middle", b"1"), ("b/synergy-middle", b"2")]);
        assert!(
            binary_from_tar_gz(&two, LINUX)
                .unwrap_err()
                .contains("more than one")
        );
        let empty = tar_gz(&[("a/synergy-middle", b"")]);
        assert!(
            binary_from_tar_gz(&empty, LINUX)
                .unwrap_err()
                .contains("empty")
        );
        assert!(binary_from_tar_gz(b"not gzip", LINUX).is_err());
    }

    #[test]
    fn paths_out_of_the_folder_refuse_the_archive() {
        for evil in [
            "../synergy-middle",
            "a/../../synergy-middle",
            "/usr/bin/synergy-middle",
            "C:/synergy-middle",
            "..\\synergy-middle",
        ] {
            let a = tar_gz(&[(evil, b"x"), ("d/synergy-middle", b"good")]);
            let e = binary_from_tar_gz(&a, LINUX).unwrap_err();
            assert!(e.contains("unsafe path"), "{evil}: {e}");
            let z = zip_of(&[(evil, b"x"), ("d/synergy-middle.exe", b"good")]);
            match binary_from_zip(&z, WINDOWS) {
                Err(e) => assert!(
                    e.contains("unsafe path") || e.contains("cannot read the archive"),
                    "{evil}: {e}"
                ),
                Ok(b) => panic!("{evil}: read {b:?}"),
            }
        }
    }

    #[test]
    fn the_binary_comes_out_of_a_zip() {
        let dir = "synergy-middle-v0.4.0-x86_64-windows";
        let big = vec![b'M'; 300_000];
        let z = zip_of(&[
            (&format!("{dir}/install.ps1"), b"ps"),
            (&format!("{dir}/synergy-middle.exe"), &big),
        ]);
        assert_eq!(binary_from_zip(&z, WINDOWS).unwrap(), big);
        assert_eq!(binary_from("x.zip", &z, WINDOWS).unwrap(), big);
        assert_eq!(
            binary_from_zip(&z, LINUX),
            Err("the archive has no synergy-middle".into())
        );
        assert!(binary_from("x.7z", &z, WINDOWS).is_err());
        assert!(binary_from_zip(b"PK not really", WINDOWS).is_err());
    }

    #[test]
    fn on_macos_the_binary_is_the_one_in_the_app_bundle() {
        let dir = "synergy-middle-v0.4.0-aarch64-macos";
        let a = tar_gz(&[
            (
                &format!("{dir}/synergy-middle.app/Contents/Info.plist"),
                b"plist",
            ),
            (
                &format!("{dir}/synergy-middle.app/Contents/MacOS/synergy-middle"),
                b"Mach-O",
            ),
            (&format!("{dir}/synergy-middle"), b"not in the bundle"),
        ]);
        assert_eq!(binary_from_tar_gz(&a, MACOS).unwrap(), b"Mach-O");
        let deep = tar_gz(&[("x/y/synergy-middle.app/Contents/MacOS/synergy-middle", b"m")]);
        assert!(
            binary_from_tar_gz(&deep, MACOS)
                .unwrap_err()
                .contains("has no")
        );
    }

    #[test]
    fn the_app_bundle_is_found_from_its_program() {
        assert_eq!(
            app_bundle_of(Path::new(
                "/Users/u/Applications/synergy-middle.app/Contents/MacOS/synergy-middle"
            )),
            Some(PathBuf::from("/Users/u/Applications/synergy-middle.app"))
        );
        assert_eq!(
            app_bundle_of(Path::new("/usr/local/bin/synergy-middle")),
            None
        );
        assert_eq!(
            app_bundle_of(Path::new("/x/plain/Contents/MacOS/synergy-middle")),
            None
        );
    }

    #[test]
    fn on_macos_the_whole_app_bundle_is_replaced() {
        let dir = temp_dir("app");
        let app = dir.join("synergy-middle.app");
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::write(app.join("Contents/MacOS/synergy-middle"), b"old").unwrap();
        std::fs::write(app.join("Contents/Info.plist"), b"0.3.0").unwrap();
        std::fs::write(app.join("Contents/only-in-the-old"), b"x").unwrap();
        let top = "synergy-middle-v0.4.0-aarch64-macos";
        let a = tar_gz(&[
            (
                &format!("{top}/synergy-middle.app/Contents/Info.plist"),
                b"0.4.0",
            ),
            (
                &format!("{top}/synergy-middle.app/Contents/MacOS/synergy-middle"),
                b"new",
            ),
            (
                &format!("{top}/synergy-middle.app/Contents/_CodeSignature/CodeResources"),
                b"seal",
            ),
            (&format!("{top}/install-mac.sh"), b"not in the bundle"),
        ]);
        replace_app(&app, &a).unwrap();
        let read = |p: &str| std::fs::read(app.join(p)).unwrap();
        assert_eq!(read("Contents/MacOS/synergy-middle"), b"new");
        assert_eq!(read("Contents/Info.plist"), b"0.4.0");
        assert_eq!(read("Contents/_CodeSignature/CodeResources"), b"seal");
        assert!(!app.join("Contents/only-in-the-old").exists());
        assert!(!app.join("install-mac.sh").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(app.join("Contents/MacOS/synergy-middle")).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        }
        let mut left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["synergy-middle.app"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_bad_archive_leaves_the_app_bundle_as_it_was() {
        let dir = temp_dir("app-bad");
        let app = dir.join("synergy-middle.app");
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::write(app.join("Contents/MacOS/synergy-middle"), b"old").unwrap();
        let no_program = tar_gz(&[("t/synergy-middle.app/Contents/Info.plist", b"p")]);
        let unsafe_path = tar_gz(&[
            ("t/synergy-middle.app/Contents/MacOS/synergy-middle", b"new"),
            ("t/synergy-middle.app/../../evil", b"x"),
        ]);
        assert!(
            replace_app(&app, &no_program)
                .unwrap_err()
                .contains("has no")
        );
        assert!(
            replace_app(&app, &unsafe_path)
                .unwrap_err()
                .contains("unsafe")
        );
        assert_eq!(
            std::fs::read(app.join("Contents/MacOS/synergy-middle")).unwrap(),
            b"old"
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "synergy-middle-update-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_binary_is_replaced_in_place() {
        let dir = temp_dir("replace");
        let exe = dir.join("synergy-middle");
        std::fs::write(&exe, b"old").unwrap();
        let open = std::fs::File::open(&exe).unwrap();
        replace(&exe, b"new binary", Swap::Rename).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new binary");
        let mut kept = String::new();
        let mut open = open;
        open.read_to_string(&mut kept).unwrap();
        assert_eq!(kept, "old", "the running file stays as it was");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&exe).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["synergy-middle"], "nothing left beside it");

        let win = dir.join("synergy-middle.exe");
        std::fs::write(&win, b"old exe").unwrap();
        replace(&win, b"new exe", Swap::MoveAside).unwrap();
        assert_eq!(std::fs::read(&win).unwrap(), b"new exe");
        assert_eq!(std::fs::read(old_path(&win)).unwrap(), b"old exe");
        replace(&win, b"newer exe", Swap::MoveAside).unwrap();
        assert_eq!(
            std::fs::read(old_path(&win)).unwrap(),
            b"new exe",
            "an old one is replaced"
        );
        remove_old(&win);
        assert!(!old_path(&win).exists());
        remove_old(&win);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_written_stops_the_update() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("readonly");
        let exe = dir.join("synergy-middle");
        std::fs::write(&exe, b"old").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let probe = dir.join("probe");
        let root = std::fs::write(&probe, b"").is_ok();
        let got = replace(&exe, b"new", Swap::Rename);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        if root {
            eprintln!("running as root: the folder is writable anyway");
        } else {
            let e = got.unwrap_err();
            assert!(e.starts_with("cannot write in"), "{e}");
            assert!(e.ends_with("update it the way it was installed"), "{e}");
            assert_eq!(std::fs::read(&exe).unwrap(), b"old");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn requests_are_read_once() {
        let dir = temp_dir("request");
        let path = dir.join(REQUEST_FILE);
        assert_eq!(take_request(&path), None);
        write_request(&path, Request::Install).unwrap();
        assert_eq!(take_request(&path), Some(Ok(Request::Install)));
        assert_eq!(take_request(&path), None, "removed once read");
        write_request(&path, Request::Check).unwrap();
        assert_eq!(take_request(&path), Some(Ok(Request::Check)));
        std::fs::write(&path, "reboot\n").unwrap();
        assert_eq!(take_request(&path), Some(Err("reboot".into())));
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_same_failure_is_logged_once_a_day() {
        let t0 = Instant::now();
        let mut f = FailureLog::default();
        assert!(f.should_log("a", t0));
        assert!(!f.should_log("a", t0 + Duration::from_secs(3600)));
        assert!(f.should_log("b", t0 + Duration::from_secs(3601)));
        assert!(f.should_log("a", t0 + Duration::from_secs(3602)));
        assert!(!f.should_log("a", t0 + SAME_FAILURE_EVERY));
        assert!(f.should_log("a", t0 + Duration::from_secs(3602) + SAME_FAILURE_EVERY));
        f.clear();
        assert!(f.should_log("a", t0 + Duration::from_secs(3603) + SAME_FAILURE_EVERY));
    }
}
