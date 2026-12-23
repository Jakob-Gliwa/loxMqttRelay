//! Why a configuration value cannot be used.
//!
//! Every message here ends up in a startup log next to `Refusing to start`, so
//! the wording is the interface: it has to name the field, say what was wrong
//! with it, and be searchable. `golden/config/*.problems` pins all of it, down
//! to the punctuation.
//!
//! The one difference between checking a file and checking a `config/set`
//! payload is `allow_bare_item`: a payload may name a single entry where a list
//! is expected, because that is a natural thing to publish, whereas a TOML file
//! has real arrays and no reason to. Everything else is shared.

use crate::config::schema::{
    Check, ConfigSection, FieldKind, FieldSpec, MINISERVER_TLS_MODES, field, normalize_tls_mode,
};
use crate::config::value::CfgValue;
use crate::util::strip_space;

const LOG_LEVELS: [&str; 5] = ["DEBUG", "INFO", "WARNING", "ERROR", "CRITICAL"];

/// Zero would fail every SUBSCRIBE on the spot; past five minutes the relay
/// would sit on a broker that is not answering instead of saying so.
const ACK_TIMEOUT_SECS: std::ops::RangeInclusive<i128> = 1..=300;

/// Why `value` does not fit `kind`, or `None` if it does.
pub(crate) fn type_mismatch(
    name: &str,
    kind: FieldKind,
    value: &CfgValue,
    allow_bare_item: bool,
) -> Option<String> {
    match kind {
        FieldKind::OptStr => match value {
            CfgValue::Null | CfgValue::Str(_) => None,
            other => Some(format!(
                "'{name}' expects {}, got {}",
                kind.expected(),
                other.type_name()
            )),
        },
        FieldKind::StrList | FieldKind::StrSet => {
            let items: &[CfgValue] = match value {
                CfgValue::List(items) => items,
                // A bare element stands for a one-element collection, the same
                // way the update itself unwraps the payload.
                _ if allow_bare_item => std::slice::from_ref(value),
                other => {
                    return Some(format!(
                        "'{name}' expects a list, got {}",
                        other.type_name()
                    ));
                }
            };
            if items.iter().all(|item| matches!(item, CfgValue::Str(_))) {
                None
            } else {
                Some(format!("'{name}' expects a list of str"))
            }
        }
        FieldKind::Bool => match value {
            CfgValue::Bool(_) => None,
            other => Some(format!("'{name}' expects bool, got {}", other.type_name())),
        },
        FieldKind::Int => match value {
            CfgValue::Int(_) => None,
            other => Some(format!("'{name}' expects int, got {}", other.type_name())),
        },
        FieldKind::Str => match value {
            CfgValue::Str(_) => None,
            other => Some(format!("'{name}' expects str, got {}", other.type_name())),
        },
    }
}

/// What is wrong with a value of the right type, or `None`.
///
/// Only reached once the type fits, so reading the value out below cannot fail
/// for a reason that has not already been reported.
pub(crate) fn value_problem(name: &str, checks: &[Check], value: &CfgValue) -> Option<String> {
    for check in checks {
        let problem = match check {
            Check::Port => value
                .as_int()
                .filter(|n| !(1..=65535).contains(n))
                .map(|n| format!("'{name}' must be between 1 and 65535, got {n}")),
            Check::AckTimeout => value
                .as_int()
                .filter(|n| !ACK_TIMEOUT_SECS.contains(n))
                .map(|n| {
                    format!(
                        "'{name}' must be between {} and {} seconds, got {n}",
                        ACK_TIMEOUT_SECS.start(),
                        ACK_TIMEOUT_SECS.end()
                    )
                }),
            Check::LogLevel => value
                .as_str()
                .filter(|s| !LOG_LEVELS.contains(&s.to_uppercase().as_str()))
                .map(|s| {
                    format!(
                        "'log_level' must be one of {}, got '{s}'",
                        LOG_LEVELS.join(", ")
                    )
                }),
            Check::NonBlankTopic => {
                value
                    .as_str()
                    .filter(|s| strip_space(s).is_empty())
                    .map(|_| {
                        "'base_topic' cannot be empty - it prefixes every control topic".to_owned()
                    })
            }
            Check::NonBlank => value
                .as_str()
                .filter(|s| strip_space(s).is_empty())
                .map(|_| format!("'{name}' cannot be empty")),
            Check::RegexList => regex_problem(name, value),
            Check::Serial => value.as_str().and_then(|s| serial_problem(name, s)),
            Check::MiniserverTls => value
                .as_str()
                .filter(|s| !MINISERVER_TLS_MODES.contains(&normalize_tls_mode(s).as_str()))
                .map(|s| {
                    format!(
                        "'{name}' must be one of {}, got '{s}'",
                        MINISERVER_TLS_MODES.join(", ")
                    )
                }),
            Check::Sha256 => value.as_str().and_then(|s| sha256_problem(name, s)),
            Check::ListenAddress => value
                .as_str()
                .filter(|s| parse_listen(s).is_none())
                .map(|s| {
                    format!(
                        "'{name}' must be an IP address and a port, such as 0.0.0.0:9109, got '{s}'"
                    )
                }),
        };
        if problem.is_some() {
            return problem;
        }
    }
    None
}

/// Why `text` is not a Miniserver serial. Empty means none is configured.
fn serial_problem(name: &str, text: &str) -> Option<String> {
    let digits: String = strip_space(text)
        .chars()
        .filter(|c| !matches!(c, ':' | '-'))
        .collect();
    if digits.is_empty() || (digits.len() == 12 && digits.chars().all(|c| c.is_ascii_hexdigit())) {
        return None;
    }
    Some(format!(
        "'{name}' must be the Miniserver's serial number, twelve hex digits such as \
         504F94A00000, got '{text}'"
    ))
}

/// Why `text` is not a SHA-256 fingerprint. Empty means none is configured.
fn sha256_problem(name: &str, text: &str) -> Option<String> {
    if strip_space(text).is_empty() || parse_sha256(text).is_some() {
        return None;
    }
    Some(format!(
        "'{name}' must be a SHA-256 fingerprint, 64 hex digits (colons allowed), got '{text}'"
    ))
}

/// A SHA-256 fingerprint as written by `openssl dgst`, with or without colons.
pub(crate) fn parse_sha256(text: &str) -> Option<[u8; 32]> {
    let digits: Vec<u8> = strip_space(text).bytes().filter(|b| *b != b':').collect();
    if digits.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (byte, pair) in out.iter_mut().zip(digits.as_chunks::<2>().0) {
        let pair = std::str::from_utf8(pair).ok()?;
        *byte = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}

/// An address to listen on. Port 0 is refused: it means "any free port", and
/// nobody would know which.
pub(crate) fn parse_listen(text: &str) -> Option<std::net::SocketAddr> {
    strip_space(text)
        .parse()
        .ok()
        .filter(|address: &std::net::SocketAddr| address.port() != 0)
}

/// The first unusable pattern in a filter list.
///
/// Compiled with the same engine that has to run them, so a pattern some other
/// regex dialect would accept - a lookaround, a backreference - is refused when
/// it is read. Validating with anything more permissive would mean writing it
/// out, restarting into it, and only then failing to compile it: a relay that
/// does not come back, reported as an update that worked.
fn regex_problem(name: &str, value: &CfgValue) -> Option<String> {
    let patterns = value.as_strings()?;
    for pattern in patterns {
        if strip_space(&pattern).is_empty() {
            // An empty expression matches every topic, so one stray "" in the
            // list filters away everything instead of the one thing it named.
            return Some(format!(
                "'{name}' has an empty pattern - an empty expression matches every topic"
            ));
        }
        if let Err(e) = regex::Regex::new(&pattern) {
            return Some(format!("'{name}' has an invalid pattern '{pattern}': {e}"));
        }
    }
    None
}

/// What checking a document turned up.
///
/// Warnings are handed back rather than logged from inside, so that a test can
/// assert on them without installing a global logger - which under `cargo test`
/// only one test per process could do. [`super::ConfigStore::load`] logs them.
#[derive(Debug, Default)]
pub(crate) struct Findings {
    /// Every reason the file cannot be used, in file order.
    pub(crate) problems: Vec<String>,
    /// Things that were ignored but are worth saying out loud.
    pub(crate) warnings: Vec<String>,
}

/// Check a parsed document, in file order.
///
/// Runs before the typed configuration is built, so a value of the wrong type is
/// named here instead of surfacing later as an unreadable field or - worse - as
/// a string like "false" that is quietly truthy.
///
/// Unknown sections and fields are deliberately not errors: an upgrade that
/// drops an option must not stop the relay from starting. Unknown sections are
/// warned about here; unknown fields in [`super::AppConfig::from_document`],
/// where the section they landed in is unambiguous.
pub(crate) fn validate_document(document: &[(String, CfgValue)]) -> Findings {
    let mut found = Findings::default();
    for (section_name, section_value) in document {
        let Some(section) = ConfigSection::parse(section_name) else {
            found.warnings.push(format!(
                "Unknown configuration section '[{section_name}]' will be ignored."
            ));
            continue;
        };
        let Some(entries) = section_value.as_table() else {
            found
                .problems
                .push(format!("'[{section_name}]' must be a table"));
            continue;
        };
        for (key, value) in entries {
            // A field this build does not know is not a problem, only a
            // warning - and that warning belongs to construction, where the
            // section it lands in is unambiguous.
            let Some(spec) = field_in(section, key) else {
                continue;
            };
            let problem = type_mismatch(key, spec.kind, value, false)
                .or_else(|| value_problem(key, spec.checks, value));
            if let Some(problem) = problem {
                found.problems.push(format!("[{section_name}] {problem}"));
            }
        }
    }
    found
}

/// The spec for `name`, but only if it belongs to `section`.
///
/// No field name is shared between two sections today (`super::tests` asserts
/// that), so this is the same lookup as [`field`] with a guard that would catch
/// it if one ever were.
fn field_in(section: ConfigSection, name: &str) -> Option<&'static FieldSpec> {
    field(name).filter(|spec| spec.section == section)
}
