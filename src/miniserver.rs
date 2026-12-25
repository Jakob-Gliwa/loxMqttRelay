//! The Miniserver websocket: the relay's egress.
//!
//! Built like [`crate::mqtt`]: a `Shared` holding the connection that outlives
//! every reconnect, a handle the relay constructs and drives, and a diagnostic
//! ring for the values that were lost. The processing core reaches the
//! connection through [`LoxEgress`] and never sees this module.
//!
//! Lifecycle events leave the crate's reader task immediately, through a
//! channel to [`lifecycle_worker`]. That indirection exists because a resync
//! after a reconnect downloads the whole Miniserver configuration, and doing
//! that from inside the websocket's own callback would stall the connection it
//! belongs to.

use std::collections::VecDeque;
use std::sync::Arc;

use arc_swap::ArcSwapOption;
use log::{debug, info, warn};
use loxwebsocket::{
    ClientEvent, ConnState, ConnectConfig, Error as LoxError, ExpiredCertificates, LoxClient,
    LoxHandler, LoxMetrics, LoxoneCloudOptions, TlsMode,
};
use tokio::sync::mpsc;

use crate::config::{AppConfig, MiniserverConfig};
use crate::egress::{Egress, EgressError};
use crate::error::RelayError;
use crate::monitoring::{Counter, unix_seconds};
use crate::util::{lock_recover, loggable};
use crate::whitelist::SyncError;

/// How many controls may be in flight towards the writer.
///
/// The crate defaults to 32, which is aimed at an application sending the odd
/// command. One MQTT message here expands to one control per JSON leaf, and a
/// boiler status message carries over fifty - so at the default a single
/// message would sit waiting on the channel for the writer to catch up.
const COMMAND_CHANNEL_DEPTH: usize = 1024;

/// How the relay names itself in the Miniserver's token list.
///
/// It also feeds the client UUID loxwebsocket derives, so two relays on one
/// Miniserver user keep tokens of their own - and the default, the crate's own
/// name, would say nothing to whoever reads that list.
const CLIENT_INFO: &str = "loxmqttrelay";

/// How many lost values to remember for diagnostics.
const UNDELIVERED_RING: usize = 32;

/// Depth of the lifecycle bridge. Only reconnects travel it, so anything beyond
/// a handful is slack.
const EVENT_CHANNEL_DEPTH: usize = 16;

/// A value that never reached the Miniserver, kept for diagnostics.
struct Undelivered {
    normalized: String,
    value: String,
    reason: String,
}

/// What there is of a session with the Miniserver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MiniserverLink {
    /// None yet, or none any more because the relay is stopping.
    NotStarted,
    Connected,
    /// Lost, and being restored.
    Reconnecting,
    /// Lost for good: the crate stops when only a person can fix it.
    GaveUp,
}

/// Why the last whitelist sync brought nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SyncProblem {
    AccessDenied,
    NotConnected,
    LoadFailed,
    Unreadable,
    NoInputs,
}

impl From<&SyncError> for SyncProblem {
    fn from(error: &SyncError) -> Self {
        match error {
            SyncError::NotConnected => SyncProblem::NotConnected,
            SyncError::Fetch(
                LoxError::AdminAccessDenied
                | LoxError::HttpStatus {
                    status: 401 | 403, ..
                },
            ) => SyncProblem::AccessDenied,
            SyncError::Fetch(_) => SyncProblem::LoadFailed,
            SyncError::Xml(_) => SyncProblem::Unreadable,
        }
    }
}

/// How the whitelist sync stands. Times are in seconds since 1970.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SyncState {
    pub(crate) last_success: Option<i64>,
    /// Since when it has been failing, and why it failed last.
    pub(crate) failing: Option<(i64, SyncProblem)>,
}

/// The websocket session, shared between [`MiniserverClient`] and the
/// [`LoxEgress`] the processing core sends through.
pub(crate) struct MsShared {
    client: ArcSwapOption<LoxClient<RelayHandler>>,
    /// Stays at its default with the sync switched off.
    sync: std::sync::Mutex<SyncState>,
    sync_failures: Counter,
    undelivered: std::sync::Mutex<VecDeque<Undelivered>>,
}

impl MsShared {
    pub(crate) fn new() -> Self {
        MsShared {
            client: ArcSwapOption::empty(),
            sync: std::sync::Mutex::default(),
            sync_failures: Counter::default(),
            undelivered: std::sync::Mutex::new(VecDeque::with_capacity(UNDELIVERED_RING)),
        }
    }

    /// Whether a websocket session is up right now.
    pub(crate) fn connected(&self) -> bool {
        self.state() == ConnState::Connected
    }

    pub(crate) fn link(&self) -> MiniserverLink {
        match self.client.load_full().map(|client| client.state()) {
            None => MiniserverLink::NotStarted,
            Some(ConnState::Connected) => MiniserverLink::Connected,
            Some(ConnState::Connecting | ConnState::Reconnecting) => MiniserverLink::Reconnecting,
            Some(ConnState::Closed) => MiniserverLink::GaveUp,
        }
    }

    /// What the crate counted on this session and the ones before it.
    pub(crate) fn client_metrics(&self) -> Option<LoxMetrics> {
        self.client.load_full().map(|client| client.metrics())
    }

    pub(crate) fn record_sync(&self, outcome: Result<(), SyncProblem>) {
        let mut sync = lock_recover(&self.sync);
        match outcome {
            Ok(()) => {
                *sync = SyncState {
                    last_success: Some(unix_seconds()),
                    failing: None,
                };
            }
            Err(problem) => {
                self.sync_failures.inc();
                // The first failure in a row says since when; the last says why.
                let since = sync.failing.map_or_else(unix_seconds, |(since, _)| since);
                sync.failing = Some((since, problem));
            }
        }
    }

    pub(crate) fn sync_state(&self) -> SyncState {
        *lock_recover(&self.sync)
    }

    pub(crate) fn sync_failures(&self) -> &Counter {
        &self.sync_failures
    }

    fn state(&self) -> ConnState {
        match self.client.load_full() {
            Some(client) => client.state(),
            None => ConnState::Closed,
        }
    }

    /// Logs and remembers a value that was lost.
    ///
    /// At QoS 0 with no outbox there is nothing to retry, so the only thing
    /// owed to the operator is a truthful account of what was lost and why -
    /// the same contract [`crate::mqtt::MqttShared::record_drop`] keeps.
    fn record_drop(&self, normalized: &str, value: &str, reason: &EgressError) {
        warn!(
            "Dropped Miniserver write '{}'='{}': {reason}",
            loggable(normalized),
            loggable(value)
        );
        let mut ring = lock_recover(&self.undelivered);
        if ring.len() >= UNDELIVERED_RING {
            ring.pop_front();
        }
        ring.push_back(Undelivered {
            normalized: normalized.to_owned(),
            value: value.to_owned(),
            reason: reason.to_string(),
        });
    }

    /// Take the writes that were lost, as `(input, value, reason)`.
    ///
    /// Draining rather than reading: these are diagnostics, and whoever looks
    /// at them is reporting them.
    pub(crate) fn take_undelivered(&self) -> Vec<(String, String, String)> {
        lock_recover(&self.undelivered)
            .drain(..)
            .map(|entry| (entry.normalized, entry.value, entry.reason))
            .collect()
    }

    /// Put one value on the wire, or report why it was lost.
    async fn write(&self, normalized: &str, value: &str) -> Result<(), EgressError> {
        let Some(client) = self.client.load_full() else {
            let error = EgressError::NotConnected;
            self.record_drop(normalized, value, &error);
            return Err(error);
        };
        debug!(
            "Sending '{}'='{}' to the Miniserver",
            loggable(normalized),
            loggable(value)
        );
        match client.send_control(normalized, value).await {
            Ok(()) => Ok(()),
            Err(e) => {
                let error = classify(e);
                self.record_drop(normalized, value, &error);
                Err(error)
            }
        }
    }

    /// The Miniserver's configuration XML, fetched over this session.
    ///
    /// Authenticated with the session's token rather than the password, and
    /// over the same TLS settings and serial check as the websocket.
    pub(crate) async fn config_xml(&self) -> Result<Vec<u8>, SyncError> {
        let Some(client) = self.client.load_full() else {
            return Err(SyncError::NotConnected);
        };
        Ok(client.config_xml().await?)
    }

    /// The serial the Miniserver's certificate was checked against: configured,
    /// or learned on this connection. `None` over plain http.
    pub(crate) fn miniserver_serial(&self) -> Option<String> {
        self.client.load_full()?.miniserver_serial()
    }

    /// The fingerprint of the key in the last certificate that passed the
    /// Loxone Cloud check, as hex. `None` in every other mode.
    pub(crate) fn miniserver_key(&self) -> Option<String> {
        let key = self.client.load_full()?.miniserver_spki()?;
        Some(key.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    /// Wind the session down, killing its token on the way out.
    ///
    /// `LoxClient::stop` consumes the client, which is the only way the
    /// `killtoken` is awaited - so the handle has to come back out of the
    /// `ArcSwap` first. A second holder would leave only `Drop`, which requests
    /// the same shutdown but cannot wait for it.
    pub(crate) async fn shutdown(&self) {
        let Some(client) = self.client.swap(None) else {
            return;
        };
        match Arc::try_unwrap(client) {
            Ok(client) => {
                if let Err(e) = client.stop().await {
                    warn!("Error while closing the Miniserver websocket: {e}");
                }
            }
            Err(_) => warn!(
                "The Miniserver websocket is still in use elsewhere; its shutdown was requested \
                 but not awaited"
            ),
        }
    }
}

/// Translate the crate's error into what the relay does about it.
fn classify(error: LoxError) -> EgressError {
    match error {
        LoxError::NotConnected => EgressError::NotConnected,
        LoxError::Backpressure => EgressError::Backpressure,
        other => EgressError::Failed(other.to_string()),
    }
}

/// The processing core's route out.
pub(crate) struct LoxEgress {
    shared: Arc<MsShared>,
}

impl LoxEgress {
    pub(crate) fn new(shared: Arc<MsShared>) -> Self {
        LoxEgress { shared }
    }
}

impl Egress for LoxEgress {
    fn connected(&self) -> bool {
        self.shared.connected()
    }

    async fn send(&self, uuid: &str, value: &str) -> Result<(), EgressError> {
        self.shared.write(uuid, value).await
    }
}

/// Lifecycle events, handed off rather than acted on.
///
/// The crate calls this on its reader task, where an await is impossible. So it
/// only forwards, and [`lifecycle_worker`] does the work - which matters
/// because that work is a whole configuration download.
pub(crate) struct RelayHandler {
    events: mpsc::Sender<ClientEvent>,
}

impl LoxHandler for RelayHandler {
    fn on_event(&mut self, event: ClientEvent) {
        // Dropped rather than awaited: the reader task must not block, and a
        // full channel means a reconnect resync is already queued.
        if self.events.try_send(event).is_err() {
            debug!("Lifecycle event dropped; a resync is already pending");
        }
    }
}

/// Whether an event means the Miniserver may accept different inputs now.
///
/// Only a reconnect does. It means the Miniserver went away and came back,
/// which usually follows a configuration upload. The first `Connected` is not a
/// reconnect and the relay syncs on startup anyway, so acting on it too would
/// buy a duplicate config download on every start.
fn warrants_resync(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::Reconnected)
}

/// Turns a reconnect into a whitelist resync.
async fn lifecycle_worker(
    mut events: mpsc::Receiver<ClientEvent>,
    resync: Arc<dyn crate::signals::ResyncTrigger>,
) {
    while let Some(event) = events.recv().await {
        match event {
            ClientEvent::Connected => debug!("Miniserver websocket connected"),
            ClientEvent::Reconnected => info!("Miniserver websocket reconnected"),
            ClientEvent::ConnectionClosed { close_code } => warn!(
                "Miniserver websocket closed (code {close_code:?}); writes are dropped until it \
                 is back"
            ),
            // Since loxwebsocket 0.4 this also ends a session the Miniserver
            // will not take back on its own: a disabled user, a required
            // password change, MFA, or admin rights the user has lost since the
            // start. The crate logs which one.
            ClientEvent::Closed => warn!(
                "Miniserver websocket gave up reconnecting; writes are dropped until the relay \
                 is restarted"
            ),
        }
        if !warrants_resync(&event) {
            continue;
        }
        resync.request_resync();
    }
    debug!("Miniserver lifecycle worker stopped");
}

/// The host part of `miniserver_ip`, ready to go into a URL.
///
/// The field may carry a port of its own, which is dropped: `miniserver_port`
/// (or `auto`) decides it. An IPv6 address is bracketed, with or without the
/// brackets in the file, rather than cut at its first colon.
fn host_of(configured: &str) -> String {
    let text = configured.trim();
    if let Some(rest) = text.strip_prefix('[') {
        let address = rest.split(']').next().unwrap_or(rest);
        return format!("[{address}]");
    }
    if text.parse::<std::net::Ipv6Addr>().is_ok() {
        return format!("[{text}]");
    }
    text.split(':').next().unwrap_or(text).to_owned()
}

/// Where the websocket goes, and how what answers there is checked.
#[derive(Debug, PartialEq, Eq)]
struct Endpoint {
    url: String,
    tls: TlsMode,
    plaintext: bool,
    /// Chosen by `auto`, which has the startup failure point at the explicit
    /// modes: a Miniserver that does not answer TLS on 443 needs one.
    auto: bool,
    /// The configured port, when `auto` dialled 443 instead.
    ignored_port: Option<u16>,
}

/// The base URL and TLS policy for a configured Miniserver.
///
/// `miniserver_tls` picks it:
///
/// * `loxonecloud` - a Miniserver reached by IP presents a public certificate
///   for `*.{serial}.dyndns.loxonecloud.com`, so the chain is checked as usual
///   and the name against the serial instead of the address dialled. Without a
///   configured serial the first certificate teaches it, and
///   [`Relay`](crate::Relay) writes it to the file so that happens once.
/// * `webpki` - a certificate uploaded in Loxone Config that a public root
///   vouches for, with `miniserver_ip` the name it was issued for.
/// * `loxonecloud-offline` - as `loxonecloud`, for a Miniserver without
///   internet access, which cannot renew its certificate: an expired one is
///   accepted, but only with the key in `miniserver_cert_sha256`. The relay
///   writes that key itself, from the last certificate that passed in full -
///   or, when there is none yet, from the first expired one, once.
/// * `pinned` - the public key in `miniserver_cert_sha256` and nothing else, so
///   neither the issuer nor the expiry matters: for a certificate the operator
///   uploaded that no public root vouches for.
/// * `off` - plain http, for a Miniserver without TLS.
/// * `auto`, the default - `loxonecloud` on 443, whatever `miniserver_port`
///   says. It used to read any other port as plain http, which left every
///   configuration from before TLS open to whoever could redirect its traffic:
///   without TLS nothing proves who answers, so a man in the middle can swap
///   the RSA key the login is encrypted with and take the token. There is no
///   fallback to http when 443 fails, because blocking 443 would then be enough
///   to force it. A Miniserver without TLS needs `off`, another TLS port an
///   explicit mode.
fn endpoint(ip: &str, miniserver: &MiniserverConfig) -> Result<Endpoint, RelayError> {
    let refuse = |detail: String| Err(RelayError::Miniserver(detail));
    let port = match u16::try_from(miniserver.miniserver_port) {
        Ok(port) if port != 0 => port,
        _ => {
            return refuse(format!(
                "'miniserver_port' {} is not a port",
                miniserver.miniserver_port
            ));
        }
    };
    let mode = miniserver.tls_mode();
    let (port, ignored_port) = match port {
        443 => (443, None),
        other if mode == "auto" => (443, Some(other)),
        other => (other, None),
    };

    // Under `loxonecloud` the fingerprint is the key the relay remembered, so
    // it belongs there too; `webpki` and `off` have no use for one.
    let fingerprint = match miniserver.cert_sha256() {
        None => None,
        Some(_) if matches!(mode.as_str(), "webpki" | "off") => {
            return refuse(format!(
                "'miniserver_cert_sha256' is set but 'miniserver_tls' is '{mode}', which does \
                 not use it; clear it"
            ));
        }
        Some(text) => match crate::config::parse_sha256(text) {
            Some(fingerprint) => Some(fingerprint),
            None => {
                return refuse(format!(
                    "'miniserver_cert_sha256' is not a SHA-256 fingerprint: '{text}'"
                ));
            }
        },
    };

    let plain = || Endpoint {
        url: match port {
            80 => format!("http://{ip}"),
            _ => format!("http://{ip}:{port}"),
        },
        // Unused over http; the default only keeps the type whole.
        tls: TlsMode::default(),
        plaintext: true,
        auto: false,
        ignored_port: None,
    };
    let secure = |tls: TlsMode| Endpoint {
        url: match port {
            443 => format!("https://{ip}"),
            _ => format!("https://{ip}:{port}"),
        },
        tls,
        plaintext: false,
        auto: mode == "auto",
        ignored_port,
    };
    let loxone_cloud = |expired: ExpiredCertificates| {
        let mut options = LoxoneCloudOptions::default().with_expired(expired);
        if let Some(serial) = miniserver.serial() {
            options = options.with_serial(serial);
        }
        if let Some(known) = fingerprint {
            options = options.with_known_spki(known);
        }
        TlsMode::LoxoneCloud(options)
    };

    let endpoint = match mode.as_str() {
        "auto" => secure(loxone_cloud(ExpiredCertificates::Reject)),
        "off" => plain(),
        "loxonecloud" => secure(loxone_cloud(ExpiredCertificates::Reject)),
        // With a key on file only that key passes; without one, the first
        // expired certificate teaches it and the relay writes it down.
        "loxonecloud-offline" => secure(loxone_cloud(ExpiredCertificates::KnownKeyOrFirstContact)),
        "webpki" => secure(TlsMode::WebPki),
        "pinned" => {
            let Some(spki_sha256) = fingerprint else {
                return refuse(
                    "'miniserver_tls' is 'pinned' but 'miniserver_cert_sha256' is empty; the \
                     README shows how to take it from the certificate file you uploaded"
                        .to_owned(),
                );
            };
            secure(TlsMode::Pinned { spki_sha256 })
        }
        // Validation refuses anything else before the relay gets this far.
        other => return refuse(format!("'miniserver_tls' '{other}' is not a mode")),
    };

    // Without a serial or a known key, the first expired certificate from any
    // Loxone Miniserver would teach its own serial and key for good.
    if mode == "loxonecloud-offline" && miniserver.serial().is_none() && fingerprint.is_none() {
        return refuse(
            "'miniserver_tls' is 'loxonecloud-offline' but neither 'miniserver_serial' nor \
             'miniserver_cert_sha256' is set; enter the serial from the device or Loxone Config"
                .to_owned(),
        );
    }

    if !endpoint.plaintext && port == 80 {
        return refuse(format!(
            "'miniserver_tls' is '{mode}' but 'miniserver_port' is 80, which is plain http; \
             TLS is served on 443"
        ));
    }
    Ok(endpoint)
}

/// The crate's connect error, with what usually causes it when it is a
/// certificate the relay refused.
///
/// The crate reports what rustls said; the operator needs to know which knob
/// that points at, and the common ones are each outside the relay.
fn explain_connect_error(error: &LoxError) -> String {
    let detail = error.to_string();
    let LoxError::Tls(_) = error else {
        return detail;
    };
    let lower = detail.to_ascii_lowercase();
    // None of these may send anyone to read a fingerprint off this connection:
    // whoever made it fail could be the one answering, and would then be pinned.
    let hint = if lower.contains("expired") || lower.contains("notvalidyet") {
        "the Miniserver's certificate is outside its validity period. It renews it through \
         ca.loxonecloud.com every few months, so check that the Miniserver reaches the \
         internet and that this host's clock is right. For a Miniserver kept offline on \
         purpose, 'miniserver_tls = \"loxonecloud-offline\"' accepts the expired certificate \
         with the key the relay knows; if that mode is already set, the key is not the one \
         in 'miniserver_cert_sha256' - see the README before clearing it"
    } else if lower.contains("notvalidforname") || lower.contains("not valid for name") {
        "the certificate is not for the configured 'miniserver_serial' (or, with 'webpki', \
         for the name in 'miniserver_ip') - check both. If both are right, something other \
         than this Miniserver is answering"
    } else if lower.contains("unknownissuer") || lower.contains("unknown issuer") {
        "no public root vouches for the certificate. If this connection worked before and \
         nobody uploaded a certificate in Loxone Config, something other than the Miniserver \
         may be answering - do not work around it. If you uploaded your own, use \
         'miniserver_tls = \"pinned\"' with the fingerprint taken from that file, see the README"
    } else if lower.contains("applicationverificationfailure") {
        "the certificate's public key is not the one in 'miniserver_cert_sha256'"
    } else {
        "a Miniserver without TLS (Generation 1) needs 'miniserver_tls = \"off\"'"
    };
    format!("{detail} ({hint})")
}

/// The relay's Miniserver websocket.
///
/// Holds what a connection is made from; the connection itself lives in
/// [`MsShared`], which [`LoxEgress`] and the relay's shutdown both reach
/// through.
pub(crate) struct MiniserverClient {
    shared: Arc<MsShared>,
    endpoint: Endpoint,
    user: String,
    password: String,
    /// Whether to log in with the right to Loxone Config, which downloading the
    /// configuration takes since firmware 17.3.12.11 at the latest. Only the
    /// whitelist sync needs it, so it follows `sync_with_miniserver`: a token
    /// with admin rights is not something to hold without a use for it.
    admin_access: bool,
}

impl MiniserverClient {
    pub(crate) fn shared(&self) -> Arc<MsShared> {
        Arc::clone(&self.shared)
    }
}

/// Open the websocket and start the lifecycle worker.
///
/// A user without admin rights still gets a session. The crate fails the login
/// when it asked for them in vain, but forwarding values does not need them -
/// only the sync does, and that has a whitelist in the file to fall back on. So
/// the relay logs in again without them rather than not start at all.
pub(crate) async fn connect_with(
    miniserver: &MiniserverClient,
    resync: Arc<dyn crate::signals::ResyncTrigger>,
) -> Result<(), RelayError> {
    let cfg = miniserver.connect_config(miniserver.admin_access);
    info!(
        "Connecting to the Miniserver websocket at {}",
        cfg.loxone_url
    );
    let opened = match open(cfg).await {
        Err(e) if miniserver.admin_access && admin_rights_refused(&e) => {
            warn!(
                "Logging in with admin rights failed: {e}. Trying again without them: values are \
                 forwarded all the same, but 'sync_with_miniserver' needs a Miniserver user with \
                 admin rights on current firmware. Without one the whitelist may stay as it is in \
                 the configuration file"
            );
            open(miniserver.connect_config(false)).await
        }
        opened => opened,
    };
    let (client, events) = opened.map_err(|e| connect_failure(&miniserver.endpoint, &e))?;
    tokio::spawn(lifecycle_worker(events, resync));
    miniserver.shared.client.store(Some(Arc::new(client)));
    Ok(())
}

/// One attempt at a session, with the lifecycle events it reports.
///
/// The events wait in the channel until there is a session to have a
/// [`lifecycle_worker`] for. A failed attempt reports `Closed` as well, and
/// logging that would tell the operator to restart a relay that is about to try
/// again, or about to stop with the actual reason.
async fn open(
    cfg: ConnectConfig,
) -> Result<(LoxClient<RelayHandler>, mpsc::Receiver<ClientEvent>), LoxError> {
    let (events_tx, events_rx) = mpsc::channel(EVENT_CHANNEL_DEPTH);
    let client = LoxClient::connect(cfg, RelayHandler { events: events_tx }).await?;
    Ok((client, events_rx))
}

/// Whether a login failed over the admin rights it asked for.
///
/// 403 is ambiguous: it is also what a user locked after failed logins gets. One
/// more attempt settles which, and does not count against the user, since a
/// wrong password is a 401.
fn admin_rights_refused(error: &LoxError) -> bool {
    matches!(
        error,
        LoxError::AdminAccessDenied | LoxError::CredentialsRejected { code: 403 }
    )
}

/// The startup error for a connection that did not come about.
fn connect_failure(endpoint: &Endpoint, error: &LoxError) -> RelayError {
    let mut detail = explain_connect_error(error);
    // `auto` only ever dials TLS on 443, so finding nothing there - a
    // Generation 1 Miniserver, a forwarded port - is the usual cause of these.
    // A refused login or a certificate is not.
    let unreachable = matches!(
        error,
        LoxError::Io(_)
            | LoxError::Http(_)
            | LoxError::WebSocket(_)
            | LoxError::Timeout(_)
            | LoxError::Closed(_)
    );
    if endpoint.auto && unreachable {
        detail.push_str(
            " (under 'miniserver_tls = \"auto\"' the relay connects over TLS on 443 only; a \
             Generation 1 Miniserver needs 'miniserver_tls = \"off\"', a different TLS port an \
             explicit mode such as \"loxonecloud\")",
        );
    }
    RelayError::Miniserver(detail)
}

impl MiniserverClient {
    fn connect_config(&self, admin_access: bool) -> ConnectConfig {
        ConnectConfig {
            admin_access,
            tls: self.endpoint.tls.clone(),
            allow_plaintext: self.endpoint.plaintext,
            // The relay writes, it does not listen: without the event table
            // there is nothing to receive and no event slot to occupy on the
            // Miniserver.
            receive_updates: false,
            command_channel_depth: COMMAND_CHANNEL_DEPTH,
            client_info: CLIENT_INFO.to_owned(),
            ..ConnectConfig::new(
                self.endpoint.url.clone(),
                self.user.clone(),
                self.password.clone(),
            )
        }
    }

    /// The websocket client as the relay builds it, from the loaded configuration.
    pub(crate) fn build(config: &AppConfig) -> Result<Self, RelayError> {
        let miniserver = &config.miniserver;
        // The configured address may carry a port of its own; the port field is
        // what decides the scheme, so only the host part is used here.
        let ip = &host_of(&miniserver.miniserver_ip);

        let endpoint = endpoint(ip, miniserver)?;
        if let Some(port) = endpoint.ignored_port {
            warn!(
                "'miniserver_port = {port}' is ignored: under 'miniserver_tls = \"auto\"' the \
                 relay always connects over TLS on 443. Set 'miniserver_port = 443' to silence \
                 this. A Generation 1 Miniserver, which has no TLS, needs 'miniserver_tls = \
                 \"off\"'; another TLS port needs an explicit mode such as \"loxonecloud\""
            );
        }
        if endpoint.plaintext {
            warn!(
                "Miniserver websocket configured for {} WITHOUT TLS ('miniserver_tls = \"off\"'): \
                 values and the configuration file cross the network readable, and whoever can \
                 redirect the traffic can take over the login. Only for a Generation 1 \
                 Miniserver on a network you trust",
                endpoint.url
            );
        } else {
            match (&endpoint.tls, miniserver.serial()) {
                (TlsMode::LoxoneCloud(_), Some(serial)) => info!(
                    "Miniserver websocket configured for {}, certificate checked against serial \
                     {serial}",
                    endpoint.url
                ),
                (TlsMode::LoxoneCloud(_), None) => info!(
                    "Miniserver websocket configured for {}; the serial is learned from its \
                     certificate on this first connection and saved",
                    endpoint.url
                ),
                (TlsMode::Pinned { .. }, _) => info!(
                    "Miniserver websocket configured for {}, certificate pinned to \
                     'miniserver_cert_sha256'",
                    endpoint.url
                ),
                _ => info!(
                    "Miniserver websocket configured for {}, certificate checked against the \
                     public roots and that name",
                    endpoint.url
                ),
            }
        }

        Ok(MiniserverClient {
            shared: Arc::new(MsShared::new()),
            endpoint,
            user: miniserver.miniserver_user.clone(),
            password: miniserver.miniserver_pass.clone(),
            admin_access: miniserver.sync_with_miniserver,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIN: &str = "ab:cd:ef:01:23:45:67:89:ab:cd:ef:01:23:45:67:89:ab:cd:ef:01:23:45:67:89:ab:cd:ef:01:23:45:67:89";

    fn miniserver(port: i64, mode: &str) -> MiniserverConfig {
        let mut config = AppConfig::default().miniserver;
        config.miniserver_port = port;
        config.miniserver_tls = mode.to_owned();
        config
    }

    fn refusal(config: &MiniserverConfig) -> String {
        match endpoint("10.0.0.1", config) {
            Err(RelayError::Miniserver(message)) => message,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// `auto` is TLS on 443 whatever the port says, and never plain http: a
    /// port from before TLS is ignored and reported, not obeyed.
    #[test]
    fn auto_always_means_tls_on_443() {
        for (port, ignored) in [(80, Some(80)), (8080, Some(8080)), (443, None)] {
            let auto = endpoint("10.0.0.1", &miniserver(port, "auto")).unwrap();
            assert_eq!(auto.url, "https://10.0.0.1", "{port}");
            assert!(!auto.plaintext && auto.auto, "{port}");
            assert_eq!(auto.ignored_port, ignored);
            assert!(matches!(auto.tls, TlsMode::LoxoneCloud(_)), "{port}");
        }
        // An explicit mode keeps its port.
        let explicit = endpoint("10.0.0.1", &miniserver(8443, "loxonecloud")).unwrap();
        assert_eq!(explicit.url, "https://10.0.0.1:8443");
        assert_eq!(explicit.ignored_port, None);

        let mut config = miniserver(443, "auto");
        config.miniserver_serial = Some("504F94A00000".to_owned());
        assert_eq!(
            endpoint("10.0.0.1", &config).unwrap(),
            Endpoint {
                url: "https://10.0.0.1".to_owned(),
                tls: TlsMode::LoxoneCloud(
                    LoxoneCloudOptions::default().with_serial("504F94A00000")
                ),
                plaintext: false,
                auto: true,
                ignored_port: None,
            }
        );
    }

    /// The explicit modes do what they say on any port but 80, and a blank
    /// serial means "learn it".
    #[test]
    fn the_explicit_modes_do_what_they_say() {
        let cloud = endpoint("10.0.0.1", &miniserver(8443, "LoxoneCloud ")).unwrap();
        assert_eq!(cloud.url, "https://10.0.0.1:8443");
        assert_eq!(
            cloud.tls,
            TlsMode::LoxoneCloud(LoxoneCloudOptions::default())
        );

        // The remembered key rides along, and only `-offline` lets an expired
        // certificate through - with that key, or the first one seen without.
        let mut config = miniserver(443, "loxonecloud");
        config.miniserver_cert_sha256 = Some(PIN.to_owned());
        let TlsMode::LoxoneCloud(online) = endpoint("10.0.0.1", &config).unwrap().tls else {
            panic!("loxonecloud has to stay loxonecloud");
        };
        assert_eq!(online.expired, ExpiredCertificates::Reject);
        assert_eq!(online.known_spki_sha256.map(|k| k[0]), Some(0xab));
        config.miniserver_tls = "loxonecloud-offline".to_owned();
        let TlsMode::LoxoneCloud(offline) = endpoint("10.0.0.1", &config).unwrap().tls else {
            panic!("loxonecloud-offline is a loxonecloud mode");
        };
        assert_eq!(offline.expired, ExpiredCertificates::KnownKeyOrFirstContact);
        assert_eq!(offline.known_spki_sha256, online.known_spki_sha256);

        let webpki = endpoint("ms.example", &miniserver(443, "webpki")).unwrap();
        assert_eq!(webpki.url, "https://ms.example");
        assert_eq!(webpki.tls, TlsMode::WebPki);

        let mut config = miniserver(443, "pinned");
        config.miniserver_cert_sha256 = Some(PIN.to_owned());
        let pinned = endpoint("10.0.0.1", &config).unwrap();
        let TlsMode::Pinned { spki_sha256 } = pinned.tls else {
            panic!("pinned mode has to pin, got {:?}", pinned.tls);
        };
        assert_eq!(spki_sha256[..3], [0xab, 0xcd, 0xef]);

        let off = endpoint("10.0.0.1", &miniserver(80, "off")).unwrap();
        assert!(off.plaintext && !off.auto);
    }

    /// A port in the address is dropped, and an IPv6 address is bracketed
    /// rather than cut at its first colon.
    #[test]
    fn the_host_is_taken_from_the_address() {
        assert_eq!(host_of("192.168.0.88"), "192.168.0.88");
        assert_eq!(host_of("192.168.0.88:8080"), "192.168.0.88");
        assert_eq!(host_of("ms.local"), "ms.local");
        assert_eq!(host_of("fd00::88"), "[fd00::88]");
        assert_eq!(host_of("[fd00::88]"), "[fd00::88]");
        assert_eq!(host_of("[fd00::88]:443"), "[fd00::88]");
    }

    /// Settings that contradict each other are refused at startup, each with
    /// what to change.
    #[test]
    fn contradictory_settings_are_refused() {
        assert!(refusal(&miniserver(443, "pinned")).contains("'miniserver_cert_sha256' is empty"));

        // A fingerprint is the pin under `pinned` and the remembered key under
        // the Loxone Cloud modes; nothing else has a use for one.
        for (port, mode) in [(443, "webpki"), (80, "off")] {
            let mut stray = miniserver(port, mode);
            stray.miniserver_cert_sha256 = Some(PIN.to_owned());
            assert!(refusal(&stray).contains("does not use it"), "{mode}");
        }
        // `auto` is a Loxone Cloud mode on any port now, so the key belongs.
        let mut auto = miniserver(80, "auto");
        auto.miniserver_cert_sha256 = Some(PIN.to_owned());
        assert!(endpoint("10.0.0.1", &auto).is_ok());
        let mut garbled = miniserver(443, "loxonecloud");
        garbled.miniserver_cert_sha256 = Some("abc".to_owned());
        assert!(refusal(&garbled).contains("not a SHA-256 fingerprint"));

        assert!(refusal(&miniserver(80, "loxonecloud")).contains("TLS is served on 443"));

        // Offline without a serial or a key would take the first expired
        // certificate any Loxone Miniserver presents.
        assert!(refusal(&miniserver(443, "loxonecloud-offline")).contains("enter the serial"));
        let mut with_serial = miniserver(443, "loxonecloud-offline");
        with_serial.miniserver_serial = Some("504F94A00000".to_owned());
        assert!(endpoint("10.0.0.1", &with_serial).is_ok());
    }

    /// The common certificate failures point at their cause.
    #[test]
    fn a_refused_certificate_says_what_to_check() {
        let explain = |rustls: &str| explain_connect_error(&LoxError::Tls(rustls.to_owned()));
        let expired = explain("TLS handshake: invalid peer certificate: Expired");
        assert!(
            expired.contains("clock")
                && expired.contains("loxonecloud-offline")
                && !expired.contains("pinned"),
            "{expired}"
        );
        assert!(
            explain("TLS handshake: invalid peer certificate: NotValidForName")
                .contains("miniserver_serial")
        );
        assert!(
            explain("TLS handshake: invalid peer certificate: UnknownIssuer")
                .contains("from that file")
        );
        assert!(
            explain("TLS handshake: invalid peer certificate: ApplicationVerificationFailure")
                .contains("miniserver_cert_sha256")
        );
        assert!(explain("TLS handshake: received corrupt message").contains("miniserver_tls"));
        // Anything that is not about the certificate is passed through as is.
        assert_eq!(
            explain_connect_error(&LoxError::NotConnected),
            LoxError::NotConnected.to_string()
        );
    }

    /// Admin rights are asked for exactly when the sync needs them, and the
    /// second attempt can leave them out.
    #[test]
    fn admin_rights_follow_the_sync() {
        for sync in [true, false] {
            let mut config = AppConfig::default();
            config.miniserver.sync_with_miniserver = sync;
            let client = MiniserverClient::build(&config).expect("a usable default");
            assert_eq!(client.admin_access, sync);
            assert_eq!(
                client.connect_config(client.admin_access).admin_access,
                sync
            );
            assert!(!client.connect_config(false).admin_access);
        }
    }

    /// Only a refusal over rights is worth a login without them. A wrong
    /// password would be sent twice, and bring the user closer to a lockout.
    #[test]
    fn only_refused_rights_are_worth_a_second_login() {
        assert!(admin_rights_refused(&LoxError::AdminAccessDenied));
        assert!(admin_rights_refused(&LoxError::CredentialsRejected {
            code: 403
        }));
        assert!(!admin_rights_refused(&LoxError::CredentialsRejected {
            code: 401
        }));
        assert!(!admin_rights_refused(&LoxError::UserDisabled));
        assert!(!admin_rights_refused(&LoxError::Timeout("x".to_owned())));
    }

    /// Without a connection a write must be refused rather than queued, and it
    /// has to leave a trace: nothing retries it.
    #[tokio::test]
    async fn a_write_without_a_session_is_dropped_and_recorded() {
        let shared = Arc::new(MsShared::new());
        let egress = LoxEgress::new(Arc::clone(&shared));
        assert!(!egress.connected());
        assert_eq!(
            egress.send("dev_x", "1").await,
            Err(EgressError::NotConnected)
        );

        let lost = shared.take_undelivered();
        assert_eq!(lost.len(), 1);
        assert_eq!((lost[0].0.as_str(), lost[0].1.as_str()), ("dev_x", "1"));
        // Drained, so a second reader does not report the same loss again.
        assert!(shared.take_undelivered().is_empty());
    }

    /// The ring is a diagnostic, not a buffer: it must not grow without bound
    /// while the Miniserver is away.
    #[tokio::test]
    async fn the_diagnostic_ring_is_bounded() {
        let shared = Arc::new(MsShared::new());
        let egress = LoxEgress::new(Arc::clone(&shared));
        for i in 0..UNDELIVERED_RING * 3 {
            let _ = egress.send("dev_x", &i.to_string()).await;
        }
        // Bounded, and what is left is the most recent - which is what a report
        // needs.
        let lost = shared.take_undelivered();
        assert_eq!(lost.len(), UNDELIVERED_RING);
        assert_eq!(
            lost[lost.len() - 1].1,
            (UNDELIVERED_RING * 3 - 1).to_string()
        );
    }

    /// The whitelist resync is not free - it downloads the whole Miniserver
    /// configuration - so only the event that can have changed it triggers one.
    #[test]
    fn only_a_reconnect_resyncs_the_whitelist() {
        assert!(warrants_resync(&ClientEvent::Reconnected));
        assert!(!warrants_resync(&ClientEvent::Connected));
        assert!(!warrants_resync(&ClientEvent::ConnectionClosed {
            close_code: Some(1006)
        }));
        assert!(!warrants_resync(&ClientEvent::Closed));
    }

    /// The reader task must never block, so a resync that is already queued
    /// swallows the next one rather than waiting for room.
    #[test]
    fn a_full_event_channel_does_not_stall_the_reader() {
        let (tx, _rx) = mpsc::channel(1);
        let mut handler = RelayHandler { events: tx };
        for _ in 0..10 {
            handler.on_event(ClientEvent::Reconnected);
        }
    }

    #[test]
    fn shutting_down_without_a_session_is_harmless() {
        let shared = Arc::new(MsShared::new());
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(shared.shutdown());
    }
}
