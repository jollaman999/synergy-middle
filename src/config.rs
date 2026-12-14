//! YAML configuration file.
//!
//! Every key is optional and mirrors a command line option. Values from the
//! command line win over the file, and the file wins over built-in defaults.

use std::path::{Path, PathBuf};

use yaml_rust2::{Yaml, YamlLoader};

pub const KEYS: [&str; 8] = [
    "listen",
    "upstream",
    "mode",
    "interval_ms",
    "min_ms",
    "max_ms",
    "client_process",
    "compositor",
];

#[derive(Debug, Default, PartialEq)]
pub struct FileConfig {
    pub listen: Option<String>,
    pub upstream: Option<String>,
    pub mode: Option<String>,
    pub interval_ms: Option<f64>,
    pub min_ms: Option<f64>,
    pub max_ms: Option<f64>,
    pub client_process: Option<String>,
    pub compositor: Option<String>,
}

/// `$XDG_CONFIG_HOME/synergy-middle/config.yaml`, or the same under
/// `~/.config`.
pub fn default_path() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
    };
    Some(base.join("synergy-middle").join("config.yaml"))
}

pub fn load(path: &Path) -> Result<FileConfig, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    parse(&text).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn parse(text: &str) -> Result<FileConfig, String> {
    let docs = YamlLoader::load_from_str(text).map_err(|e| e.to_string())?;
    let mut cfg = FileConfig::default();
    let map = match docs.into_iter().next() {
        None | Some(Yaml::Null) => return Ok(cfg),
        Some(Yaml::Hash(map)) => map,
        Some(_) => return Err("the top level must be a mapping of key: value".into()),
    };
    for (key, value) in map {
        let key = match key {
            Yaml::String(k) => k,
            other => return Err(format!("key {other:?} is not a name")),
        };
        if matches!(value, Yaml::Null) {
            continue;
        }
        match key.as_str() {
            "listen" => cfg.listen = Some(text_value(&key, value)?),
            "upstream" => cfg.upstream = Some(text_value(&key, value)?),
            "mode" => cfg.mode = Some(text_value(&key, value)?),
            "interval_ms" => cfg.interval_ms = Some(number_value(&key, value)?),
            "min_ms" => cfg.min_ms = Some(number_value(&key, value)?),
            "max_ms" => cfg.max_ms = Some(number_value(&key, value)?),
            "client_process" => cfg.client_process = Some(text_value(&key, value)?),
            "compositor" => cfg.compositor = Some(text_value(&key, value)?),
            _ => {
                return Err(format!(
                    "unknown key \"{key}\" (known keys: {})",
                    KEYS.join(", ")
                ));
            }
        }
    }
    Ok(cfg)
}

fn text_value(key: &str, value: Yaml) -> Result<String, String> {
    match value {
        Yaml::String(s) => Ok(s),
        other => Err(format!("\"{key}\" must be text, got {other:?}")),
    }
}

fn number_value(key: &str, value: Yaml) -> Result<f64, String> {
    match value {
        Yaml::Integer(n) => Ok(n as f64),
        Yaml::Real(ref s) => s
            .parse()
            .map_err(|_| format!("\"{key}\" must be a number, got {s}")),
        other => Err(format!("\"{key}\" must be a number, got {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_key() {
        let cfg = parse(
            "# comment\n\
             upstream: 192.0.2.10:24800\n\
             listen: \"127.0.0.1:24801\"\n\
             mode: fixed\n\
             interval_ms: 2.5\n\
             min_ms: 1\n\
             max_ms: 8\n\
             client_process: synergy-core\n\
             compositor: kwin_wayland\n",
        )
        .unwrap();
        assert_eq!(
            cfg,
            FileConfig {
                listen: Some("127.0.0.1:24801".into()),
                upstream: Some("192.0.2.10:24800".into()),
                mode: Some("fixed".into()),
                interval_ms: Some(2.5),
                min_ms: Some(1.0),
                max_ms: Some(8.0),
                client_process: Some("synergy-core".into()),
                compositor: Some("kwin_wayland".into()),
            }
        );
    }

    #[test]
    fn empty_file_and_empty_values_are_fine() {
        assert_eq!(parse("").unwrap(), FileConfig::default());
        assert_eq!(parse("# nothing\n").unwrap(), FileConfig::default());
        assert_eq!(parse("mode:\n").unwrap(), FileConfig::default());
    }

    #[test]
    fn rejects_typos_and_wrong_types() {
        let e = parse("upsteam: 192.0.2.10:24800\n").unwrap_err();
        assert!(e.contains("unknown key \"upsteam\""), "{e}");
        let e = parse("interval_ms: fast\n").unwrap_err();
        assert!(e.contains("\"interval_ms\" must be a number"), "{e}");
        let e = parse("mode: 3\n").unwrap_err();
        assert!(e.contains("\"mode\" must be text"), "{e}");
        assert!(parse("- a\n- b\n").is_err());
    }

    #[test]
    fn syntax_errors_name_the_line() {
        let e = parse("upstream: 192.0.2.10:24800\nmode: [fixed\n").unwrap_err();
        assert!(e.contains("line"), "{e}");
    }
}
