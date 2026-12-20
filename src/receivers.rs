use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use serde::{Deserialize, Serialize};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, Value};

pub const DEFAULT_CALLING_AE_TITLE: &str = "DCMTAGGER";
const DEFAULT_TIMEOUT_SECS: u64 = 30;
pub const DEFAULT_PORT: u16 = 11112;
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

impl TlsMode {
    pub const ALL: [TlsMode; 3] = [TlsMode::Off, TlsMode::Tls, TlsMode::Mtls];

    pub fn as_str(self) -> &'static str {
        match self {
            TlsMode::Off => "off",
            TlsMode::Tls => "tls",
            TlsMode::Mtls => "mtls",
        }
    }

    pub fn badge(self) -> Option<&'static str> {
        match self {
            TlsMode::Off => None,
            TlsMode::Tls => Some("TLS"),
            TlsMode::Mtls => Some("mTLS"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receiver {
    pub name: String,
    pub ae_title: String,
    pub host: String,
    #[serde(default = "default_port")]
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
    /// The file-wide `calling_ae_title`, used if the receiver has none of its own.
    #[serde(skip)]
    pub default_calling_ae_title: Option<String>,
    /// Base for relative certificate paths: the directory of the configuration file.
    #[serde(skip)]
    pub config_dir: PathBuf,
}

fn default_port() -> u32 {
    u32::from(DEFAULT_PORT)
}

impl Receiver {
    pub fn calling_ae_title(&self) -> &str {
        self.calling_ae_title
            .as_deref()
            .or(self.default_calling_ae_title.as_deref())
            .unwrap_or(DEFAULT_CALLING_AE_TITLE)
    }

    /// TLS verification name: `server_name`, else `host`.
    pub fn server_name(&self) -> &str {
        self.server_name.as_deref().unwrap_or(&self.host)
    }

    /// Expands a leading `~` and resolves relative paths against the directory of the configuration file.
    pub fn resolve_path(&self, path: &str) -> PathBuf {
        self.config_dir.join(expand_tilde(path, std::env::home_dir()))
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS))
    }

    /// Valid after `validate`.
    pub fn port(&self) -> u16 {
        u16::try_from(self.port).unwrap_or_default()
    }

    pub fn validate(&self) -> Result<(), String> {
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
        if self.tls == TlsMode::Off {
            return Ok(());
        }
        let server_name = self.server_name();
        if ServerName::try_from(server_name).is_err() {
            return Err(format!("server name '{server_name}' is not a valid DNS name or IP address"));
        }
        self.check_file("ca", &self.ca)?;
        if self.tls == TlsMode::Mtls {
            self.check_file("cert", &self.cert)?;
            self.check_file("key", &self.key)?;
        }
        Ok(())
    }

    fn check_file(&self, field: &str, path: &Option<String>) -> Result<(), String> {
        let Some(path) = path.as_deref().filter(|path| !path.trim().is_empty()) else {
            return Err(format!("{field} is required for tls = \"{}\"", self.tls.as_str()));
        };
        let resolved = self.resolve_path(path);
        if !resolved.is_file() {
            return Err(format!("{field} file {} not found", resolved.display()));
        }
        Ok(())
    }

    fn required_path(&self, field: &str, path: &Option<String>) -> Result<PathBuf> {
        match path.as_deref().filter(|path| !path.trim().is_empty()) {
            Some(path) => Ok(self.resolve_path(path)),
            None => bail!("{field} is required for tls = \"{}\"", self.tls.as_str()),
        }
    }

    /// Client config trusting only the `ca` file, with the client certificate for mTLS; built with the `aws-lc-rs`
    /// provider so that no process-wide default provider is needed.
    pub fn tls_client_config(&self) -> Result<Arc<rustls::ClientConfig>> {
        let ca_path = self.required_path("ca", &self.ca)?;
        let ca_certs = read_certificates(&ca_path).with_context(|| format!("CA file {}", ca_path.display()))?;
        let mut roots = rustls::RootCertStore::empty();
        for cert in ca_certs {
            roots.add(cert).with_context(|| format!("CA file {}", ca_path.display()))?;
        }
        let builder = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots);
        let config = match self.tls {
            TlsMode::Mtls => {
                let cert_path = self.required_path("cert", &self.cert)?;
                let key_path = self.required_path("key", &self.key)?;
                let certs = read_certificates(&cert_path).with_context(|| format!("cert file {}", cert_path.display()))?;
                let key = PrivateKeyDer::from_pem_file(&key_path)
                    .map_err(|e| anyhow::anyhow!("{e}"))
                    .with_context(|| format!("key file {}: no usable unencrypted private key", key_path.display()))?;
                builder.with_client_auth_cert(certs, key).context("client certificate")?
            }
            _ => builder.with_no_client_auth(),
        };
        Ok(Arc::new(config))
    }
}

fn read_certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let certs = CertificateDer::pem_file_iter(path)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if certs.is_empty() {
        bail!("no PEM certificate found");
    }
    Ok(certs)
}

fn expand_tilde(path: &str, home: Option<PathBuf>) -> PathBuf {
    match (path.strip_prefix('~'), home) {
        (Some(""), Some(home)) => home,
        (Some(rest), Some(home)) if rest.starts_with(['/', std::path::MAIN_SEPARATOR]) => home.join(&rest[1..]),
        _ => PathBuf::from(path),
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
    /// The file-wide default calling AE title.
    pub calling_ae_title: Option<String>,
    pub dir: PathBuf,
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
    let dir = config_dir(path);
    match fs::read_to_string(path) {
        Ok(text) => parse(&text, &file_label(path), dir),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ReceiverConfig { dir, ..Default::default() },
        Err(e) => ReceiverConfig {
            errors: vec![format!("{}: {e}", path.display())],
            dir,
            ..Default::default()
        },
    }
}

fn config_dir(path: &Path) -> PathBuf {
    path.parent().map(Path::to_path_buf).unwrap_or_default()
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}

fn parse(text: &str, label: &str, dir: PathBuf) -> ReceiverConfig {
    let mut config = ReceiverConfig { dir, ..Default::default() };
    let raw: RawConfig = match toml::from_str(text) {
        Ok(raw) => raw,
        Err(e) => {
            let location = e
                .span()
                .map(|span| format!(" line {}", text[..span.start].lines().count().max(1)))
                .unwrap_or_default();
            config.errors.push(format!("{label}{location}: {}", e.message()));
            return config;
        }
    };
    if let Some(calling) = &raw.calling_ae_title
        && let Err(e) = validate_ae_title("calling_ae_title", calling)
    {
        config.errors.push(format!("{label}: {e}"));
    }
    config.calling_ae_title = raw.calling_ae_title.filter(|calling| validate_ae_title("", calling).is_ok());
    let mut names = HashSet::new();
    for (index, value) in raw.receivers.into_iter().enumerate() {
        let name = value.get("name").and_then(|name| name.as_str()).map(str::to_string);
        let context = match &name {
            Some(name) => format!("{label}: receiver '{name}'"),
            None => format!("{label}: receiver {}", index + 1),
        };
        let result = Receiver::deserialize(value)
            .map_err(|e| e.message().to_string())
            .map(|receiver| config.adopt(receiver))
            .and_then(|receiver| receiver.validate().map(|()| receiver))
            .and_then(|receiver| match names.insert(receiver.name.clone()) {
                true => Ok(receiver),
                false => Err("duplicate name".to_string()),
            });
        match result {
            Ok(receiver) => config.receivers.push(receiver),
            Err(e) => config.errors.push(format!("{context}: {e}")),
        }
    }
    config
}

impl ReceiverConfig {
    /// Sets the file-wide defaults on a receiver of this file.
    pub fn adopt(&self, mut receiver: Receiver) -> Receiver {
        receiver.default_calling_ae_title = self.calling_ae_title.clone();
        receiver.config_dir = self.dir.clone();
        receiver
    }
}

/// Adds (`original` = `None`), replaces or deletes (`receiver` = `None`) one receiver in the configuration file.
/// Edits the document in place, so comments and formatting of everything else are kept.
pub fn save_receiver(path: &Path, original: Option<&str>, receiver: Option<&Receiver>) -> Result<()> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let label = file_label(path);
    let mut doc: DocumentMut = text.parse().with_context(|| format!("cannot update {label}, fix it by hand"))?;
    let tables = match doc.entry("receiver").or_insert_with(|| Item::ArrayOfTables(ArrayOfTables::new())) {
        Item::ArrayOfTables(tables) => tables,
        _ => bail!("cannot update {label}: 'receiver' is not a list of [[receiver]] tables"),
    };
    let position = |name: &str| {
        tables
            .iter()
            .position(|table| table.get("name").and_then(Item::as_str) == Some(name))
    };
    let index = match original {
        Some(original) => Some(position(original).with_context(|| format!("receiver '{original}' is no longer in {label}"))?),
        None => None,
    };
    if let Some(receiver) = receiver
        && original != Some(receiver.name.as_str())
        && position(&receiver.name).is_some()
    {
        bail!("{label} already has a receiver '{}'", receiver.name);
    }
    match (index, receiver) {
        (Some(index), Some(receiver)) => update_table(tables.get_mut(index).context("receiver index")?, receiver),
        (Some(index), None) => {
            tables.remove(index);
        }
        (None, Some(receiver)) => {
            let mut table = Table::new();
            update_table(&mut table, receiver);
            tables.push(table);
        }
        (None, None) => {}
    }
    write_atomic(path, &doc.to_string())
}

fn update_table(table: &mut Table, receiver: &Receiver) {
    let string = |value: &Option<String>| value.as_deref().map(Value::from);
    let integer = |value: Option<u64>| value.and_then(|value| i64::try_from(value).ok()).map(Value::from);
    set_value(table, "name", Some(receiver.name.as_str().into()));
    set_value(table, "ae_title", Some(receiver.ae_title.as_str().into()));
    set_value(table, "host", Some(receiver.host.as_str().into()));
    set_value(table, "port", integer(Some(u64::from(receiver.port))));
    set_value(table, "calling_ae_title", string(&receiver.calling_ae_title));
    set_value(table, "timeout_secs", integer(receiver.timeout_secs));
    set_value(table, "max_pdu", integer(receiver.max_pdu.map(u64::from)));
    let keep_explicit_off = table.get("tls").and_then(Item::as_str) == Some(TlsMode::Off.as_str());
    let tls = (receiver.tls != TlsMode::Off || keep_explicit_off).then(|| receiver.tls.as_str().into());
    set_value(table, "tls", tls);
    set_value(table, "ca", string(&receiver.ca));
    set_value(table, "cert", string(&receiver.cert));
    set_value(table, "key", string(&receiver.key));
    set_value(table, "server_name", string(&receiver.server_name));
}

/// Leaves an unchanged value alone so that its trailing comment survives.
fn set_value(table: &mut Table, key: &str, value: Option<Value>) {
    let Some(value) = value else {
        table.remove(key);
        return;
    };
    let unchanged = match (table.get(key).and_then(Item::as_value), &value) {
        (Some(Value::String(old)), Value::String(new)) => old.value() == new.value(),
        (Some(Value::Integer(old)), Value::Integer(new)) => old.value() == new.value(),
        _ => false,
    };
    if !unchanged {
        table.insert(key, Item::Value(value));
    }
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

pub fn save_state(path: &Path, state: &State) -> Result<()> {
    write_atomic(path, &toml::to_string(state)?)
}

/// Writes via a temp file + rename, creating the directory if needed; a symlink is replaced at its target.
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let path = &fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let mut temp_name = path.file_name().map(OsString::from).unwrap_or_default();
    temp_name.push(".tmp");
    let temp_path = path.with_file_name(temp_name);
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

    fn parse(text: &str, label: &str) -> ReceiverConfig {
        super::parse(text, label, PathBuf::new())
    }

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

    /// The certificate paths of the example point to empty files in a temp dir instead of `~/certs`.
    #[test]
    fn readme_example_config_parses() {
        let readme = include_str!("../README.md");
        let start = readme.find("```toml\n").expect("README.md has a TOML example") + "```toml\n".len();
        let end = start + readme[start..].find("```").unwrap();
        let dir = temp_dir("readme");
        fs::create_dir_all(dir.join("certs")).unwrap();
        for file in ["ca.pem", "client.pem", "client.key.pem"] {
            fs::write(dir.join("certs").join(file), "").unwrap();
        }
        let example = readme[start..end].replace("\"~/", &format!("\"{}/", dir.display()));
        let config = parse(&example, "README.md");
        assert_eq!(config.errors, Vec::<String>::new());
        let modes: Vec<TlsMode> = config.receivers.iter().map(|receiver| receiver.tls).collect();
        assert_eq!(modes, [TlsMode::Off, TlsMode::Tls, TlsMode::Mtls]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn port_defaults_to_11112() {
        let config = parse("[[receiver]]\nname = \"a\"\nae_title = \"A\"\nhost = \"h\"\n", "c");
        assert_eq!((config.errors, config.receivers[0].port()), (Vec::<String>::new(), 11112));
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
            (("tls", "\"tls\""), "ca is required for tls = \"tls\""),
            (("tls", "\"mtls\""), "ca is required for tls = \"mtls\""),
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
        let config = load(&dir.join("config.toml"));
        assert_eq!((config.receivers, config.errors), (Vec::new(), Vec::new()));
        assert_eq!(config.dir, dir);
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

    #[test]
    fn tilde_is_expanded_with_the_home_directory() {
        let home = Some(PathBuf::from("/home/u"));
        assert_eq!(expand_tilde("~", home.clone()), Path::new("/home/u"));
        assert_eq!(expand_tilde("~/certs/ca.pem", home.clone()), Path::new("/home/u/certs/ca.pem"));
        assert_eq!(expand_tilde("~other/ca.pem", home.clone()), Path::new("~other/ca.pem"));
        assert_eq!(expand_tilde("/abs/ca.pem", home), Path::new("/abs/ca.pem"));
        assert_eq!(expand_tilde("~/ca.pem", None), Path::new("~/ca.pem"));
    }

    #[test]
    fn tls_paths_must_exist_and_relative_ones_follow_the_config_dir() {
        let dir = temp_dir("tls-paths");
        fs::create_dir_all(dir.join("certs")).unwrap();
        for file in ["ca.pem", "client.pem", "client.key"] {
            fs::write(dir.join("certs").join(file), "").unwrap();
        }
        let tls = [("tls", "\"tls\""), ("ca", "\"certs/ca.pem\"")];
        let mtls = [
            ("tls", "\"mtls\""),
            ("ca", "\"certs/ca.pem\""),
            ("cert", "\"certs/client.pem\""),
            ("key", "\"certs/client.key\""),
        ];
        let text = receiver_toml("tls", &tls) + &receiver_toml("mtls", &mtls);
        let config = super::parse(&text, "config.toml", dir.clone());
        assert_eq!(config.errors, Vec::<String>::new());
        assert_eq!(config.receivers[1].resolve_path("certs/ca.pem"), dir.join("certs/ca.pem"));

        let cases: [(&[(&str, &str)], String); 4] = [
            (
                &[("tls", "\"mtls\""), ("ca", "\"certs/ca.pem\"")],
                "cert is required for tls = \"mtls\"".to_string(),
            ),
            (
                &[
                    ("tls", "\"mtls\""),
                    ("ca", "\"certs/ca.pem\""),
                    ("cert", "\"certs/client.pem\""),
                    ("key", "\"nope.key\""),
                ],
                format!("key file {} not found", dir.join("nope.key").display()),
            ),
            (
                &[("tls", "\"tls\""), ("ca", "\"  \"")],
                "ca is required for tls = \"tls\"".to_string(),
            ),
            (
                &[("tls", "\"tls\""), ("ca", "\"certs/ca.pem\""), ("server_name", "\"bad name!\"")],
                "server name 'bad name!' is not a valid DNS name or IP address".to_string(),
            ),
        ];
        for (fields, expected) in cases {
            let config = super::parse(&receiver_toml("bad", fields), "config.toml", dir.clone());
            assert_eq!(config.errors, [format!("config.toml: receiver 'bad': {expected}")]);
        }
        let off_with_paths = receiver_toml("off", &[("ca", "\"missing.pem\"")]);
        assert_eq!(super::parse(&off_with_paths, "c", dir.clone()).errors, Vec::<String>::new());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tls_client_config_reports_unusable_files() {
        let dir = temp_dir("tls-files");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("empty.pem"), "no pem here").unwrap();
        let receiver = Receiver {
            tls: TlsMode::Tls,
            ca: Some(dir.join("missing.pem").display().to_string()),
            ..Default::default()
        };
        let error = format!("{:#}", receiver.tls_client_config().unwrap_err());
        assert!(
            error.starts_with(&format!("CA file {}", dir.join("missing.pem").display())),
            "{error}"
        );
        let receiver = Receiver {
            ca: Some(dir.join("empty.pem").display().to_string()),
            ..receiver
        };
        let error = format!("{:#}", receiver.tls_client_config().unwrap_err());
        assert!(error.ends_with("no PEM certificate found"), "{error}");
        fs::remove_dir_all(&dir).unwrap();
    }

    fn sample(name: &str) -> Receiver {
        Receiver {
            name: name.to_string(),
            ae_title: "AE".to_string(),
            host: "localhost".to_string(),
            port: 104,
            ..Default::default()
        }
    }

    #[test]
    fn save_receiver_creates_the_file_and_round_trips() {
        let dir = temp_dir("save-new");
        let path = dir.join("sub").join("config.toml");
        let mut receiver = sample("Orthanc \"local\"");
        receiver.calling_ae_title = Some("ME".to_string());
        receiver.timeout_secs = Some(5);
        save_receiver(&path, None, Some(&receiver)).unwrap();
        let config = load(&path);
        assert_eq!(config.errors, Vec::<String>::new());
        assert_eq!(config.receivers, [config.adopt(receiver.clone())]);
        assert!(!fs::read_to_string(&path).unwrap().contains("tls"));

        save_receiver(&path, None, Some(&sample("Second"))).unwrap();
        let names: Vec<String> = load(&path).receivers.into_iter().map(|receiver| receiver.name).collect();
        assert_eq!(names, ["Orthanc \"local\"", "Second"]);
        assert!(!dir.join("sub").join("config.toml.tmp").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_receiver_keeps_comments_and_other_receivers() {
        let dir = temp_dir("save-edit");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        fs::write(&path, EXAMPLE).unwrap();
        let config = load(&path);
        let mut edited = config.receivers[0].clone();
        edited.name = "Orthanc".to_string();
        edited.port = 4343;
        save_receiver(&path, Some("Orthanc local"), Some(&edited)).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        for kept in [
            "calling_ae_title = \"DCMTAGGER\"         # default for all receivers",
            "ae_title = \"ORTHANC\"                   # called AE",
            "# timeout_secs = 30                    # connect/read/write, default 30",
            "tls = \"off\"                            # \"off\"",
            "calling_ae_title = \"OTHER\"",
        ] {
            assert!(text.contains(kept), "{kept:?} missing in\n{text}");
        }
        assert!(text.contains("port = 4343") && text.contains("name = \"Orthanc\""), "{text}");
        let config = load(&path);
        assert_eq!(config.receivers[0], edited);
        assert_eq!(config.receivers[0].calling_ae_title(), "DCMTAGGER");
        assert_eq!(config.receivers[1].name, "Archive");

        save_receiver(&path, Some("Archive"), None).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("Archive") && text.contains("# default for all receivers"), "{text}");
        assert_eq!(load(&path).receivers.len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_receiver_refuses_conflicts_and_broken_files() {
        let dir = temp_dir("save-errors");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let invalid = receiver_toml("Invalid", &[("port", "0")]);
        fs::write(&path, receiver_toml("A", &[]) + &invalid).unwrap();
        let error = save_receiver(&path, None, Some(&sample("Invalid"))).unwrap_err();
        assert_eq!(format!("{error:#}"), "config.toml already has a receiver 'Invalid'");
        let error = save_receiver(&path, Some("A"), Some(&sample("Invalid"))).unwrap_err();
        assert_eq!(format!("{error:#}"), "config.toml already has a receiver 'Invalid'");
        let error = save_receiver(&path, Some("Gone"), None).unwrap_err();
        assert_eq!(format!("{error:#}"), "receiver 'Gone' is no longer in config.toml");

        fs::write(&path, "receiver = 1\n").unwrap();
        let error = save_receiver(&path, None, Some(&sample("B"))).unwrap_err();
        assert!(format!("{error:#}").contains("not a list of [[receiver]] tables"), "{error:#}");
        fs::write(&path, "[[receiver]\n").unwrap();
        let error = save_receiver(&path, None, Some(&sample("B"))).unwrap_err();
        assert!(
            format!("{error:#}").starts_with("cannot update config.toml, fix it by hand"),
            "{error:#}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "[[receiver]\n");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn save_receiver_writes_through_a_symlink() {
        let dir = temp_dir("save-symlink");
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("real.toml");
        fs::write(&target, "").unwrap();
        let link = dir.join("config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        save_receiver(&link, None, Some(&sample("A"))).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(load(&target).receivers.len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }
}
