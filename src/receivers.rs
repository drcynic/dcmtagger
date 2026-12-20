use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_CALLING_AE_TITLE: &str = "DCMTAGGER";
const DEFAULT_TIMEOUT_SECS: u64 = 30;
const MAX_AE_TITLE_LEN: usize = 16;

/// Locations of the receiver configuration and of the state file next to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPaths {
    pub config: PathBuf,
    pub state: PathBuf,
}

impl ConfigPaths {
    /// `$DCMTAGGER_CONFIG`, else `$XDG_CONFIG_HOME/dcmtagger/config.toml`, else `~/.config/dcmtagger/config.toml`.
    pub fn from_env() -> Option<Self> {
        Self::resolve(
            std::env::var_os("DCMTAGGER_CONFIG"),
            std::env::var_os("XDG_CONFIG_HOME"),
            std::env::home_dir(),
        )
    }

    fn resolve(config_override: Option<OsString>, xdg_config_home: Option<OsString>, home: Option<PathBuf>) -> Option<Self> {
        let config = match config_override.filter(|path| !path.is_empty()) {
            Some(path) => PathBuf::from(path),
            None => {
                let config_home = xdg_config_home
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .or_else(|| home.map(|home| home.join(".config")))?;
                config_home.join("dcmtagger").join("config.toml")
            }
        };
        Some(Self::for_config(config))
    }

    pub fn for_config(config: PathBuf) -> Self {
        let state = config.parent().unwrap_or(Path::new("")).join("state.toml");
        Self { config, state }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TlsMode {
    #[default]
    Off,
    Tls,
    Mtls,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receiver {
    pub name: String,
    pub ae_title: String,
    pub host: String,
    pub port: u32,
    pub calling_ae_title: Option<String>,
    pub timeout_secs: Option<u64>,
    pub max_pdu: Option<u32>,
    #[serde(default)]
    pub tls: TlsMode,
    pub ca: Option<String>,
    pub cert: Option<String>,
    pub key: Option<String>,
    pub server_name: Option<String>,
}

impl Receiver {
    pub fn calling_ae_title(&self) -> &str {
        self.calling_ae_title.as_deref().unwrap_or(DEFAULT_CALLING_AE_TITLE)
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS))
    }

    /// Valid after `validate`.
    pub fn port(&self) -> u16 {
        u16::try_from(self.port).unwrap_or_default()
    }

    fn validate(&self) -> Result<(), String> {
        validate_ae_title("ae_title", &self.ae_title)?;
        if let Some(calling) = &self.calling_ae_title {
            validate_ae_title("calling_ae_title", calling)?;
        }
        if self.host.trim().is_empty() {
            return Err("host is empty".to_string());
        }
        if !(1..=u32::from(u16::MAX)).contains(&self.port) {
            return Err(format!("port {} is not in 1-65535", self.port));
        }
        if self.timeout_secs == Some(0) {
            return Err("timeout_secs must be at least 1".to_string());
        }
        if self.tls != TlsMode::Off {
            return Err("TLS not supported yet".to_string());
        }
        Ok(())
    }
}

fn validate_ae_title(field: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{field} is empty"));
    }
    if value.chars().count() > MAX_AE_TITLE_LEN {
        return Err(format!("{field} '{value}' is longer than {MAX_AE_TITLE_LEN} characters"));
    }
    if value.chars().any(|c| c == '\\' || c.is_control()) {
        return Err(format!("{field} '{value}' contains a backslash or control character"));
    }
    Ok(())
}

/// The valid receivers of the configuration file and the reasons why the others were left out.
#[derive(Debug, Default, PartialEq)]
pub struct ReceiverConfig {
    pub receivers: Vec<Receiver>,
    pub errors: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    calling_ae_title: Option<String>,
    #[serde(default, rename = "receiver")]
    receivers: Vec<toml::Value>,
}

/// Reads the configuration; a missing file means no receivers.
pub fn load(path: &Path) -> ReceiverConfig {
    match fs::read_to_string(path) {
        Ok(text) => parse(&text, &file_label(path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ReceiverConfig::default(),
        Err(e) => ReceiverConfig {
            receivers: Vec::new(),
            errors: vec![format!("{}: {e}", path.display())],
        },
    }
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}

fn parse(text: &str, label: &str) -> ReceiverConfig {
    let raw: RawConfig = match toml::from_str(text) {
        Ok(raw) => raw,
        Err(e) => {
            let location = e
                .span()
                .map(|span| format!(" line {}", text[..span.start].lines().count().max(1)))
                .unwrap_or_default();
            return ReceiverConfig {
                receivers: Vec::new(),
                errors: vec![format!("{label}{location}: {}", e.message())],
            };
        }
    };
    let mut config = ReceiverConfig::default();
    if let Some(calling) = &raw.calling_ae_title
        && let Err(e) = validate_ae_title("calling_ae_title", calling)
    {
        config.errors.push(format!("{label}: {e}"));
    }
    let default_calling = raw.calling_ae_title.filter(|calling| validate_ae_title("", calling).is_ok());
    let mut names = HashSet::new();
    for (index, value) in raw.receivers.into_iter().enumerate() {
        let name = value.get("name").and_then(|name| name.as_str()).map(str::to_string);
        let context = match &name {
            Some(name) => format!("{label}: receiver '{name}'"),
            None => format!("{label}: receiver {}", index + 1),
        };
        let result = Receiver::deserialize(value)
            .map_err(|e| e.message().to_string())
            .and_then(|receiver| receiver.validate().map(|()| receiver))
            .and_then(|receiver| match names.insert(receiver.name.clone()) {
                true => Ok(receiver),
                false => Err("duplicate name".to_string()),
            });
        match result {
            Ok(mut receiver) => {
                if receiver.calling_ae_title.is_none() {
                    receiver.calling_ae_title = default_calling.clone();
                }
                config.receivers.push(receiver);
            }
            Err(e) => config.errors.push(format!("{context}: {e}")),
        }
    }
    config
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub last_receiver: Option<String>,
}

/// A missing or unreadable state file means no state.
pub fn load_state(path: &Path) -> State {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_default()
}

/// Writes the state atomically (temp file + rename), creating the directory if needed.
pub fn save_state(path: &Path, state: &State) -> Result<()> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let text = toml::to_string(state)?;
    let temp_path = path.with_extension("toml.tmp");
    let written = fs::write(&temp_path, text).and_then(|()| fs::rename(&temp_path, path));
    if written.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    written.with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"
calling_ae_title = "DCMTAGGER"         # default for all receivers

[[receiver]]
name = "Orthanc local"                 # unique, shown in the picker
ae_title = "ORTHANC"                   # called AE
host = "127.0.0.1"
port = 4242
# calling_ae_title = "OTHER"           # optional per-receiver override
# timeout_secs = 30                    # connect/read/write, default 30
# max_pdu = 16384                      # optional
tls = "off"                            # "off" (TLS and mTLS follow later)

[[receiver]]
name = "Archive"
ae_title = "ARCHIVE"
host = "pacs.example.org"
port = 104
calling_ae_title = "OTHER"
timeout_secs = 5
max_pdu = 65536
"#;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dcmtagger-receivers-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn example_config_parses() {
        let config = parse(EXAMPLE, "config.toml");
        assert_eq!(config.errors, Vec::<String>::new());
        let [orthanc, archive] = &config.receivers[..] else {
            panic!("{config:?}")
        };
        assert_eq!(orthanc.name, "Orthanc local");
        assert_eq!(orthanc.calling_ae_title(), "DCMTAGGER");
        assert_eq!(
            (orthanc.ae_title.as_str(), orthanc.host.as_str(), orthanc.port()),
            ("ORTHANC", "127.0.0.1", 4242)
        );
        assert_eq!(orthanc.timeout(), Duration::from_secs(30));
        assert_eq!(orthanc.max_pdu, None);
        assert_eq!(archive.calling_ae_title(), "OTHER");
        assert_eq!(archive.timeout(), Duration::from_secs(5));
        assert_eq!(archive.max_pdu, Some(65536));
    }

    #[test]
    fn readme_example_config_parses() {
        let readme = include_str!("../README.md");
        let start = readme.find("```toml\n").expect("README.md has a TOML example") + "```toml\n".len();
        let end = start + readme[start..].find("```").unwrap();
        let config = parse(&readme[start..end], "README.md");
        assert_eq!(config.errors, Vec::<String>::new());
        assert_eq!(config.receivers.len(), 2);
    }

    #[test]
    fn calling_ae_title_defaults_to_dcmtagger() {
        let config = parse("[[receiver]]\nname = \"a\"\nae_title = \"A\"\nhost = \"h\"\nport = 1\n", "c");
        assert_eq!(config.receivers[0].calling_ae_title(), DEFAULT_CALLING_AE_TITLE);
    }

    fn receiver_toml(name: &str, overrides: &[(&str, &str)]) -> String {
        let mut fields = vec![("ae_title", "\"AE\""), ("host", "\"localhost\""), ("port", "104")];
        for &(key, value) in overrides {
            fields.retain(|&(k, _)| k != key);
            fields.push((key, value));
        }
        let fields: String = fields.iter().map(|(key, value)| format!("{key} = {value}\n")).collect();
        format!("[[receiver]]\nname = \"{name}\"\n{fields}")
    }

    #[test]
    fn invalid_receivers_are_reported_and_left_out() {
        let text = receiver_toml("ok", &[]) + &receiver_toml("bad", &[("ae_title", "\"WAY-TOO-LONG-AE-TITLE\"")]);
        let config = parse(&text, "config.toml");
        assert_eq!(config.receivers.len(), 1);
        assert_eq!(
            config.errors,
            ["config.toml: receiver 'bad': ae_title 'WAY-TOO-LONG-AE-TITLE' is longer than 16 characters"]
        );
    }

    #[test]
    fn validation_errors() {
        let cases = [
            (("port", "0"), "port 0 is not in 1-65535"),
            (("port", "70000"), "port 70000 is not in 1-65535"),
            (("host", "\" \""), "host is empty"),
            (("ae_title", "\"A\\\\B\""), "contains a backslash"),
            (("calling_ae_title", "\"\""), "calling_ae_title is empty"),
            (("tls", "\"tls\""), "TLS not supported yet"),
            (("tls", "\"mtls\""), "TLS not supported yet"),
            (("tls", "\"ssl\""), "unknown variant `ssl`"),
            (("prot", "1"), "unknown field `prot`"),
            (("timeout_secs", "0"), "timeout_secs must be at least 1"),
        ];
        for (field, expected) in cases {
            let config = parse(&(receiver_toml("ok", &[]) + &receiver_toml("bad", &[field])), "config.toml");
            assert_eq!(config.receivers.len(), 1, "{field:?}: {config:?}");
            assert_eq!(config.errors.len(), 1, "{field:?}: {config:?}");
            assert!(
                config.errors[0].starts_with("config.toml: receiver 'bad': ") && config.errors[0].contains(expected),
                "{field:?}: {:?}",
                config.errors
            );
        }
    }

    #[test]
    fn duplicate_names_are_rejected() {
        let config = parse(&(receiver_toml("same", &[]) + &receiver_toml("same", &[])), "config.toml");
        assert_eq!(config.receivers.len(), 1);
        assert_eq!(config.errors, ["config.toml: receiver 'same': duplicate name"]);
    }

    #[test]
    fn syntax_error_reports_the_line() {
        let config = parse("calling_ae_title = \"X\"\n\n[[receiver]\n", "config.toml");
        assert!(config.receivers.is_empty());
        assert_eq!(config.errors.len(), 1);
        assert!(config.errors[0].starts_with("config.toml line 3: "), "{:?}", config.errors);
    }

    #[test]
    fn missing_file_means_no_receivers() {
        let dir = temp_dir("missing");
        assert_eq!(load(&dir.join("config.toml")), ReceiverConfig::default());
    }

    #[test]
    fn load_reads_the_file() {
        let dir = temp_dir("load");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        fs::write(&path, EXAMPLE).unwrap();
        assert_eq!(load(&path).receivers.len(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn config_paths_follow_override_xdg_and_home() {
        let home = Some(PathBuf::from("/home/u"));
        let paths = ConfigPaths::resolve(None, None, home.clone()).unwrap();
        assert_eq!(paths.config, Path::new("/home/u/.config/dcmtagger/config.toml"));
        assert_eq!(paths.state, Path::new("/home/u/.config/dcmtagger/state.toml"));

        let paths = ConfigPaths::resolve(None, Some("/xdg".into()), home.clone()).unwrap();
        assert_eq!(paths.config, Path::new("/xdg/dcmtagger/config.toml"));
        assert_eq!(paths.state, Path::new("/xdg/dcmtagger/state.toml"));

        let paths = ConfigPaths::resolve(None, Some("relative".into()), home.clone()).unwrap();
        assert_eq!(paths.config, Path::new("/home/u/.config/dcmtagger/config.toml"));

        let paths = ConfigPaths::resolve(Some("/etc/my.toml".into()), Some("/xdg".into()), home.clone()).unwrap();
        assert_eq!(paths.config, Path::new("/etc/my.toml"));
        assert_eq!(paths.state, Path::new("/etc/state.toml"));

        let paths = ConfigPaths::resolve(Some("".into()), None, home).unwrap();
        assert_eq!(paths.config, Path::new("/home/u/.config/dcmtagger/config.toml"));

        assert_eq!(ConfigPaths::resolve(None, None, None), None);
    }

    #[test]
    fn state_round_trip_creates_the_directory() {
        let dir = temp_dir("state");
        let path = dir.join("sub").join("state.toml");
        assert_eq!(load_state(&path), State::default());
        let state = State {
            last_receiver: Some("Orthanc \"local\"".to_string()),
        };
        save_state(&path, &state).unwrap();
        assert_eq!(load_state(&path), state);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unreadable_state_is_ignored() {
        let dir = temp_dir("bad-state");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.toml");
        fs::write(&path, "last_receiver = [").unwrap();
        assert_eq!(load_state(&path), State::default());
        fs::remove_dir_all(&dir).unwrap();
    }
}
