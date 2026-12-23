//! The configuration file: what is in it, and what may change it.
//!
//! Three things live here: the typed model ([`AppConfig`] and its seven
//! sections), the file itself ([`ConfigStore::load`] and [`ConfigStore::save`]),
//! and the two ways it is changed at runtime - a `config/set` payload over MQTT
//! ([`update_fields`]) and the whitelist sync ([`update_section`]).
//!
//! The shape of a field lives next door in [`schema`], not here, because field
//! names are addressed flat: a payload names `ack_timeout`, not
//! `broker.ack_timeout`. What is here is the storage; what is there is the
//! mapping and the rules.
//!
//! [`update_fields`]: ConfigStore::update_fields
//! [`update_section`]: ConfigStore::update_section

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use log::{error, warn};

pub(crate) mod schema;
pub(crate) mod update;
pub(crate) mod validate;
pub(crate) mod value;

#[cfg(test)]
mod tests;

use schema::{FieldSpec, fields_of};
use value::CfgValue;

pub use schema::ConfigSection;
pub(crate) use update::ListMode;
pub(crate) use validate::parse_sha256;

// ---------------------------------------------------------------------------
// The model
//
// Field order is load-bearing: it is the order the file is written in and the
// order the `config/get` response spells its keys, both of which are pinned by
// goldens. It matches `schema::FIELDS`, and `tests` asserts that it still does.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GeneralConfig {
    pub(crate) log_level: String,
    pub(crate) base_topic: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BrokerConfig {
    pub(crate) host: String,
    pub(crate) port: i64,
    pub(crate) user: Option<String>,
    pub(crate) password: Option<String>,
    pub(crate) client_id: String,
    /// Seconds to wait for a SUBACK or PUBACK.
    ///
    /// Some brokers (NanoMQ, seen with many retained messages) take longer than
    /// mqtt-glide's default of 5 seconds to acknowledge a SUBSCRIBE.
    pub(crate) ack_timeout: i64,
    /// Connect over TLS. Off by default, because a broker on 1883 does not
    /// speak it; the port has to be changed to the TLS one (usually 8883) too.
    pub(crate) tls: bool,
    /// PEM file with the CA(s) to trust instead of the system's roots, for a
    /// broker with a self-signed or private-CA certificate.
    pub(crate) tls_ca_file: Option<String>,
    /// The name the broker certificate is checked against, when `host` is an
    /// address the certificate does not name (usually a bare IP).
    pub(crate) tls_server_name: Option<String>,
    /// PEM certificate chain and private key for a broker that asks for a
    /// client certificate. Both or neither.
    pub(crate) tls_client_cert: Option<String>,
    pub(crate) tls_client_key: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MiniserverConfig {
    pub(crate) miniserver_ip: String,
    pub(crate) miniserver_port: i64,
    /// How the connection is secured: `auto`, `loxonecloud`,
    /// `loxonecloud-offline`, `webpki`, `pinned` or `off`. See
    /// `miniserver::endpoint`.
    pub(crate) miniserver_tls: String,
    /// What the Miniserver's certificate has to be issued for, as
    /// `*.{serial}.dyndns.loxonecloud.com`. `None` until the relay has learned
    /// it from the first connection and written it here.
    pub(crate) miniserver_serial: Option<String>,
    /// SHA-256 over a certificate's public key, in two roles. Under `pinned` it
    /// is the operator's own pin, which the relay never writes. Under `auto`,
    /// `loxonecloud` and `loxonecloud-offline` it is the key the relay remembers
    /// itself (see `remember_miniserver_key`).
    pub(crate) miniserver_cert_sha256: Option<String>,
    pub(crate) miniserver_user: String,
    pub(crate) miniserver_pass: String,
    pub(crate) sync_with_miniserver: bool,
}

impl MiniserverConfig {
    /// `miniserver_tls` as the relay compares it: trimmed and lower-cased.
    pub(crate) fn tls_mode(&self) -> String {
        schema::normalize_tls_mode(&self.miniserver_tls)
    }

    /// Whether the mode verifies against Loxone Cloud, which is where the relay
    /// remembers the certificate's key (`auto` only turns to it on port 443,
    /// see `miniserver::endpoint`).
    pub(crate) fn uses_loxone_cloud(&self) -> bool {
        matches!(
            self.tls_mode().as_str(),
            "auto" | "loxonecloud" | "loxonecloud-offline"
        )
    }

    /// The configured serial, or `None` when it is unset or blank - the file
    /// spells an unset one as `""`.
    pub(crate) fn serial(&self) -> Option<&str> {
        set(&self.miniserver_serial)
    }

    /// The configured certificate fingerprint, or `None` when unset or blank.
    pub(crate) fn cert_sha256(&self) -> Option<&str> {
        set(&self.miniserver_cert_sha256)
    }
}

/// An optional string the file spells as `""` when it is unset.
fn set(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(crate::util::strip_space)
        .filter(|s| !s.is_empty())
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TopicsConfig {
    pub(crate) subscriptions: Vec<String>,
    pub(crate) subscription_filters: Vec<String>,
    /// A set, and a sorted one: neither TOML nor JSON has a set type, so it is
    /// written out as an array, and sorting is what keeps that array stable
    /// across runs instead of reshuffling the file on every save.
    pub(crate) topic_whitelist: BTreeSet<String>,
    pub(crate) do_not_forward: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProcessingConfig {
    pub(crate) expand_json: bool,
    pub(crate) convert_booleans: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UdpConfig {
    pub(crate) udp_in_port: i64,
    pub(crate) udp_source_filter_enabled: bool,
    /// Additional senders besides the configured Miniserver; IPs or hostnames.
    pub(crate) udp_allowed_sources: Vec<String>,
}

/// The HTTP endpoint for health checks and metrics; see [`crate::monitoring`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MonitoringConfig {
    pub(crate) enabled: bool,
    pub(crate) listen: String,
}

impl MonitoringConfig {
    /// Where to listen, or `None` when the endpoint is switched off.
    pub(crate) fn address(&self) -> Option<std::net::SocketAddr> {
        self.enabled
            .then(|| validate::parse_listen(&self.listen))
            .flatten()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppConfig {
    pub(crate) general: GeneralConfig,
    pub(crate) broker: BrokerConfig,
    pub(crate) miniserver: MiniserverConfig,
    pub(crate) topics: TopicsConfig,
    pub(crate) processing: ProcessingConfig,
    pub(crate) udp: UdpConfig,
    pub(crate) monitoring: MonitoringConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        AppConfig {
            general: GeneralConfig {
                log_level: "INFO".to_owned(),
                base_topic: "myrelay/".to_owned(),
            },
            broker: BrokerConfig {
                host: "localhost".to_owned(),
                port: 1883,
                user: None,
                password: None,
                client_id: "loxmqttrelay".to_owned(),
                ack_timeout: 5,
                tls: false,
                tls_ca_file: None,
                tls_server_name: None,
                tls_client_cert: None,
                tls_client_key: None,
            },
            miniserver: MiniserverConfig {
                miniserver_ip: "127.0.0.1".to_owned(),
                // A file from before TLS has no `miniserver_tls`, and `auto`
                // connects over TLS on 443 whatever this says; the shipped
                // default_config.toml names both.
                miniserver_port: 80,
                miniserver_tls: "auto".to_owned(),
                miniserver_serial: None,
                miniserver_cert_sha256: None,
                miniserver_user: String::new(),
                miniserver_pass: String::new(),
                sync_with_miniserver: true,
            },
            topics: TopicsConfig {
                subscriptions: Vec::new(),
                subscription_filters: Vec::new(),
                topic_whitelist: BTreeSet::new(),
                do_not_forward: Vec::new(),
            },
            processing: ProcessingConfig {
                expand_json: true,
                convert_booleans: true,
            },
            udp: UdpConfig {
                udp_in_port: 11884,
                udp_source_filter_enabled: true,
                udp_allowed_sources: Vec::new(),
            },
            monitoring: MonitoringConfig {
                enabled: true,
                // Not 9108: loxInFlux listens there, and with
                // `network_mode: host` the two share one set of ports.
                listen: "0.0.0.0:9109".to_owned(),
            },
        }
    }
}

impl AppConfig {
    /// One field, by the name a control topic would use.
    ///
    /// The `expect` cannot fire for a spec out of [`schema::FIELDS`]; it only
    /// catches a field added to the table and not to this match, which is the
    /// one way the two can drift apart. `tests::every_field_round_trips` walks
    /// the whole table through here so that never reaches a running relay.
    pub(crate) fn get_field(&self, spec: &FieldSpec) -> CfgValue {
        let opt_str = |value: &Option<String>| match value {
            Some(s) => CfgValue::Str(s.clone()),
            None => CfgValue::Null,
        };
        match spec.name {
            "log_level" => CfgValue::Str(self.general.log_level.clone()),
            "base_topic" => CfgValue::Str(self.general.base_topic.clone()),
            "host" => CfgValue::Str(self.broker.host.clone()),
            "port" => CfgValue::Int(i128::from(self.broker.port)),
            "user" => opt_str(&self.broker.user),
            "password" => opt_str(&self.broker.password),
            "client_id" => CfgValue::Str(self.broker.client_id.clone()),
            "ack_timeout" => CfgValue::Int(i128::from(self.broker.ack_timeout)),
            "tls" => CfgValue::Bool(self.broker.tls),
            "tls_ca_file" => opt_str(&self.broker.tls_ca_file),
            "tls_server_name" => opt_str(&self.broker.tls_server_name),
            "tls_client_cert" => opt_str(&self.broker.tls_client_cert),
            "tls_client_key" => opt_str(&self.broker.tls_client_key),
            "miniserver_ip" => CfgValue::Str(self.miniserver.miniserver_ip.clone()),
            "miniserver_port" => CfgValue::Int(i128::from(self.miniserver.miniserver_port)),
            "miniserver_tls" => CfgValue::Str(self.miniserver.miniserver_tls.clone()),
            "miniserver_serial" => opt_str(&self.miniserver.miniserver_serial),
            "miniserver_cert_sha256" => opt_str(&self.miniserver.miniserver_cert_sha256),
            "miniserver_user" => CfgValue::Str(self.miniserver.miniserver_user.clone()),
            "miniserver_pass" => CfgValue::Str(self.miniserver.miniserver_pass.clone()),
            "sync_with_miniserver" => CfgValue::Bool(self.miniserver.sync_with_miniserver),
            "subscriptions" => CfgValue::from_strings(self.topics.subscriptions.clone()),
            "subscription_filters" => {
                CfgValue::from_strings(self.topics.subscription_filters.clone())
            }
            "topic_whitelist" => CfgValue::from_set(&self.topics.topic_whitelist),
            "do_not_forward" => CfgValue::from_strings(self.topics.do_not_forward.clone()),
            "expand_json" => CfgValue::Bool(self.processing.expand_json),
            "convert_booleans" => CfgValue::Bool(self.processing.convert_booleans),
            "udp_in_port" => CfgValue::Int(i128::from(self.udp.udp_in_port)),
            "udp_source_filter_enabled" => CfgValue::Bool(self.udp.udp_source_filter_enabled),
            "udp_allowed_sources" => CfgValue::from_strings(self.udp.udp_allowed_sources.clone()),
            "enabled" => CfgValue::Bool(self.monitoring.enabled),
            "listen" => CfgValue::Str(self.monitoring.listen.clone()),
            other => unreachable!("field '{other}' is in the table but not in get_field"),
        }
    }

    /// Write one field, by the name a control topic would use.
    ///
    /// Only ever reached for a value the checks in [`validate`] already passed,
    /// so a value of the wrong shape here would be a bug upstream rather than
    /// bad input - hence the silent fallbacks rather than a `Result`.
    pub(crate) fn set_field(&mut self, spec: &FieldSpec, value: CfgValue) {
        let text = |value: &CfgValue| value.as_str().unwrap_or_default().to_owned();
        let int = |value: &CfgValue| i64::try_from(value.as_int().unwrap_or(0)).unwrap_or(i64::MAX);
        let flag = |value: &CfgValue| matches!(value, CfgValue::Bool(true));
        let list = |value: &CfgValue| value.as_strings().unwrap_or_default();
        match spec.name {
            "log_level" => self.general.log_level = text(&value),
            "base_topic" => self.general.base_topic = text(&value),
            "host" => self.broker.host = text(&value),
            "port" => self.broker.port = int(&value),
            "user" => self.broker.user = value.as_str().map(str::to_owned),
            "password" => self.broker.password = value.as_str().map(str::to_owned),
            "client_id" => self.broker.client_id = text(&value),
            "ack_timeout" => self.broker.ack_timeout = int(&value),
            "tls" => self.broker.tls = flag(&value),
            "tls_ca_file" => self.broker.tls_ca_file = value.as_str().map(str::to_owned),
            "tls_server_name" => self.broker.tls_server_name = value.as_str().map(str::to_owned),
            "tls_client_cert" => self.broker.tls_client_cert = value.as_str().map(str::to_owned),
            "tls_client_key" => self.broker.tls_client_key = value.as_str().map(str::to_owned),
            "miniserver_ip" => self.miniserver.miniserver_ip = text(&value),
            "miniserver_port" => self.miniserver.miniserver_port = int(&value),
            "miniserver_tls" => self.miniserver.miniserver_tls = text(&value),
            "miniserver_serial" => {
                self.miniserver.miniserver_serial = value.as_str().map(str::to_owned)
            }
            "miniserver_cert_sha256" => {
                self.miniserver.miniserver_cert_sha256 = value.as_str().map(str::to_owned)
            }
            "miniserver_user" => self.miniserver.miniserver_user = text(&value),
            "miniserver_pass" => self.miniserver.miniserver_pass = text(&value),
            "sync_with_miniserver" => self.miniserver.sync_with_miniserver = flag(&value),
            "subscriptions" => self.topics.subscriptions = list(&value),
            "subscription_filters" => self.topics.subscription_filters = list(&value),
            "topic_whitelist" => self.topics.topic_whitelist = list(&value).into_iter().collect(),
            "do_not_forward" => self.topics.do_not_forward = list(&value),
            "expand_json" => self.processing.expand_json = flag(&value),
            "convert_booleans" => self.processing.convert_booleans = flag(&value),
            "udp_in_port" => self.udp.udp_in_port = int(&value),
            "udp_source_filter_enabled" => self.udp.udp_source_filter_enabled = flag(&value),
            "udp_allowed_sources" => self.udp.udp_allowed_sources = list(&value),
            "enabled" => self.monitoring.enabled = flag(&value),
            "listen" => self.monitoring.listen = text(&value),
            other => unreachable!("field '{other}' is in the table but not in set_field"),
        }
    }

    /// Build a configuration from a parsed document, keeping the defaults for
    /// anything it does not mention.
    ///
    /// Warns about fields this build does not know rather than refusing them: an
    /// upgrade that drops an option must not stop the relay from starting.
    /// Unknown *sections* were already warned about during validation.
    fn from_document(document: &[(String, CfgValue)]) -> (Self, Vec<String>) {
        let mut config = AppConfig::default();
        let mut warnings = Vec::new();
        for (section_name, section_value) in document {
            let Some(section) = ConfigSection::parse(section_name) else {
                continue;
            };
            let Some(entries) = section_value.as_table() else {
                continue;
            };
            for (key, value) in entries {
                match fields_of(section).find(|spec| spec.name == key) {
                    Some(spec) => config.set_field(spec, value.clone()),
                    None if let Some(why) = schema::retired(key) => warnings.push(format!(
                        "'{key}' in config section '{section_name}' no longer exists and is \
                         ignored: {why}. Remove it from the file."
                    )),
                    None => warnings.push(format!(
                        "Unknown field '{key}' in config section '{section_name}' will be ignored."
                    )),
                }
            }
        }
        (config, warnings)
    }

    /// The configuration as it is written to disk.
    ///
    /// `None` becomes `""`, because TOML has no null and an absent broker user
    /// has always been spelled as the empty string in the file.
    fn to_document(&self) -> Vec<(ConfigSection, Vec<(&'static str, CfgValue)>)> {
        ConfigSection::ALL
            .into_iter()
            .map(|section| {
                let entries = fields_of(section)
                    .map(|spec| {
                        let value = match self.get_field(spec) {
                            CfgValue::Null => CfgValue::Str(String::new()),
                            other => other,
                        };
                        (spec.name, value)
                    })
                    .collect();
                (section, entries)
            })
            .collect()
    }

    /// The configuration with the credentials taken out.
    ///
    /// Exactly what is published to `{base_topic}config/response`, so the key
    /// order is part of the contract and comes from [`schema::FIELDS`] - which
    /// is the same order the file is written in.
    pub(crate) fn safe_json(&self) -> Vec<u8> {
        const REDACTED: [&str; 4] = ["user", "password", "miniserver_user", "miniserver_pass"];
        let mut out = String::from("{");
        for (i, section) in ConfigSection::ALL.into_iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_json_string(&mut out, section.as_str());
            out.push_str(":{");
            let mut first = true;
            for spec in fields_of(section).filter(|s| !REDACTED.contains(&s.name)) {
                if !first {
                    out.push(',');
                }
                first = false;
                write_json_string(&mut out, spec.name);
                out.push(':');
                write_json_value(&mut out, &self.get_field(spec));
            }
            out.push('}');
        }
        out.push('}');
        out.into_bytes()
    }
}

/// Compact JSON, with the keys in the order they are declared.
///
/// Hand-rolled rather than derived because the whole point is the key order, and
/// the shapes involved are four: string, integer, boolean and array-of-string.
/// `serde_json`'s map would sort the keys - its `preserve_order` feature is off
/// on purpose, see [`value::parse_json`].
fn write_json_value(out: &mut String, value: &CfgValue) {
    match value {
        CfgValue::Str(s) => write_json_string(out, s),
        CfgValue::Int(i) => out.push_str(&i.to_string()),
        CfgValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        CfgValue::Null => out.push_str("null"),
        CfgValue::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_value(out, item);
            }
            out.push(']');
        }
        // Not reachable from a configuration value; spelled out so a future one
        // cannot silently produce invalid JSON.
        other => write_json_string(out, &other.to_string()),
    }
}

fn write_json_string(out: &mut String, text: &str) {
    // Escaping one string at a time through a real serializer, rather than
    // hand-rolling it: the payload carries topic names, and getting a quote or a
    // backslash wrong there produces JSON nobody can read.
    out.push_str(&serde_json::Value::String(text.to_owned()).to_string());
}

// ---------------------------------------------------------------------------
// The file
// ---------------------------------------------------------------------------

/// The configuration could not be used, and the reason has already been logged.
///
/// Carried rather than returned as a message because by the time this exists the
/// operator has been told everything that is wrong, one line per problem; the
/// caller's only remaining job is to exit non-zero.
#[derive(Debug)]
pub struct StartupAbort;

impl fmt::Display for StartupAbort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the configuration file cannot be used")
    }
}

impl std::error::Error for StartupAbort {}

/// The configuration, and the file it came from.
///
/// Shared as an `Arc` and passed in rather than reached for, which is what lets
/// the config tests run in parallel against files of their own.
pub struct ConfigStore {
    path: PathBuf,
    config: RwLock<AppConfig>,
}

impl ConfigStore {
    pub(crate) fn new(path: impl Into<PathBuf>, config: AppConfig) -> Self {
        ConfigStore {
            path: path.into(),
            config: RwLock::new(config),
        }
    }

    /// Read and check the file, or report why the relay will not start.
    ///
    /// A missing file is not an error - the relay comes up on the defaults and
    /// writes them out on the first change. Anything else that is wrong is
    /// reported in full, every problem at once, before a single socket is
    /// opened.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, StartupAbort> {
        let path = path.into();
        if !path.exists() {
            warn!(
                "Config file not found, starting on the defaults; the file is written on \
                 the first change: {}",
                path.display()
            );
            return Ok(ConfigStore::new(path, AppConfig::default()));
        }

        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) => {
                error!(
                    "Invalid configuration: {} cannot be read: {e}",
                    path.display()
                );
                return Err(refuse(&path, 1));
            }
        };

        let document = match value::parse_toml(&text) {
            Ok(document) => document,
            Err(e) => {
                // A stray bracket is the commonest way to break this file, so
                // it gets the same treatment as an unusable value: named, with
                // the path, and refused before anything connects.
                error!(
                    "Invalid configuration: {} is not valid TOML: {e}",
                    path.display()
                );
                return Err(refuse(&path, 1));
            }
        };

        let found = validate::validate_document(&document);
        for warning in &found.warnings {
            warn!("{warning}");
        }
        if !found.problems.is_empty() {
            for problem in &found.problems {
                error!("Invalid configuration: {problem}");
            }
            return Err(refuse(&path, found.problems.len()));
        }

        let (config, warnings) = AppConfig::from_document(&document);
        for warning in warnings {
            warn!("{warning}");
        }
        Ok(ConfigStore::new(path, config))
    }

    pub fn snapshot(&self) -> AppConfig {
        self.read().clone()
    }

    pub(crate) fn safe_json(&self) -> Vec<u8> {
        self.read().safe_json()
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, AppConfig> {
        self.config.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, AppConfig> {
        self.config.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Keep the Miniserver serial the first connection learned, so every later
    /// one is held to it.
    ///
    /// Written straight away rather than with the next `config/set`: until it
    /// is on disk, each restart learns it afresh and accepts whichever Loxone
    /// certificate answers first. Never replaces a serial that is set.
    pub(crate) fn remember_miniserver_serial(&self, serial: &str) -> bool {
        {
            let mut config = self.write();
            if config.miniserver.serial().is_some() {
                return false;
            }
            config.miniserver.miniserver_serial = Some(serial.to_owned());
        }
        self.save_fields(&["miniserver_serial"]);
        true
    }

    /// Keep the key of the Miniserver's last fully verified certificate, so
    /// an expired one can later be held against it.
    ///
    /// Only under the Loxone Cloud modes: `pinned` reads the same field as
    /// the operator's own pin, which the relay must never write.
    pub(crate) fn remember_miniserver_key(&self, key: &str) -> bool {
        {
            let mut config = self.write();
            let miniserver = &mut config.miniserver;
            if !miniserver.uses_loxone_cloud() {
                return false;
            }
            let held = miniserver.cert_sha256().and_then(parse_sha256);
            if held.is_some() && held == parse_sha256(key) {
                return false;
            }
            miniserver.miniserver_cert_sha256 = Some(key.to_owned());
        }
        self.save_fields(&["miniserver_cert_sha256"]);
        true
    }

    /// Write the configuration out, reporting rather than raising on failure.
    ///
    /// A relay that cannot save is still a relay that works; it just loses the
    /// change on the next restart, which is what the second message says.
    pub(crate) fn save(&self) {
        let document = self.read().to_document();
        // Edit the file the operator wrote rather than replace it, so their
        // comments and layout survive. Only a file that is missing or no longer
        // parses is written from scratch.
        let text = fs::read_to_string(&self.path)
            .ok()
            .and_then(|current| edit_toml(&current, &document))
            .unwrap_or_else(|| render_toml(&document));
        self.write_text(&text);
    }

    /// Write only `names` into the file as it is now, leaving every other value
    /// alone - including any the operator edited by hand since the start.
    ///
    /// For what the relay learns on its own: it has no business restoring the
    /// rest of the file to what was loaded. A missing file is written whole; a
    /// file that no longer parses is left as it is, since editing it would
    /// mean guessing.
    fn save_fields(&self, names: &[&str]) {
        let document: Vec<_> = self
            .read()
            .to_document()
            .into_iter()
            .map(|(section, entries)| {
                let entries = entries
                    .into_iter()
                    .filter(|(name, _)| names.contains(name))
                    .collect();
                (section, entries)
            })
            .collect();
        let current = match fs::read_to_string(&self.path) {
            Ok(current) => current,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return self.save(),
            Err(e) => {
                error!(
                    "Error saving config: {} cannot be read: {e}",
                    self.path.display()
                );
                return;
            }
        };
        match edit_toml(&current, &document) {
            Some(text) => self.write_text(&text),
            None => error!(
                "Not saving {}: {} no longer parses as a configuration; fix it and the \
                 value is written on the next start",
                names.join(", "),
                self.path.display()
            ),
        }
    }

    fn write_text(&self, text: &str) {
        match write_replacing(&self.path, text.as_bytes()) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                // Deliberately no chmod here. Widening the file to 0666 to get
                // one write through would leave the broker and Miniserver
                // passwords readable and writable for every account on the host,
                // permanently, to fix something temporary - and it only ever
                // works when the file is ours, in which case the obstacle was
                // somewhere else anyway.
                error!("{}", self.permission_hint());
                error!(
                    "The configuration was NOT written. The relay keeps running with the \
                     values it already has, but the change is lost on the next restart."
                );
            }
            Err(e) => error!("Error saving config: {e}"),
        }
    }

    /// Who we are, who owns the file, and how to reconcile the two.
    #[cfg(unix)]
    fn permission_hint(&self) -> String {
        use std::os::unix::fs::MetadataExt;

        let path = self.path.display();
        let mut message = format!("No write permission for {path}");
        let (uid, gid) = (
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
        );
        match fs::metadata(&self.path) {
            Ok(info) => message.push_str(&format!(
                " - running as uid {uid}, gid {gid}, file owned by uid {}, gid {}. \
                 Fix with: chown {uid}:{gid} {path}",
                info.uid(),
                info.gid()
            )),
            Err(e) => message.push_str(&format!(" ({e})")),
        }
        message
    }

    #[cfg(not(unix))]
    fn permission_hint(&self) -> String {
        format!("No write permission for {}", self.path.display())
    }
}

/// Report the count and hand back the abort.
fn refuse(path: &Path, problems: usize) -> StartupAbort {
    error!(
        "Refusing to start: {} has {problems} unusable value(s). Nothing was connected, \
         nothing was changed.",
        path.display()
    );
    StartupAbort
}

/// The configuration as TOML text.
///
/// Only the fallback for a file that is missing or cannot be parsed: a save
/// normally edits the operator's file in place (`edit_toml`), which keeps their
/// comments and layout. Hand-rolled so a fresh file's layout is fixed and does
/// not depend on a serializer's choices about blank lines. The shapes are four -
/// string, integer, boolean, array of strings - and the escaping is spelled out
/// in [`write_toml_string`].
fn render_toml(document: &[(ConfigSection, Vec<(&'static str, CfgValue)>)]) -> String {
    let mut out = String::new();
    for (i, (section, entries)) in document.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push('[');
        out.push_str(section.as_str());
        out.push_str("]\n");
        for (name, value) in entries {
            out.push_str(name);
            out.push_str(" = ");
            write_toml_value(&mut out, value);
            out.push('\n');
        }
    }
    out
}

/// Replace `target` with `contents` so that a crash leaves the old file or the
/// new one, never half of it - the file holds both passwords.
///
/// Written to a temporary file next to it, synced and renamed over it, with
/// the mode and, where permitted, the owner carried over. A file that is not
/// writable is refused before any of that, because a rename would replace it
/// regardless of its own permissions, and a read-only file is how an operator
/// says the relay must not change it. Where no temporary file can be made or
/// renamed - a file bind-mounted on its own, a directory the relay may not
/// write - the file is written in place instead, as it always was.
fn write_replacing(target: &Path, contents: &[u8]) -> io::Result<()> {
    let meta = match fs::metadata(target) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return fs::write(target, contents),
        Err(e) => return Err(e),
    };
    // A symlinked file is replaced at its target, so the link stays a link.
    let target = &fs::canonicalize(target)?;
    // Opened for writing, not truncated: only the permission is asked.
    drop(fs::OpenOptions::new().write(true).open(target)?);

    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.toml".to_owned());
    let temp = target.with_file_name(format!(".{name}.loxmqttrelay-{}", std::process::id()));
    let replaced = (|| -> io::Result<()> {
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.set_permissions(meta.permissions())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // Best effort: only root may hand a file to another owner.
            let _ = std::os::unix::fs::fchown(&file, Some(meta.uid()), Some(meta.gid()));
        }
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&temp, target)
    })();
    if replaced.is_err() {
        let _ = fs::remove_file(&temp);
        return fs::write(target, contents);
    }
    Ok(())
}

/// `current` with the values in `document` written into it, everything else
/// left as it was: comments, blank lines, key order, the quoting of values that
/// did not change, and keys the relay does not know.
///
/// A changed value keeps the comment after it. A field the file lacks is added
/// after the field that precedes it in [`schema::FIELDS`], a missing section at
/// the end of the file. `None`
/// when `current` is not TOML or a section is not a plain `[table]`, for the
/// caller to write the file from scratch instead.
fn edit_toml(
    current: &str,
    document: &[(ConfigSection, Vec<(&'static str, CfgValue)>)],
) -> Option<String> {
    let mut file: toml_edit::DocumentMut = current.parse().ok()?;
    for (section, entries) in document {
        if entries.is_empty() {
            continue;
        }
        let root = file.as_table_mut();
        if root.get(section.as_str()).is_none() {
            root.insert(
                section.as_str(),
                toml_edit::Item::Table(toml_edit::Table::new()),
            );
        }
        let table = root.get_mut(section.as_str())?.as_table_mut()?;
        // Where each key goes: the ones already there keep their place, an
        // added one follows the field before it.
        let mut place: std::collections::HashMap<String, (isize, usize)> = table
            .iter()
            .enumerate()
            .map(|(i, (key, _))| (key.to_owned(), (i as isize, 0)))
            .collect();
        let mut after = (-1, 0);
        let mut added = false;
        for (name, wanted) in entries {
            let existing = table.get_mut(name);
            let held = existing
                .as_deref()
                .and_then(toml_edit::Item::as_value)
                .and_then(cfg_value_of);
            if held.as_ref() == Some(wanted) {
                after = place.get(*name).copied().unwrap_or(after);
                continue;
            }
            let mut text = String::new();
            write_toml_value(&mut text, wanted);
            let mut value: toml_edit::Value = text.parse().ok()?;
            match existing {
                Some(toml_edit::Item::Value(old)) => {
                    *value.decor_mut() = old.decor().clone();
                    *old = value;
                }
                Some(other) => *other = toml_edit::Item::Value(value),
                None => {
                    table.insert(name, toml_edit::Item::Value(value));
                    place.insert((*name).to_owned(), (after.0, after.1 + 1));
                    added = true;
                }
            }
            after = place.get(*name).copied().unwrap_or(after);
        }
        if added {
            let rank = |key: &toml_edit::Key| place.get(key.get()).copied();
            table.sort_values_by(|a, _, b, _| rank(a).cmp(&rank(b)));
        }
    }
    Some(file.to_string())
}

/// A value in the file, in the shapes the configuration uses; `None` for any
/// other, which then simply counts as changed.
fn cfg_value_of(value: &toml_edit::Value) -> Option<CfgValue> {
    Some(match value {
        toml_edit::Value::String(s) => CfgValue::Str(s.value().clone()),
        toml_edit::Value::Integer(i) => CfgValue::Int(i128::from(*i.value())),
        toml_edit::Value::Boolean(b) => CfgValue::Bool(*b.value()),
        toml_edit::Value::Array(items) => {
            CfgValue::List(items.iter().map(cfg_value_of).collect::<Option<_>>()?)
        }
        _ => return None,
    })
}

fn write_toml_value(out: &mut String, value: &CfgValue) {
    match value {
        CfgValue::Str(s) => write_toml_string(out, s),
        CfgValue::Int(i) => out.push_str(&i.to_string()),
        CfgValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        CfgValue::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_toml_value(out, item);
            }
            out.push(']');
        }
        // Never produced by `to_document`, which turns null into "" and has no
        // other shapes; spelled out so it cannot silently write invalid TOML.
        other => write_toml_string(out, &other.to_string()),
    }
}

/// A TOML *basic* string - always, even where a literal one would be shorter.
///
/// The TOML serializers (`toml`, `toml_edit`) switch to a literal string
/// (`'…'`) whenever that avoids an escape, so a filter pattern would have its
/// quoting rewritten on the first save. The file is the operator's; a save
/// should change the values they changed and nothing else.
fn write_toml_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            // The rest of C0, plus DEL, which TOML does not allow raw.
            c if c < ' ' || c == '\u{7f}' => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}
