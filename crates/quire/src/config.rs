use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use oc_kit::config::OcConfig;
use serde::Deserialize;
use url::Url;

use crate::error::Error;

pub const APP: &str = "quire";

/// The top-level TOML keys (`public_url`, `bind`, `data_dir`, `[auth]`, …) are oc-kit's, kept whole in
/// `kit` for the kit's wiring; quire's own settings live under `[app]`.
#[derive(Debug, Clone)]
pub struct Config {
    pub public_url: Url,
    pub bind: SocketAddr,
    pub data_dir: PathBuf,
    pub gateway: GatewayConfig,
    pub templates_dir: Option<PathBuf>,
    pub ntp_hosts: Vec<String>,
    pub captive_portal_url: Option<Url>,
    pub kit: OcConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    pub public_url: Url,
    pub admin_url: Url,
    #[serde(default = "default_database")]
    pub database: String,
    /// Basic auth for the admin API, only for a backend that has it; rosmar has none.
    #[serde(default)]
    pub admin_credential_file: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppSettings {
    gateway: GatewayConfig,
    #[serde(default)]
    templates_dir: Option<PathBuf>,
    #[serde(default = "default_ntp_hosts")]
    ntp_hosts: Vec<String>,
    #[serde(default)]
    captive_portal_url: Option<Url>,
}

fn default_database() -> String {
    "neocloud".into()
}

fn default_ntp_hosts() -> Vec<String> {
    ["ptbtime1.ptb.de", "ptbtime2.ptb.de", "ptbtime3.ptb.de"].map(String::from).to_vec()
}

/// Reads the TOML file, then `QUIRE__SECTION__KEY` environment overrides, and validates the result.
pub fn load(path: &Path) -> Result<Config, Error> {
    let cfg = Config::from_kit(oc_kit::config::load(APP, Some(path))?)?;
    cfg.validate()?;
    Ok(cfg)
}

/// Like [`load`], but unreadable secret files are not an error; for `check-config`.
pub fn load_for_check(path: &Path) -> Result<Config, Error> {
    let cfg = Config::from_kit(oc_kit::config::load_for_check(APP, Some(path))?)?;
    cfg.validate()?;
    Ok(cfg)
}

impl Config {
    fn from_kit(kit: OcConfig) -> Result<Self, Error> {
        let public_url = kit
            .public_url
            .clone()
            .ok_or_else(|| Error::Config("Set public_url to the https address the tablet reaches.".into()))?;
        let app: AppSettings = match &kit.app {
            Some(v) => v.deserialize(),
            None => Err(figment::Error::from("missing field `gateway`".to_owned())),
        }
        .map_err(|e| {
            Error::Config(format!("Invalid [app] configuration ([app.gateway] needs public_url and admin_url): {e}."))
        })?;
        let mut cfg = Self {
            bind: kit.bind,
            data_dir: kit.data_dir(APP),
            gateway: app.gateway,
            templates_dir: app.templates_dir,
            ntp_hosts: app.ntp_hosts,
            captive_portal_url: app.captive_portal_url,
            public_url,
            kit,
        };
        if cfg.captive_portal_url.is_none() {
            cfg.captive_portal_url = Url::parse(&format!("{}/generate_204", cfg.base())).ok();
        }
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), Error> {
        let u = &self.public_url;
        if u.scheme() != "https" || !is_origin(u) {
            return Err(Error::Config(format!(
                "public_url must be an https origin without user, path, query or fragment, such as https://quire.example.org; got {u}."
            )));
        }
        for (name, u) in [("public_url", &self.gateway.public_url), ("admin_url", &self.gateway.admin_url)] {
            if u.scheme() != "http" || !is_origin(u) || !is_loopback(u) {
                return Err(Error::Config(format!(
                    "[app.gateway] {name} must be http on 127.0.0.1, ::1 or localhost without a path, such as http://127.0.0.1:4985; got {u}."
                )));
            }
        }
        let db = &self.gateway.database;
        let valid_db = db.len() <= 64
            && db.starts_with(|c: char| c.is_ascii_lowercase())
            && db.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
        if !valid_db {
            return Err(Error::Config(format!(
                "[app.gateway] database must be lowercase letters, digits, _ or -, starting with a letter; got {db:?}."
            )));
        }
        if let Some(h) = self.ntp_hosts.iter().find(|h| h.is_empty() || h.contains(['/', ' ', '\t'])) {
            return Err(Error::Config(format!("[app] ntp_hosts entries must be bare host names; got {h:?}.")));
        }
        if let Some(u) = &self.captive_portal_url
            && !matches!(u.scheme(), "http" | "https")
        {
            return Err(Error::Config(format!("[app] captive_portal_url must be http or https; got {u}.")));
        }
        Ok(())
    }

    /// `https://host[:port]`, no trailing slash.
    pub fn base(&self) -> String {
        self.public_url.origin().ascii_serialization()
    }

    /// `wss://host[:port]`, no trailing slash.
    pub fn wss_base(&self) -> String {
        let base = self.base();
        match base.strip_prefix("https://") {
            Some(rest) => format!("wss://{rest}"),
            None => base,
        }
    }
}

fn is_origin(u: &Url) -> bool {
    u.has_host()
        && u.username().is_empty()
        && u.password().is_none()
        && u.path() == "/"
        && u.query().is_none()
        && u.fragment().is_none()
}

fn is_loopback(u: &Url) -> bool {
    match u.host() {
        Some(url::Host::Domain(d)) => d == "localhost",
        Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip) == IpAddr::from([127, 0, 0, 1]),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use figment::Figment;
    use figment::providers::{Format, Toml};

    fn parse_str(toml: &str) -> Result<Config, Error> {
        let kit: OcConfig = Figment::from(Toml::string(toml)).extract().unwrap();
        Config::from_kit(kit)
    }

    const GATEWAY: &str = r#"
        [app.gateway]
        public_url = "http://127.0.0.1:4984"
        admin_url = "http://127.0.0.1:4985"
    "#;

    fn cfg(public_url: &str) -> Config {
        parse_str(&format!("public_url = {public_url:?}\n{GATEWAY}")).unwrap()
    }

    #[test]
    fn public_url_must_be_https_origin() {
        for bad in ["http://x", "https://x/path", "https://u@x", "https://u:p@x", "https://x/?q=1", "https://x/#f"] {
            assert!(cfg(bad).validate().is_err(), "{bad} was accepted");
        }
        assert!(cfg("https://quire.example").validate().is_ok());
        assert!(cfg("https://quire.example/").validate().is_ok());
    }

    #[test]
    fn gateway_urls_must_be_loopback_http() {
        let mut c = cfg("https://quire.example");
        for bad in
            ["http://10.0.0.5:4985", "https://127.0.0.1:4985", "http://quire.example:4985", "http://127.0.0.1:4985/db"]
        {
            c.gateway.admin_url = bad.parse().unwrap();
            assert!(c.validate().is_err(), "admin {bad} was accepted");
            c.gateway.admin_url = "http://127.0.0.1:4985".parse().unwrap();
            c.gateway.public_url = bad.parse().unwrap();
            assert!(c.validate().is_err(), "public {bad} was accepted");
            c.gateway.public_url = "http://127.0.0.1:4984".parse().unwrap();
        }
        for good in ["http://127.0.0.1:4985", "http://[::1]:4985", "http://localhost:4985"] {
            c.gateway.admin_url = good.parse().unwrap();
            assert!(c.validate().is_ok(), "{good} was refused");
        }
    }

    #[test]
    fn database_name_rejects_separators() {
        let mut c = cfg("https://quire.example");
        for bad in ["a/b", "a.b", "", "A", "a b", "a?b"] {
            c.gateway.database = bad.into();
            assert!(c.validate().is_err(), "{bad:?} was accepted");
        }
        c.gateway.database = "neocloud".into();
        assert!(c.validate().is_ok());
    }

    #[test]
    fn defaults_point_ntp_at_ptb() {
        let c = cfg("https://quire.example");
        assert_eq!(c.ntp_hosts, ["ptbtime1.ptb.de", "ptbtime2.ptb.de", "ptbtime3.ptb.de"]);
        assert_eq!(c.gateway.database, "neocloud");
        assert_eq!(c.gateway.admin_credential_file, None);
        assert_eq!(c.captive_portal_url.as_ref().map(Url::as_str), Some("https://quire.example/generate_204"));
        assert_eq!(c.templates_dir, None);
    }

    #[test]
    fn base_has_no_trailing_slash_and_wss_base_keeps_the_port() {
        assert_eq!(cfg("https://quire.example/").base(), "https://quire.example");
        assert_eq!(cfg("https://quire.example").wss_base(), "wss://quire.example");
        assert_eq!(cfg("https://quire.example:8443").base(), "https://quire.example:8443");
        assert_eq!(cfg("https://quire.example:8443").wss_base(), "wss://quire.example:8443");
    }

    #[test]
    fn a_missing_gateway_section_is_an_actionable_error() {
        let err = parse_str("public_url = \"https://quire.example\"").unwrap_err();
        assert!(err.to_string().contains("[app.gateway]"), "{err}");
    }

    #[test]
    fn load_reads_the_file_and_validates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("quire.toml");
        std::fs::write(&path, format!("public_url = \"http://quire.example\"\n{GATEWAY}")).unwrap();
        assert!(load(&path).is_err());
        std::fs::write(&path, format!("public_url = \"https://quire.example\"\n{GATEWAY}")).unwrap();
        assert_eq!(load(&path).unwrap().base(), "https://quire.example");
    }

    #[test]
    fn the_example_config_is_valid() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.example.toml");
        load(&path).unwrap();
    }
}
