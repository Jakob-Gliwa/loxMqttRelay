//! The Miniserver's own list of virtual inputs.
//!
//! This is the cold path: it runs at startup, on a Miniserver startup event, and
//! after every websocket reconnect. What it produces is the topic whitelist - so
//! when `miniserver.sync_with_miniserver` is on, this decides what the relay is
//! willing to forward at all.
//!
//! Fetching the configuration is loxwebsocket's job since 0.4
//! (`LoxClient::config_xml`): it lists `/dev/fslist/prog/`, picks the newest
//! `sps_<version>_<timestamp>` file, downloads it and unwraps the LoxCC
//! container. It does that over the live websocket session's TLS settings and
//! authenticates each request with a one-time hash of the session token, so the
//! password no longer crosses the network in HTTP Basic Auth and a Miniserver
//! on 443 is no longer asked for its filesystem over plain HTTP. Current
//! firmware wants that token to carry admin rights, which `crate::miniserver`
//! asks for at the login. What is left here is the part only the relay cares
//! about: which names in that XML count.

use std::fmt;

use log::info;

mod xml;

pub(crate) use self::xml::extract_inputs;

/// Why a whitelist sync did not finish.
///
/// The `Display` strings are what an operator reads in the log after "Failed to
/// sync with miniserver:", so they are pinned by the tests rather than left to
/// drift.
#[derive(Debug)]
pub(crate) enum SyncError {
    /// There is no websocket session to authenticate the download with.
    NotConnected,
    /// Listing, downloading or unpacking the configuration failed.
    Fetch(loxwebsocket::Error),
    /// The configuration did not parse as XML.
    Xml(String),
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncError::NotConnected => f.write_str("the Miniserver websocket is not connected"),
            SyncError::Fetch(e) => write!(f, "the configuration could not be loaded: {e}"),
            SyncError::Xml(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for SyncError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SyncError::Fetch(e) => Some(e),
            SyncError::NotConnected | SyncError::Xml(_) => None,
        }
    }
}

impl From<loxwebsocket::Error> for SyncError {
    fn from(error: loxwebsocket::Error) -> Self {
        match error {
            loxwebsocket::Error::NotConnected => SyncError::NotConnected,
            other => SyncError::Fetch(other),
        }
    }
}

/// The virtual input names in a downloaded configuration, logged by count.
pub(crate) fn inputs_from(config_xml: &[u8]) -> Result<Vec<String>, SyncError> {
    let inputs = extract_inputs(config_xml)?;
    info!(
        "Extracted {} inputs from miniserver configuration",
        inputs.len()
    );
    Ok(inputs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_messages_say_what_failed() {
        assert_eq!(
            SyncError::NotConnected.to_string(),
            "the Miniserver websocket is not connected"
        );
        // The crate's own wording comes through, behind what was being done;
        // only the relay's half is pinned here.
        let fetch = SyncError::from(loxwebsocket::Error::Protocol(
            "No configuration files found".to_owned(),
        ));
        let message = fetch.to_string();
        assert!(
            message.starts_with("the configuration could not be loaded: "),
            "{message}"
        );
        assert!(
            message.contains("No configuration files found"),
            "{message}"
        );
    }

    /// A session that is down is reported as such, not as a failed download:
    /// the reconnect that follows will resync anyway.
    #[test]
    fn a_missing_session_is_not_a_download_failure() {
        assert!(matches!(
            SyncError::from(loxwebsocket::Error::NotConnected),
            SyncError::NotConnected
        ));
    }

    #[test]
    fn a_configuration_yields_its_virtual_inputs() {
        let xml = br#"<ControlList><C Type="VirtualInCaption"><C Title="Input1"/><C Title="Input2"/></C></ControlList>"#;
        assert_eq!(inputs_from(xml).expect("inputs"), ["Input1", "Input2"]);
    }

    /// The operator's own configuration, if it is on this machine.
    ///
    /// Deliberately not in the repository - it names their rooms and devices -
    /// so this is a local smoke test rather than CI coverage. It is also the
    /// only input that has ever exercised what the firmware actually writes: a
    /// 2.5 MB document with a BOM and CRLF line endings. Unpacked with the same
    /// function `LoxClient::config_xml` uses.
    #[test]
    fn the_real_configuration_yields_its_inputs() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config/sps0.LoxCC");
        let Ok(raw) = std::fs::read(&path) else {
            return;
        };
        let config_xml = loxwebsocket::config::unpack_config(&raw).expect("a container");
        assert!(
            config_xml.starts_with(b"\xef\xbb\xbf<?xml version="),
            "the fixture should start with a BOM"
        );
        let inputs = extract_inputs(&config_xml).expect("input names");
        assert!(
            !inputs.is_empty(),
            "a real configuration should name some inputs"
        );
    }
}
