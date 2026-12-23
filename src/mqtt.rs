//! MQTT 5 ingress and egress on top of mqtt-glide.
//!
//! An inbound message takes the shortest route there is: the connection read
//! task hands it to a bounded channel, and [`ingress_worker`] feeds it straight
//! into [`Core`], which flattens, filters and forwards it to the Miniserver.
//! Only the relay's own control topics (`config/get`, `config/set` and the
//! restart triggers) leave that path, and which they are is decided before
//! anything else looks at the message.
//!
//! The UDP path in [`crate::udp`] publishes through [`MqttShared`] and joins the
//! same route one step later.

use std::collections::{HashSet, VecDeque};
use std::net::SocketAddr;
use std::num::{NonZeroU16, NonZeroUsize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwapOption;
use bytes::Bytes;
use bytestring::ByteString;
use log::{debug, error, info, warn};
use mqtt_glide::{
    ClientBuilder, ClientError, ClientId, ConnectionOutcome, InboundMessage, LifecycleHook,
    MqttClient as GlideClient, PublishError, QoS, ReconnectContext, ReconnectPolicy,
    RetainHandling, SessionPhase, StandardReconnectPolicy, StaticCredentials, SubscribeAckReason,
    Subscription, TlsConfig,
};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::config::AppConfig;
use crate::control::ControlSink;
use crate::error::RelayError;
use crate::miniserver::LoxEgress;
use crate::monitoring::{Counter, Health, Monitor, Overall};
use crate::process::Core;
use crate::util::{lock_recover, loggable, loggable_bytes};

/// Inbound queue depth. Also drives the MQTT Receive Maximum so the broker's
/// window and our handoff buffer stay aligned.
const INBOUND_CAPACITY: usize = 4096;

/// Application-to-write-task admission. Glide defaults to 32, which is aimed at
/// many light connections rather than one busy relay.
const COMMAND_CAPACITY: usize = 1024;

/// Keep Alive in whole seconds, the unit the MQTT field carries.
const KEEP_ALIVE_SECS: u16 = 60;

/// First wait before redialling; it doubles with each failed attempt in a row
/// up to [`RECONNECT_DELAY`], with jitter.
const FIRST_RECONNECT_DELAY: Duration = Duration::from_secs(1);
/// Longest wait between two ordinary reconnect attempts.
const RECONNECT_DELAY: Duration = Duration::from_secs(15);
/// Logins refused in a row after which the relay waits [`MAX_AUTH_BACKOFF`]
/// between attempts instead of [`RECONNECT_DELAY`].
const AUTH_FAILURE_THRESHOLD: u32 = 10;
/// Wait between logins once [`AUTH_FAILURE_THRESHOLD`] is reached. Wrong
/// credentials do not fix themselves, and a broker that locks accounts after
/// failed logins should not see one every 15 seconds for as long as the relay
/// runs.
const MAX_AUTH_BACKOFF: Duration = Duration::from_secs(300);

/// The relay's reconnect timing.
///
/// Glide's [`StandardReconnectPolicy`] for everything, except a long streak of
/// refused logins, which it would keep retrying at [`RECONNECT_DELAY`].
/// Stateless: glide's driver counts the attempts and hands them over in the
/// [`ReconnectContext`].
#[derive(Debug, Clone, Copy)]
struct RelayReconnect {
    base: StandardReconnectPolicy,
}

impl RelayReconnect {
    const fn new() -> Self {
        Self {
            base: StandardReconnectPolicy::backoff(FIRST_RECONNECT_DELAY, RECONNECT_DELAY),
        }
    }
}

impl ReconnectPolicy for RelayReconnect {
    fn delay_after(&self, outcome: &ConnectionOutcome, ctx: &ReconnectContext) -> Option<Duration> {
        if matches!(outcome, ConnectionOutcome::Auth(_))
            && ctx.same_in_row >= AUTH_FAILURE_THRESHOLD
        {
            return Some(MAX_AUTH_BACKOFF);
        }
        self.base.delay_after(outcome, ctx)
    }

    fn stable_after(&self) -> Duration {
        self.base.stable_after()
    }
}

/// First wait after a SUBSCRIBE that did not reach the broker, doubled up to
/// [`SUBSCRIBE_RETRY_MAX`]. Without the retry a single failed attempt left the
/// relay connected and deaf until the next reconnect, which on a healthy
/// connection may never come.
const SUBSCRIBE_RETRY_DELAY: Duration = Duration::from_secs(2);
const SUBSCRIBE_RETRY_MAX: Duration = Duration::from_secs(60);

/// How long the "Disconnecting" status message may hold up the shutdown.
const FAREWELL_TIMEOUT: Duration = Duration::from_secs(1);

/// How many dropped publishes to remember for diagnostics.
const UNDELIVERED_RING: usize = 32;

/// Why a publish never reached the broker.
///
/// Everything here is a message that is gone: at QoS 0 with no local queue
/// there is nothing to retry, so the only thing owed to the operator is a
/// truthful account of what was lost and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DropReason {
    /// There was no broker connection when the publish was attempted.
    Disconnected,
    /// The connection existed, but the publish did not make it onto the wire.
    SendFailed,
}

impl DropReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            DropReason::Disconnected => "broker not connected",
            DropReason::SendFailed => "publish failed",
        }
    }
}

/// A publish that was lost, kept for diagnostics.
struct Undelivered {
    topic: String,
    payload: Vec<u8>,
    reason: DropReason,
}

/// What became of this session's SUBSCRIBE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Subscriptions {
    /// The broker has not answered yet.
    Pending,
    Complete,
    /// Some filters were refused, but data still arrives.
    Incomplete,
    /// No data filter is in place, although there should be one.
    Missing,
}

/// Counted for [`crate::monitoring`].
#[derive(Debug, Default)]
pub(crate) struct MqttCounters {
    pub(crate) received: Counter,
    pub(crate) dropped_not_connected: Counter,
    pub(crate) dropped_send_failed: Counter,
}

/// The live connection, shared by everything that publishes through it: the
/// message path, the UDP listener and the `config/get` response.
pub(crate) struct MqttShared {
    client: ArcSwapOption<GlideClient>,
    /// Whether there is a live MQTT session, maintained by [`ConnectSignal`].
    ///
    /// The client handle alone does not say this: it outlives every reconnect,
    /// so it only records that [`MqttClient::connect`] once succeeded.
    session_live: AtomicBool,
    /// Which session this is, counted from one, and what it receives.
    subscriptions: Mutex<(u64, Subscriptions)>,
    /// The task that writes the status topic, stopped before the farewell.
    status_task: Mutex<Option<JoinHandle<()>>>,
    undelivered: Mutex<VecDeque<Undelivered>>,
    counters: MqttCounters,
}

impl MqttShared {
    /// A shared state with no connection yet - which is also what the UDP
    /// tests need to exercise the "the broker was not there" branch.
    pub(crate) fn new() -> Self {
        Self {
            client: ArcSwapOption::empty(),
            session_live: AtomicBool::new(false),
            subscriptions: Mutex::new((0, Subscriptions::Pending)),
            status_task: Mutex::new(None),
            undelivered: Mutex::new(VecDeque::with_capacity(UNDELIVERED_RING)),
            counters: MqttCounters::default(),
        }
    }

    /// The client handle, but only while a session is actually up.
    ///
    /// Left to itself, glide queues a publish issued without a session and sends
    /// it on the next connection - a relayed value from before the outage,
    /// arriving after it. At QoS 0 with no outbox that is not wanted, so a
    /// publish without a session is refused here and now. The client is also
    /// built with `fail_fast_when_disconnected`, which closes the window between
    /// the connection dropping and [`ConnectSignal`] hearing of it.
    fn live_client(&self) -> Option<Arc<GlideClient>> {
        if self.session_live.load(Ordering::Acquire) {
            self.client.load_full()
        } else {
            None
        }
    }

    /// The client handle regardless of session state, for shutting it down.
    fn handle(&self) -> Option<Arc<GlideClient>> {
        self.client.load_full()
    }

    /// Whether an MQTT session is up right now.
    ///
    /// Follows the session, not the existence of a handle: the handle outlives
    /// every reconnect, so on its own it would only say that connecting had
    /// worked at some point.
    pub(crate) fn connected(&self) -> bool {
        self.live_client().is_some()
    }

    /// Take the publishes that were lost, as `(topic, payload, reason)`.
    ///
    /// Draining rather than reading, because these are diagnostics: whoever
    /// looks at them is reporting them, and a second reader seeing them again
    /// would report them twice.
    pub(crate) fn take_undelivered(&self) -> Vec<(String, Vec<u8>, &'static str)> {
        lock_recover(&self.undelivered)
            .drain(..)
            .map(|entry| (entry.topic, entry.payload, entry.reason.as_str()))
            .collect()
    }

    /// Logs and remembers a publish that was lost.
    ///
    /// `detail` carries the broker/transport error where there is one - the
    /// reason alone would not tell an operator whether to look at the network or
    /// at the broker - and `source` the sender a relayed message came from.
    /// Both belong in this one line: it is the only trace a lost message leaves,
    /// and a loss reported in two half lines has to be pieced back together by
    /// hand.
    ///
    /// The address is taken as such rather than as text so that the happy path
    /// pays nothing for it. Topic and payload come from outside, so they go
    /// through `loggable`.
    fn record_drop(
        &self,
        topic: &str,
        payload: &[u8],
        reason: DropReason,
        detail: Option<&str>,
        source: Option<SocketAddr>,
    ) {
        match reason {
            DropReason::Disconnected => self.counters.dropped_not_connected.inc(),
            DropReason::SendFailed => self.counters.dropped_send_failed.inc(),
        }
        let from = match source {
            Some(addr) => format!(" from {addr}"),
            None => String::new(),
        };
        let why = match detail {
            Some(detail) => format!("{} - {}", reason.as_str(), loggable(detail)),
            None => reason.as_str().to_owned(),
        };
        warn!(
            "Dropped MQTT publish{from} ({} bytes): {why}: '{}'='{}'",
            payload.len(),
            loggable(topic),
            loggable_bytes(payload)
        );

        let mut ring = lock_recover(&self.undelivered);
        if ring.len() >= UNDELIVERED_RING {
            ring.pop_front();
        }
        ring.push_back(Undelivered {
            topic: topic.to_owned(),
            payload: payload.to_vec(),
            reason,
        });
    }

    /// Hand a message to the broker connection.
    ///
    /// Takes the buffers by value because that is what the builder wants: glide
    /// publishes a `ByteString` topic and a `Bytes` payload, both refcounted, so
    /// a caller that already owns its `String`/`Vec<u8>` can pass them straight
    /// through. Borrowing here instead meant copying every topic and every
    /// payload once more at the very end of the path, after the caller had
    /// already allocated them.
    async fn publish_on(
        client: &GlideClient,
        topic: ByteString,
        payload: Bytes,
        retain: bool,
        qos: QoS,
        user_properties: Vec<(String, String)>,
    ) -> Result<(), PublishError> {
        client
            .publish(topic, payload)
            .qos(qos)
            .retain(retain)
            .user_properties(user_properties)
            .send()
            .await
            .map(drop)
    }

    /// Logs and remembers a publish glide refused or could not complete.
    ///
    /// A `NotConnected` is the session dropping between [`Self::live_client`]
    /// and the publish, so it is reported as what it is rather than as a send
    /// failure.
    fn record_failure(
        &self,
        topic: &str,
        payload: &[u8],
        error: &PublishError,
        source: Option<SocketAddr>,
    ) {
        if matches!(error.error, ClientError::NotConnected) {
            self.record_drop(topic, payload, DropReason::Disconnected, None, source);
            return;
        }
        self.record_drop(
            topic,
            payload,
            DropReason::SendFailed,
            Some(&error.to_string()),
            source,
        );
    }

    /// Publish, or log and remember why the message was lost. Never fails
    /// silently.
    async fn deliver(
        &self,
        topic: ByteString,
        payload: Bytes,
        retain: bool,
        qos: QoS,
        user_properties: Vec<(String, String)>,
        source: Option<SocketAddr>,
    ) -> bool {
        let Some(client) = self.live_client() else {
            self.record_drop(&topic, &payload, DropReason::Disconnected, None, source);
            return false;
        };
        // Kept for the error path, where the log needs the same topic and
        // payload. Both clones are a refcount increment, not a copy.
        let result = Self::publish_on(
            &client,
            topic.clone(),
            payload.clone(),
            retain,
            qos,
            user_properties,
        )
        .await;
        match result {
            Ok(()) => true,
            Err(e) => {
                self.record_failure(&topic, &payload, &e, source);
                false
            }
        }
    }

    /// A relayed message: QoS 0, no outbox, gone if the broker is not there.
    ///
    /// `source` names the sender it came from, so the drop log says whose
    /// message was lost.
    pub(crate) async fn publish(
        &self,
        topic: ByteString,
        payload: Bytes,
        retain: bool,
        user_properties: Vec<(String, String)>,
        source: Option<SocketAddr>,
    ) {
        self.deliver(
            topic,
            payload,
            retain,
            QoS::AtMostOnce,
            user_properties,
            source,
        )
        .await;
    }

    /// The relay's own state on the status topic: retained and acknowledged.
    ///
    /// The only place where QoS 0 fire-and-forget is wrong. A state that is not
    /// retained is invisible to everyone who subscribes later, and one that is
    /// unacknowledged can be lost in the very reconnect it is meant to describe
    /// - leaving `Connected` standing while the relay is anything but.
    ///
    /// The PUBACK wait cannot stall a caller: glide bounds it with its
    /// `ack_timeout` (5s by default) and reports a timeout as an error, which is
    /// then logged and kept like any other lost publish. Returns whether the
    /// broker took it.
    pub(crate) async fn publish_status(&self, topic: &str, state: &str) -> bool {
        self.deliver(
            ByteString::from(topic),
            Bytes::copy_from_slice(state.as_bytes()),
            true,
            QoS::AtLeastOnce,
            Vec::new(),
            None,
        )
        .await
    }

    /// A new session: nothing is known about its subscriptions yet.
    fn session_started(&self) {
        let mut subscriptions = lock_recover(&self.subscriptions);
        *subscriptions = (subscriptions.0 + 1, Subscriptions::Pending);
    }

    /// What became of this session's SUBSCRIBE.
    fn record_subscriptions(&self, subscriptions: Subscriptions) {
        lock_recover(&self.subscriptions).1 = subscriptions;
    }

    pub(crate) fn subscriptions(&self) -> Subscriptions {
        lock_recover(&self.subscriptions).1
    }

    /// Sessions after the first.
    pub(crate) fn reconnects(&self) -> u64 {
        lock_recover(&self.subscriptions).0.saturating_sub(1)
    }

    pub(crate) fn counters(&self) -> &MqttCounters {
        &self.counters
    }

    /// Fire-and-forget publish for synchronous callers that cannot await.
    ///
    /// The disconnected case is settled here rather than in the spawned task, so
    /// the drop is visible to the caller as soon as this returns.
    pub(crate) fn publish_detached(self: &Arc<Self>, topic: String, payload: Vec<u8>) {
        // Both take the caller's buffer over rather than copying it, so the
        // publish and the error log share one allocation each.
        let topic = ByteString::from(topic);
        let payload = Bytes::from(payload);
        let Some(client) = self.live_client() else {
            self.record_drop(&topic, &payload, DropReason::Disconnected, None, None);
            return;
        };
        let shared = Arc::clone(self);
        tokio::spawn(async move {
            let result = Self::publish_on(
                &client,
                topic.clone(),
                payload.clone(),
                false,
                QoS::AtMostOnce,
                Vec::new(),
            )
            .await;
            if let Err(e) = result {
                shared.record_failure(&topic, &payload, &e, None);
            }
        });
    }
}

/// Tracks whether a session is up, and wakes the resubscribe task on every
/// session start.
///
/// The hook runs on the driver task and must not await, so it only sets a flag
/// and signals; the actual SUBSCRIBE happens in [`resubscribe_loop`].
///
/// Glide emits `Connected` before it returns from the initial connect and
/// again after every reconnect, and `Disconnected` before it enters the
/// reconnect backoff - which is exactly the window in which a publish has
/// nowhere to go.
struct ConnectSignal {
    shared: Arc<MqttShared>,
    notify: Arc<Notify>,
}

impl LifecycleHook for ConnectSignal {
    fn on_lifecycle(&self, phase: &SessionPhase) {
        match phase {
            SessionPhase::Connected { generation, .. } => {
                self.shared.session_started();
                self.shared.session_live.store(true, Ordering::Release);
                info!("MQTT connected (session {generation})");
                self.notify.notify_one();
            }
            SessionPhase::Disconnected(outcome) => {
                self.shared.session_live.store(false, Ordering::Release);
                warn!(
                    "MQTT disconnected: {outcome:?} - publishes are dropped while there is no \
                     connection"
                );
            }
            _ => {}
        }
    }
}

fn is_granted(reason: SubscribeAckReason) -> bool {
    matches!(
        reason,
        SubscribeAckReason::GrantedQos0
            | SubscribeAckReason::GrantedQos1
            | SubscribeAckReason::GrantedQos2
    )
}

/// What the relay claims to be on the status topic.
const STATUS_CONNECTED: &str = "Connected";
const STATUS_DEGRADED: &str = "Degraded";
const STATUS_DISCONNECTING: &str = "Disconnecting";

/// How often [`status_loop`] looks, and how long it leaves a refused publish.
const STATUS_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const STATUS_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Report what the broker granted, and sum it up.
///
/// A rejected filter is a hole nothing fills: glide's registry only learns the
/// filters the broker granted, and a retry would not change an ACL decision. So
/// the session stays up, but it must not be advertised as healthy - otherwise
/// the relay reports `Connected` while data quietly never arrives.
///
/// A refusal does not feed the reconnect backoff: it ends no connection, so
/// there is no redial to slow down, and an ACL change on the broker takes
/// effect at the next reconnect or restart either way.
///
/// `control` names the relay's own topics. They do not count as data: a relay
/// that can still be configured but receives nothing is not doing its job.
fn review_suback(
    topics: &[String],
    control: &HashSet<String>,
    reasons: &[SubscribeAckReason],
) -> Subscriptions {
    let mut rejected = 0usize;
    for (topic, reason) in topics.iter().zip(reasons) {
        if !is_granted(*reason) {
            rejected += 1;
            error!(
                "Broker rejected subscription to '{}': {reason:?} - no messages will be received \
                 on it",
                loggable(topic)
            );
        }
    }
    // `zip` would have hidden this: fewer reasons than filters means the rest
    // were never answered for, and nothing says they are in place.
    if reasons.len() != topics.len() {
        error!(
            "Broker answered {} of {} subscription(s) - the rest are unaccounted for",
            reasons.len(),
            topics.len()
        );
        rejected += topics.len().saturating_sub(reasons.len());
    }

    if rejected == 0 {
        return Subscriptions::Complete;
    }

    warn!(
        "{rejected} of {} subscription(s) are not in place - reporting {STATUS_DEGRADED} instead \
         of {STATUS_CONNECTED}",
        topics.len()
    );
    let mut data = topics
        .iter()
        .enumerate()
        .filter(|(_, topic)| !control.contains(*topic))
        .map(|(index, _)| reasons.get(index).copied().is_some_and(is_granted))
        .peekable();
    if data.peek().is_some() && !data.any(|granted| granted) {
        Subscriptions::Missing
    } else {
        Subscriptions::Incomplete
    }
}

/// The SUBSCRIBE entry for one filter.
///
/// The relay's own control topics get two options the data topics do not.
/// No Local, so a publish the relay makes itself - a UDP datagram it forwards -
/// is never delivered back to it as a command. And no retained messages at
/// subscribe time: a retained `config/restart` would otherwise restart the relay
/// on every start, forever, until someone cleared it on the broker. Both are
/// only the first line: a broader data subscription such as `#` matches the
/// same topics without them, which is why the UDP listener refuses these
/// topics and the ingress worker drops retained control messages as well.
fn subscription_for(topic: &str, control: &HashSet<String>) -> Subscription {
    let subscription = Subscription::new(topic.to_owned(), QoS::AtMostOnce);
    if control.contains(topic) {
        subscription
            .no_local(true)
            .retain_handling(RetainHandling::NoAtSubscribe)
    } else {
        subscription
    }
}

/// What the relay may claim. `Down` is `Degraded` here: the status can only be
/// published while the broker is reachable, so something still works.
fn status_for(health: &Health) -> &'static str {
    match health.status() {
        Overall::Ok => STATUS_CONNECTED,
        Overall::Degraded | Overall::Down => STATUS_DEGRADED,
    }
}

/// Keeps the status topic true, and republishes it on every new session.
///
/// The only writer while the relay runs, so that two states cannot overtake
/// each other. It asks rather than waits to be told: a websocket that dies of a
/// read timeout or a network error reports no event, only a changed state.
async fn status_loop(shared: Arc<MqttShared>, status_topic: String, monitor: Arc<Monitor>) {
    let mut ticker = tokio::time::interval(STATUS_CHECK_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut reported = None;
    loop {
        ticker.tick().await;
        let (session, subscriptions) = *lock_recover(&shared.subscriptions);
        if subscriptions == Subscriptions::Pending || !shared.connected() {
            continue;
        }
        let state = status_for(&monitor.health());
        if reported == Some((session, state)) {
            continue;
        }
        info!("Status: {state}");
        if shared.publish_status(&status_topic, state).await {
            reported = Some((session, state));
        } else {
            // A broker that refuses the status topic would otherwise be asked,
            // and the refusal logged, every second.
            tokio::time::sleep(STATUS_RETRY_DELAY).await;
        }
    }
}

/// Subscribes after every (re)connect.
///
/// Glide restores subscriptions on a reconnect by itself, but only those its
/// own registry knows, and that registry is filled from the SUBACKs of
/// application subscribes - so the first pass here is what puts the filters in
/// place at all. The later passes repeat a SUBSCRIBE glide has already sent,
/// which the broker treats as a replacement; they are kept because their answer
/// is what [`status_loop`] reports for the new session.
async fn resubscribe_loop(
    shared: Arc<MqttShared>,
    topics: Vec<String>,
    control: HashSet<String>,
    notify: Arc<Notify>,
) {
    loop {
        notify.notified().await;

        let mut delay = SUBSCRIBE_RETRY_DELAY;
        loop {
            let Some(client) = shared.live_client() else {
                debug!("Resubscribe skipped: the session was gone again already");
                break;
            };

            let filters: Vec<Subscription> = topics
                .iter()
                .map(|topic| subscription_for(topic, &control))
                .collect();

            info!("Subscribing to {} topic(s)", filters.len());
            match client.subscribe(filters).await {
                Ok(reasons) => {
                    shared.record_subscriptions(review_suback(&topics, &control, &reasons));
                    break;
                }
                Err(e) => {
                    shared.record_subscriptions(Subscriptions::Missing);
                    // Retried here rather than left to the next reconnect: the
                    // connection is up, so nothing else is going to ask again,
                    // and until a SUBSCRIBE lands the relay receives nothing.
                    error!(
                        "Subscribe failed: {e} - no messages are received until it succeeds, \
                         retrying in {}s",
                        delay.as_secs()
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        // A reconnect in the meantime: start over at once
                        // instead of sitting out the rest of the backoff.
                        _ = notify.notified() => {}
                    }
                    delay = (delay * 2).min(SUBSCRIBE_RETRY_MAX);
                }
            }
        }
    }
}

/// How long one message's writes to the Miniserver may take.
///
/// A backstop, not a policy: [`LoxClient::send_control`] has its own command
/// timeout, but a session dying between two leaves of the same message would
/// otherwise be able to hold this worker - and with it the whole inbound
/// channel - for as long as the crate takes to notice.
const BATCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Drains the inbound channel and drives the message path.
///
/// The split between control and data happens here, in Rust: a data message goes
/// to [`Core::process_data`], and only the relay's own control topics reach
/// [`ControlSink`]. What acting on one of those involves is the sink's
/// business, not this worker's - which is what keeps the data path free of it.
///
/// Sequential on purpose. Awaiting the egress means a slow Miniserver backs up
/// into the inbound channel and from there into the broker's Receive Maximum,
/// which is the behaviour worth having: the alternative is a growing pile of
/// detached tasks all writing to the same socket.
async fn ingress_worker(
    shared: Arc<MqttShared>,
    mut rx: mpsc::Receiver<InboundMessage>,
    core: Arc<Core<LoxEgress>>,
    control: Arc<dyn ControlSink>,
) {
    while let Some(message) = rx.recv().await {
        shared.counters.received.inc();
        let Some(kind) = core.control_kind(&message.topic) else {
            // Borrowed all the way through: nothing is copied out of the
            // message, and no lock is held across the awaits inside.
            if tokio::time::timeout(
                BATCH_TIMEOUT,
                core.handle_data(&message.topic, &message.payload),
            )
            .await
            .is_err()
            {
                core.counters().messages_timed_out.inc();
                warn!(
                    "Gave up forwarding '{}' after {}s; the rest of the message was dropped",
                    loggable(&message.topic),
                    BATCH_TIMEOUT.as_secs()
                );
            }
            continue;
        };

        if message.retain {
            warn!(
                "Ignored a retained message on control topic '{}': a stored command would \
                 run again on every start. Clear it on the broker (publish an empty retained \
                 message to the topic) and send the command without the retain flag.",
                loggable(&message.topic)
            );
            continue;
        }

        control.dispatch(kind, &message.payload);
    }

    info!("MQTT ingress worker stopped");
}

/// The topic the relay reports its own state on.
///
/// A function because the UDP listener needs it too: it is one of the topics a
/// datagram may not publish to.
pub(crate) fn status_topic_for(base_topic: &str) -> String {
    format!("{base_topic}status")
}

/// The relay's MQTT 5 client.
///
/// Holds what a connection is made from; the connection itself lives in
/// [`MqttShared`], which the UDP listener and the control topics also publish
/// through.
pub(crate) struct MqttClient {
    shared: Arc<MqttShared>,
    broker_url: String,
    client_id_prefix: String,
    status_topic: String,
    credentials: Option<(String, String)>,
    ack_timeout: Duration,
    tls: Option<TlsConfig>,
}

impl MqttClient {
    pub(crate) fn shared(&self) -> Arc<MqttShared> {
        Arc::clone(&self.shared)
    }
}

/// Everything [`connect_with`] needs, copied out of the client and joined by
/// the pieces the caller supplies (topics, core and control sink).
pub(crate) struct ConnectParams {
    shared: Arc<MqttShared>,
    url: String,
    status_topic: String,
    client_id: ClientId,
    credentials: Option<(String, String)>,
    ack_timeout: Duration,
    tls: Option<TlsConfig>,
    topics: Vec<String>,
    core: Arc<Core<LoxEgress>>,
    control: Arc<dyn ControlSink>,
    monitor: Arc<Monitor>,
}

/// Connect, subscribe, and start the three long-lived workers.
pub(crate) async fn connect_with(params: ConnectParams) -> Result<(), RelayError> {
    let ConnectParams {
        shared,
        url,
        status_topic,
        client_id,
        credentials,
        ack_timeout,
        tls,
        topics,
        core,
        control,
        monitor,
    } = params;

    let (tx, rx) = mpsc::channel::<InboundMessage>(INBOUND_CAPACITY);
    let notify = Arc::new(Notify::new());

    let receive_maximum = NonZeroU16::new(u16::try_from(INBOUND_CAPACITY).unwrap_or(u16::MAX))
        .expect("non-zero receive maximum");
    let command_capacity = NonZeroUsize::new(COMMAND_CAPACITY).expect("non-zero command capacity");

    let mut builder = ClientBuilder::new(&url)
        .map_err(|e| RelayError::Mqtt(format!("invalid broker url '{url}': {e}")))?
        .inbound_sink(tx)
        .reconnect(RelayReconnect::new())
        .lifecycle(ConnectSignal {
            shared: Arc::clone(&shared),
            notify: Arc::clone(&notify),
        })
        .options(move |options| {
            let options = match tls {
                Some(tls) => options.tls(tls),
                None => options,
            };
            options
                .client_id(client_id)
                .keep_alive(KEEP_ALIVE_SECS)
                .ack_timeout(ack_timeout)
                .receive_maximum(receive_maximum)
                .command_channel_capacity(command_capacity)
                .tcp_nodelay(true)
                .fail_fast_when_disconnected(true)
        });

    if let Some((user, password)) = credentials {
        builder = builder.credentials(StaticCredentials::new(user, password));
    }

    info!("Connecting to MQTT broker at {url}");
    let client = builder
        .connect()
        .await
        .map_err(|e| RelayError::Mqtt(e.to_string()))?;
    shared.client.store(Some(Arc::new(client)));

    let control_topics: HashSet<String> = topics
        .iter()
        .filter(|topic| core.control_kind(topic).is_some())
        .cloned()
        .collect();
    tokio::spawn(ingress_worker(Arc::clone(&shared), rx, core, control));
    tokio::spawn(resubscribe_loop(
        Arc::clone(&shared),
        topics,
        control_topics,
        notify,
    ));
    let status = tokio::spawn(status_loop(Arc::clone(&shared), status_topic, monitor));
    *lock_recover(&shared.status_task) = Some(status);

    Ok(())
}

/// Say goodbye on the status topic, then close the session.
///
/// The farewell is given a deadline of its own. A socket can be dead without
/// glide knowing yet - the keep-alive runs for a minute - and the publish would
/// then sit out the acknowledgement timeout. `docker stop` allows ten seconds
/// for the whole shutdown, and a status message nobody is left to receive must
/// not eat into them.
pub(crate) async fn disconnect_with(shared: Arc<MqttShared>, status_topic: String) {
    // Stopped, and waited for, first: it would otherwise report the closing
    // Miniserver session over the farewell.
    let status_task = lock_recover(&shared.status_task).take();
    if let Some(task) = status_task {
        task.abort();
        let _ = task.await;
    }
    if let Some(client) = shared.handle() {
        let farewell = shared.publish_status(&status_topic, STATUS_DISCONNECTING);
        if tokio::time::timeout(FAREWELL_TIMEOUT, farewell)
            .await
            .is_err()
        {
            warn!("Timed out announcing the shutdown on the status topic");
        }
        // Bounded by glide's own drain budget; anything still unacknowledged
        // then is reported to its publisher, not here.
        client.shutdown().await;
    }
    shared.session_live.store(false, Ordering::Release);
    shared.client.store(None);
}

impl MqttClient {
    pub(crate) fn connect_params(
        &self,
        topics: Vec<String>,
        core: Arc<Core<LoxEgress>>,
        control: Arc<dyn ControlSink>,
        monitor: Arc<Monitor>,
    ) -> ConnectParams {
        ConnectParams {
            shared: Arc::clone(&self.shared),
            url: self.broker_url.clone(),
            status_topic: self.status_topic.clone(),
            client_id: ClientId::from_prefix(&self.client_id_prefix),
            credentials: self.credentials.clone(),
            ack_timeout: self.ack_timeout,
            tls: self.tls.clone(),
            topics,
            core,
            control,
            monitor,
        }
    }

    pub(crate) fn status_topic(&self) -> String {
        self.status_topic.clone()
    }

    /// The client as the relay builds it, from the loaded configuration.
    ///
    /// Fails only on a TLS setting that cannot work, so the relay refuses to
    /// start instead of connecting some other way than the one configured.
    pub(crate) fn build(config: &AppConfig) -> Result<Self, RelayError> {
        let broker = &config.broker;
        // Glide appends a UUID, so the configured id acts as a prefix. That keeps
        // ids unique across restarts.
        let credentials = broker
            .user
            .clone()
            .filter(|u| !u.is_empty())
            .map(|u| (u, broker.password.clone().unwrap_or_default()));
        let tls = tls_config(broker)?;
        // The scheme only says what the log line says; `options.tls` is what
        // turns TLS on, with the settings above.
        let scheme = if tls.is_some() { "mqtts" } else { "mqtt" };

        Ok(MqttClient {
            shared: Arc::new(MqttShared::new()),
            broker_url: format!("{scheme}://{}:{}", broker.host, broker.port),
            client_id_prefix: broker.client_id.clone(),
            status_topic: status_topic_for(&config.general.base_topic),
            credentials,
            ack_timeout: Duration::from_secs(broker.ack_timeout.clamp(1, 300).unsigned_abs()),
            tls,
        })
    }
}

/// The broker TLS settings, or `None` for a plaintext connection.
///
/// A `tls_*` path with `tls = false` is refused rather than ignored: whoever
/// set it meant the connection to be encrypted, and quietly sending the broker
/// password in the clear instead is the one outcome they did not ask for.
fn tls_config(broker: &crate::config::BrokerConfig) -> Result<Option<TlsConfig>, RelayError> {
    let set = |value: &Option<String>| value.clone().filter(|v| !v.trim().is_empty());
    let ca_file = set(&broker.tls_ca_file);
    let server_name = set(&broker.tls_server_name);
    let client_cert = set(&broker.tls_client_cert);
    let client_key = set(&broker.tls_client_key);

    let refuse = |detail: String| Err(RelayError::Mqtt(detail));
    if !broker.tls {
        let named = [
            ("tls_ca_file", &ca_file),
            ("tls_server_name", &server_name),
            ("tls_client_cert", &client_cert),
            ("tls_client_key", &client_key),
        ]
        .into_iter()
        .find(|(_, value)| value.is_some());
        return match named {
            Some((name, _)) => refuse(format!(
                "'{name}' is set but 'tls' is off; set 'tls = true' (and the broker's TLS port), \
                 or remove '{name}'"
            )),
            None => Ok(None),
        };
    }

    let mut tls = match ca_file {
        Some(path) => TlsConfig::ca_pem_file(path),
        None => TlsConfig::system_roots(),
    };
    match (client_cert, client_key) {
        (Some(cert), Some(key)) => tls = tls.client_auth_pem_files(cert, key),
        (None, None) => {}
        (Some(_), None) => {
            return refuse("'tls_client_cert' is set without 'tls_client_key'".into());
        }
        (None, Some(_)) => {
            return refuse("'tls_client_key' is set without 'tls_client_cert'".into());
        }
    }
    if let Some(name) = server_name {
        tls = tls
            .server_name(&name)
            .map_err(|e| RelayError::Mqtt(format!("'tls_server_name' is not usable: {e}")))?;
    }
    Ok(Some(tls))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn topics() -> Vec<String> {
        vec!["home/#".to_owned(), "sensor/#".to_owned()]
    }

    fn control() -> HashSet<String> {
        HashSet::from(["r/config/set".to_owned()])
    }

    #[test]
    fn a_fully_granted_suback_reports_connected() {
        let state = review_suback(
            &topics(),
            &control(),
            &[
                SubscribeAckReason::GrantedQos0,
                SubscribeAckReason::GrantedQos1,
            ],
        );

        assert_eq!(state, Subscriptions::Complete);
    }

    /// A filter the broker refused is a hole nothing fills, so the relay must
    /// not advertise itself as healthy.
    #[test]
    fn one_rejected_filter_degrades_the_whole_session() {
        for refusal in [
            SubscribeAckReason::TopicFilterInvalid,
            SubscribeAckReason::NotAuthorized,
        ] {
            let reasons = [SubscribeAckReason::GrantedQos0, refusal];
            let state = review_suback(&topics(), &control(), &reasons);
            assert_eq!(state, Subscriptions::Incomplete, "{refusal:?}");
        }
    }

    /// Fewer reasons than filters used to vanish into `zip`, leaving the relay
    /// to report a session in which nothing was ever confirmed.
    #[test]
    fn an_unanswered_filter_is_not_taken_for_granted() {
        let reasons = [SubscribeAckReason::GrantedQos0];
        let state = review_suback(&topics(), &control(), &reasons);

        assert_eq!(state, Subscriptions::Incomplete);
    }

    /// Granted control topics do not make up for refused data: nothing arrives.
    #[test]
    fn a_session_without_data_is_told_apart() {
        use SubscribeAckReason::{GrantedQos0, NotAuthorized};
        let mut all = topics();
        all.push("r/config/set".to_owned());

        let review = |reasons: &[SubscribeAckReason]| review_suback(&all, &control(), reasons);
        assert_eq!(
            review(&[NotAuthorized, NotAuthorized, GrantedQos0]),
            Subscriptions::Missing
        );
        assert_eq!(
            review(&[GrantedQos0, GrantedQos0, NotAuthorized]),
            Subscriptions::Incomplete
        );
        // Without a data topic there is none to miss.
        let only_control = ["r/config/set".to_owned()];
        assert_eq!(
            review_suback(&only_control, &control(), &[NotAuthorized]),
            Subscriptions::Incomplete
        );
    }

    /// What was known about one session says nothing about the next.
    #[test]
    fn a_new_session_forgets_the_subscriptions() {
        let shared = MqttShared::new();
        shared.session_started();
        shared.record_subscriptions(Subscriptions::Complete);
        assert_eq!(shared.reconnects(), 0);
        shared.session_started();
        assert_eq!(shared.subscriptions(), Subscriptions::Pending);
        assert_eq!(shared.reconnects(), 1);
    }

    // -- reconnect timing ----------------------------------------------------

    fn refused_login() -> ConnectionOutcome {
        ConnectionOutcome::Auth(mqtt_glide::AuthError::not_authorized())
    }

    fn broker_gone() -> ConnectionOutcome {
        ConnectionOutcome::Transport(mqtt_glide::TransportError::Connection("refused".into()))
    }

    fn delay(outcome: &ConnectionOutcome, attempt: u32) -> Duration {
        RelayReconnect::new()
            .delay_after(outcome, &ReconnectContext::new(attempt, None))
            .expect("the relay never gives up reconnecting")
    }

    /// A broker that is down is redialled quickly at first, and never waited
    /// for longer than [`RECONNECT_DELAY`] - however long it stays down.
    #[test]
    fn an_unreachable_broker_is_retried_within_the_reconnect_delay() {
        assert!(delay(&broker_gone(), 1) <= FIRST_RECONNECT_DELAY);
        for attempt in [5, 50, 5000] {
            assert!(
                delay(&broker_gone(), attempt) <= RECONNECT_DELAY,
                "attempt {attempt}"
            );
        }
    }

    /// Wrong credentials are retried like any failure until the streak reaches
    /// the threshold, then only every [`MAX_AUTH_BACKOFF`].
    #[test]
    fn a_long_streak_of_refused_logins_backs_off() {
        assert!(delay(&refused_login(), AUTH_FAILURE_THRESHOLD - 1) <= RECONNECT_DELAY);
        assert_eq!(
            delay(&refused_login(), AUTH_FAILURE_THRESHOLD),
            MAX_AUTH_BACKOFF
        );
        assert_eq!(delay(&refused_login(), 1000), MAX_AUTH_BACKOFF);
    }

    /// The streak is of refusals in a row: a broker that was unreachable for
    /// a while and then refuses the login starts counting from that refusal.
    #[test]
    fn only_refusals_in_a_row_count_toward_the_auth_backoff() {
        let ctx = ReconnectContext::new(AUTH_FAILURE_THRESHOLD + 5, None).same_in_row(1);
        let wait = RelayReconnect::new().delay_after(&refused_login(), &ctx);
        assert!(wait.is_some_and(|wait| wait <= RECONNECT_DELAY), "{wait:?}");
    }

    // -- what a lost publish leaves behind ----------------------------------
    //
    // Relayed messages go out at QoS 0 with no outbox, so a message that cannot
    // be handed to the broker is gone. These pin down that the loss is at least
    // visible: the publish says why, and the last few stay readable.

    fn unconnected() -> MqttClient {
        let mut config = AppConfig::default();
        config.broker.host = "127.0.0.1".to_owned();
        config.broker.port = 1883;
        config.general.base_topic = "myrelay/".to_owned();
        MqttClient::build(&config).expect("a usable configuration")
    }

    /// `connected` follows the session, not the existence of a handle.
    ///
    /// It once reported the handle, which stays in place across every reconnect
    /// and therefore only ever said that connecting had worked at some point.
    #[test]
    fn connected_is_false_without_a_session() {
        assert!(!unconnected().shared().connected());
    }

    #[tokio::test]
    async fn a_publish_without_a_connection_reports_the_reason() {
        let client = unconnected();
        let shared = client.shared();

        shared
            .publish(
                ByteString::from_static("some/topic"),
                Bytes::from_static(b"value"),
                false,
                Vec::new(),
                None,
            )
            .await;
        assert_eq!(
            shared.take_undelivered(),
            vec![(
                "some/topic".to_owned(),
                b"value".to_vec(),
                "broker not connected"
            )]
        );
    }

    #[tokio::test]
    async fn the_undelivered_ring_is_drained_once() {
        let client = unconnected();
        let shared = client.shared();
        shared
            .publish(
                ByteString::from_static("some/topic"),
                Bytes::from_static(b"value"),
                false,
                Vec::new(),
                None,
            )
            .await;

        assert_eq!(shared.take_undelivered().len(), 1);
        assert!(shared.take_undelivered().is_empty());
    }

    /// The ring is bounded, so a long outage rolls the oldest samples out and
    /// what is left is the most recent - which is what a report needs.
    #[tokio::test]
    async fn the_undelivered_ring_keeps_the_newest() {
        let client = unconnected();
        let shared = client.shared();
        for i in 0..40 {
            shared
                .publish(
                    ByteString::from(format!("some/topic/{i}")),
                    Bytes::from_static(b"value"),
                    false,
                    Vec::new(),
                    None,
                )
                .await;
        }

        let kept = shared.take_undelivered();
        assert_eq!(kept.len(), UNDELIVERED_RING);
        assert_eq!(kept[0].0, "some/topic/8");
        assert_eq!(kept[kept.len() - 1].0, "some/topic/39");
    }

    /// The status topic hangs off the configured base topic.
    #[test]
    fn the_status_topic_follows_the_base_topic() {
        let mut config = AppConfig::default();
        config.general.base_topic = "somewhere/else/".to_owned();
        assert_eq!(
            MqttClient::build(&config)
                .expect("a usable configuration")
                .status_topic(),
            "somewhere/else/status"
        );
    }

    // -- broker TLS -----------------------------------------------------

    fn broker_with(edit: impl FnOnce(&mut crate::config::BrokerConfig)) -> AppConfig {
        let mut config = AppConfig::default();
        edit(&mut config.broker);
        config
    }

    fn refusal(config: &AppConfig) -> String {
        match MqttClient::build(config) {
            Ok(_) => panic!("the configuration was accepted"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn tls_is_off_unless_asked_for() {
        let client = MqttClient::build(&AppConfig::default()).expect("defaults");
        assert!(client.tls.is_none());
        assert!(
            client.broker_url.starts_with("mqtt://"),
            "{}",
            client.broker_url
        );
    }

    #[test]
    fn tls_on_trusts_the_system_roots_and_says_so_in_the_url() {
        let config = broker_with(|b| {
            b.tls = true;
            b.port = 8883;
        });
        let client = MqttClient::build(&config).expect("a TLS configuration");
        assert!(client.tls.is_some());
        assert_eq!(client.broker_url, "mqtts://localhost:8883");
    }

    /// A TLS setting with TLS off is a mistake that would send the password in
    /// the clear, so it stops the start instead of being ignored.
    #[test]
    fn a_tls_setting_without_tls_is_refused() {
        let config = broker_with(|b| b.tls_ca_file = Some("/certs/ca.pem".to_owned()));
        let message = refusal(&config);
        assert!(
            message.contains("'tls_ca_file' is set but 'tls' is off"),
            "{message}"
        );

        // An empty value is no setting, the way the file writes an unset one.
        let config = broker_with(|b| b.tls_ca_file = Some(String::new()));
        assert!(MqttClient::build(&config).expect("unset").tls.is_none());
    }

    #[test]
    fn a_client_certificate_needs_its_key_and_the_other_way_round() {
        let config = broker_with(|b| {
            b.tls = true;
            b.tls_client_cert = Some("client.pem".to_owned());
        });
        assert!(refusal(&config).contains("without 'tls_client_key'"));
        let config = broker_with(|b| {
            b.tls = true;
            b.tls_client_key = Some("client.key".to_owned());
        });
        assert!(refusal(&config).contains("without 'tls_client_cert'"));
        let config = broker_with(|b| {
            b.tls = true;
            b.tls_client_cert = Some("client.pem".to_owned());
            b.tls_client_key = Some("client.key".to_owned());
        });
        // The files are read on connect, so a pair is accepted here.
        assert!(MqttClient::build(&config).expect("a pair").tls.is_some());
    }

    #[test]
    fn the_server_name_has_to_be_a_name_or_an_address() {
        let config = broker_with(|b| {
            b.tls = true;
            b.tls_server_name = Some("broker.lan".to_owned());
        });
        assert!(MqttClient::build(&config).is_ok());
        let config = broker_with(|b| {
            b.tls = true;
            b.tls_server_name = Some("not a name".to_owned());
        });
        assert!(refusal(&config).contains("'tls_server_name' is not usable"));
    }

    /// An empty broker user means no credentials at all, not empty ones.
    #[test]
    fn an_empty_user_is_no_credentials() {
        let mut config = AppConfig::default();
        config.broker.user = Some(String::new());
        config.broker.password = Some("ignored".to_owned());
        assert!(
            MqttClient::build(&config)
                .expect("a usable configuration")
                .credentials
                .is_none()
        );

        config.broker.user = Some("someone".to_owned());
        let with = MqttClient::build(&config).expect("a usable configuration");
        assert_eq!(
            with.credentials,
            Some(("someone".to_owned(), "ignored".to_owned()))
        );
    }

    /// The default is glide's own, so leaving the field out changes nothing.
    #[test]
    fn the_ack_timeout_defaults_to_glides_and_follows_the_config() {
        let mut config = AppConfig::default();
        assert_eq!(
            MqttClient::build(&config)
                .expect("a usable configuration")
                .ack_timeout,
            mqtt_glide::DEFAULT_ACK_TIMEOUT
        );

        config.broker.ack_timeout = 30;
        assert_eq!(
            MqttClient::build(&config)
                .expect("a usable configuration")
                .ack_timeout,
            Duration::from_secs(30)
        );
    }

    // -- the control topics' subscription options and retained messages -----

    /// Only the relay's own control topics get No Local and skip retained
    /// messages; a data subscription keeps the defaults it always had.
    #[test]
    fn only_control_topics_are_subscribed_without_local_and_retained_messages() {
        let control: HashSet<String> = ["r/config/set".to_owned()].into();

        let command = subscription_for("r/config/set", &control);
        assert!(command.options.no_local);
        assert_eq!(
            command.options.retain_handling,
            RetainHandling::NoAtSubscribe
        );

        let data = subscription_for("home/#", &control);
        assert!(!data.options.no_local);
        assert_eq!(data.options.retain_handling, RetainHandling::AtSubscribe);
    }

    /// Records what reaches the control sink.
    struct RecordingSink(Mutex<Vec<crate::process::ControlTopic>>);

    impl ControlSink for RecordingSink {
        fn dispatch(&self, kind: crate::process::ControlTopic, _payload: &[u8]) {
            lock_recover(&self.0).push(kind);
        }
    }

    fn inbound(topic: &str, retain: bool) -> InboundMessage {
        // Non-exhaustive since glide 0.6: built, then the flag set.
        let mut message = InboundMessage::new(ByteString::from(topic), Bytes::from_static(b"{}"));
        message.retain = retain;
        message
    }

    /// A retained control message is a command that would run again on every
    /// start - a retained `config/restart` is a restart loop - so it never
    /// reaches the sink. The same command sent live still does.
    #[tokio::test]
    async fn a_retained_control_message_is_ignored() {
        use crate::miniserver::{LoxEgress, MsShared};
        use crate::process::testing::{BASE_TOPIC, config};

        let core = Arc::new(
            Core::new(config(), LoxEgress::new(Arc::new(MsShared::new()))).expect("a core"),
        );
        let sink = Arc::new(RecordingSink(Mutex::new(Vec::new())));
        let (tx, rx) = mpsc::channel(8);
        let worker = tokio::spawn(ingress_worker(
            Arc::new(MqttShared::new()),
            rx,
            core,
            Arc::clone(&sink) as Arc<dyn ControlSink>,
        ));

        let restart = format!("{BASE_TOPIC}config/restart");
        tx.send(inbound(&restart, true)).await.expect("sent");
        tx.send(inbound(&format!("{BASE_TOPIC}config/set"), true))
            .await
            .expect("sent");
        tx.send(inbound(&restart, false)).await.expect("sent");
        drop(tx);
        worker.await.expect("the worker ends with the channel");

        assert_eq!(
            *lock_recover(&sink.0),
            [crate::process::ControlTopic::ConfigReload],
            "only the live restart may reach the sink"
        );
    }
}
