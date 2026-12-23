//! What the relay says about itself to whoever watches it.
//!
//! Three answers over plain HTTP, served by [`server`]: `/health` for a person
//! or a container health check, `/live` for a supervisor that only wants to know
//! whether the process runs, and `/metrics` for Prometheus. The MQTT status topic
//! goes by the same [`Health`] as `/health`, so the two cannot disagree.
//!
//! The endpoint has no login. So it names no topic, no input, no address and no
//! error text - only counts and the fixed reason codes in [`health`]. The rest is
//! in the log.
//!
//! The counters live with the code that counts, and [`Monitor`] reads them when
//! it is asked; nothing here runs on the message path.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::miniserver::{LoxEgress, MsShared};
use crate::mqtt::MqttShared;
use crate::process::Core;
use crate::udp::UdpCounters;

mod health;
mod server;

pub(crate) use health::{Health, Overall};
pub use server::healthcheck;
pub(crate) use server::{Server, start};

/// A count that only goes up. Relaxed, because nothing is ordered by it.
#[derive(Debug, Default)]
pub(crate) struct Counter(AtomicU64);

impl Counter {
    pub(crate) fn inc(&self) {
        self.add(1);
    }

    pub(crate) fn add(&self, count: u64) {
        self.0.fetch_add(count, Ordering::Relaxed);
    }

    pub(crate) fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Seconds since 1970, the unit Prometheus wants timestamps in.
pub(crate) fn unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
        .unwrap_or(0)
}

/// The relay's parts, as far as they have something to report.
pub(crate) struct Monitor {
    started: Instant,
    mqtt: Arc<MqttShared>,
    miniserver: Arc<MsShared>,
    core: Arc<Core<LoxEgress>>,
    udp: Arc<UdpCounters>,
    sync_enabled: bool,
}

impl Monitor {
    pub(crate) fn new(
        mqtt: Arc<MqttShared>,
        miniserver: Arc<MsShared>,
        core: Arc<Core<LoxEgress>>,
        udp: Arc<UdpCounters>,
        sync_enabled: bool,
    ) -> Self {
        Monitor {
            started: Instant::now(),
            mqtt,
            miniserver,
            core,
            udp,
            sync_enabled,
        }
    }

    pub(crate) fn health(&self) -> Health {
        Health::of(&health::Observed {
            broker_connected: self.mqtt.connected(),
            subscriptions: self.mqtt.subscriptions(),
            miniserver: self.miniserver.link(),
            sync: self.sync_enabled.then(|| self.miniserver.sync_state()),
            whitelist_entries: self.core.whitelist_len(),
        })
    }

    /// Everything countable, in the Prometheus text format.
    ///
    /// A value that is not known is left out rather than reported as zero: a
    /// sync that is switched off has not failed, and a round trip nobody has
    /// measured did not take no time.
    fn prometheus(&self) -> String {
        let health = self.health();
        let mut out = Exposition::default();

        out.gauge(
            "build_info",
            "The running version",
            &[(concat!("version=\"", env!("CARGO_PKG_VERSION"), "\""), 1.0)],
        );
        out.gauge(
            "uptime_seconds",
            "Seconds since the relay started",
            &[("", self.started.elapsed().as_secs_f64())],
        );

        out.flag(
            "broker_connected",
            "Whether there is an MQTT session",
            health.broker_ok(),
        );
        out.flag(
            "subscriptions_complete",
            "Whether the broker granted every subscription",
            health.subscriptions_ok(),
        );
        out.flag(
            "miniserver_connected",
            "Whether there is a websocket session with the Miniserver",
            health.miniserver_ok(),
        );
        if self.sync_enabled {
            let sync = self.miniserver.sync_state();
            out.flag(
                "whitelist_sync_ok",
                "Whether the last whitelist sync succeeded",
                health.whitelist_sync_ok(),
            );
            if let Some(at) = sync.last_success {
                out.gauge(
                    "whitelist_last_sync_timestamp_seconds",
                    "When the whitelist was last synced successfully",
                    &[("", at as f64)],
                );
            }
        }
        out.gauge(
            "whitelist_entries",
            "Inputs on the whitelist in use",
            &[("", self.core.whitelist_len() as f64)],
        );

        let forwarded = self.core.counters();
        out.counter(
            "mqtt_messages_received",
            "MQTT messages received, control topics included",
            &[("", &self.mqtt.counters().received)],
        );
        out.counter(
            "mqtt_messages_dropped",
            "MQTT messages lost before or while their values were forwarded",
            &[
                (
                    "reason=\"miniserver_not_connected\"",
                    &forwarded.messages_not_connected,
                ),
                (
                    "reason=\"whitelist_empty\"",
                    &forwarded.messages_whitelist_empty,
                ),
                ("reason=\"timeout\"", &forwarded.messages_timed_out),
            ],
        );
        out.counter(
            "miniserver_values_sent",
            "Values handed to the Miniserver websocket, which does not confirm them",
            &[("", &forwarded.sent)],
        );
        out.counter(
            "values_filtered",
            "Values held back by configuration; a message whose own topic is filtered counts once",
            &[
                ("reason=\"whitelist\"", &forwarded.filtered_whitelist),
                (
                    "reason=\"subscription_filter\"",
                    &forwarded.filtered_subscription,
                ),
                (
                    "reason=\"do_not_forward\"",
                    &forwarded.filtered_do_not_forward,
                ),
            ],
        );
        out.counter(
            "values_dropped",
            "Values lost on the way to the Miniserver",
            &[
                (
                    "reason=\"miniserver_not_connected\"",
                    &forwarded.dropped_not_connected,
                ),
                ("reason=\"send_failed\"", &forwarded.dropped_send_failed),
                ("reason=\"not_sendable\"", &forwarded.dropped_not_sendable),
            ],
        );
        out.counter(
            "mqtt_publishes_dropped",
            "MQTT publishes that never reached the broker",
            &[
                (
                    "reason=\"broker_not_connected\"",
                    &self.mqtt.counters().dropped_not_connected,
                ),
                (
                    "reason=\"send_failed\"",
                    &self.mqtt.counters().dropped_send_failed,
                ),
            ],
        );
        out.counter(
            "udp_datagrams_received",
            "UDP datagrams received, rejected ones included",
            &[("", &self.udp.received)],
        );
        out.counter(
            "udp_datagrams_rejected",
            "UDP datagrams that were not published",
            &[
                ("reason=\"sender\"", &self.udp.rejected_sender),
                ("reason=\"format\"", &self.udp.rejected_format),
                ("reason=\"topic\"", &self.udp.rejected_topic),
                ("reason=\"backlog\"", &self.udp.rejected_backlog),
            ],
        );

        out.count(
            "mqtt_reconnects",
            "MQTT sessions after the first",
            self.mqtt.reconnects(),
        );
        let client = self.miniserver.client_metrics();
        out.count(
            "miniserver_reconnects",
            "Websocket sessions after the first",
            client.as_ref().map_or(0, |client| client.reconnects),
        );
        out.count(
            "miniserver_command_timeouts",
            "Commands the Miniserver did not answer in time",
            client.as_ref().map_or(0, |client| client.command_timeouts),
        );
        out.counter(
            "whitelist_sync_failures",
            "Whitelist syncs that failed",
            &[("", self.miniserver.sync_failures())],
        );
        if let Some(rtt) = client.and_then(|client| client.last_keepalive_rtt_ms) {
            out.gauge(
                "miniserver_keepalive_rtt_seconds",
                "Round trip of the last websocket keepalive",
                &[("", rtt / 1000.0)],
            );
        }
        out.0
    }
}

/// Prometheus text, one family at a time.
///
/// Labels are passed ready-made: all of them are literals, so there is nothing
/// to escape - and nothing from a message that could end up in one.
#[derive(Default)]
struct Exposition(String);

impl Exposition {
    fn family(&mut self, name: &str, kind: &str, help: &str) {
        let _ = writeln!(self.0, "# HELP loxmqttrelay_{name} {help}");
        let _ = writeln!(self.0, "# TYPE loxmqttrelay_{name} {kind}");
    }

    fn sample(&mut self, name: &str, labels: &str, value: impl std::fmt::Display) {
        let _ = if labels.is_empty() {
            writeln!(self.0, "loxmqttrelay_{name} {value}")
        } else {
            writeln!(self.0, "loxmqttrelay_{name}{{{labels}}} {value}")
        };
    }

    fn gauge(&mut self, name: &str, help: &str, samples: &[(&str, f64)]) {
        self.family(name, "gauge", help);
        for (labels, value) in samples {
            self.sample(name, labels, value);
        }
    }

    fn flag(&mut self, name: &str, help: &str, on: bool) {
        self.gauge(name, help, &[("", if on { 1.0 } else { 0.0 })]);
    }

    fn counter(&mut self, name: &str, help: &str, samples: &[(&str, &Counter)]) {
        let name = format!("{name}_total");
        self.family(&name, "counter", help);
        for (labels, counter) in samples {
            self.sample(&name, labels, counter.get());
        }
    }

    /// A counter somebody else keeps.
    fn count(&mut self, name: &str, help: &str, value: u64) {
        let name = format!("{name}_total");
        self.family(&name, "counter", help);
        self.sample(&name, "", value);
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::process::CoreConfig;

    /// A monitor over parts that have never connected to anything.
    pub(crate) fn monitor(config: CoreConfig, sync_enabled: bool) -> Monitor {
        let miniserver = Arc::new(MsShared::new());
        let core = Core::new(config, LoxEgress::new(Arc::clone(&miniserver))).expect("a core");
        Monitor::new(
            Arc::new(MqttShared::new()),
            miniserver,
            Arc::new(core),
            Arc::default(),
            sync_enabled,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::miniserver::SyncProblem;
    use crate::process::testing::config;

    /// Every line is a comment or `name{labels} value`, every family is
    /// announced once, and every counter ends in `_total`.
    #[test]
    fn the_metrics_are_well_formed() {
        let text = testing::monitor(config(), true).prometheus();
        let mut families = std::collections::HashMap::new();
        for line in text.lines() {
            if let Some(family) = line.strip_prefix("# TYPE ") {
                let (name, kind) = family.split_once(' ').expect("a kind");
                assert!(families.insert(name, kind).is_none(), "{name} twice");
                assert_eq!(name.ends_with("_total"), kind == "counter", "{line}");
                continue;
            }
            if line.starts_with("# HELP ") {
                continue;
            }
            let (series, value) = line.rsplit_once(' ').expect("a value");
            assert!(value.parse::<f64>().is_ok(), "{line}");
            let name = series.split('{').next().expect("a name");
            assert!(name.starts_with("loxmqttrelay_"), "{line}");
            assert!(families.contains_key(name), "{name} was not announced");
        }
        assert!(text.ends_with('\n'));
        assert!(text.contains("loxmqttrelay_values_filtered_total{reason=\"whitelist\"} 0\n"));
    }

    /// Unknown is not zero.
    #[test]
    fn what_is_not_known_is_left_out() {
        let text = testing::monitor(config(), false).prometheus();
        for absent in [
            "whitelist_sync_ok",
            "whitelist_last_sync",
            "keepalive_rtt_seconds",
        ] {
            assert!(!text.contains(absent), "{absent}: {text}");
        }
        let text = testing::monitor(config(), true).prometheus();
        assert!(text.contains("loxmqttrelay_whitelist_sync_ok 0\n"));
        assert!(!text.contains("whitelist_last_sync"), "{text}");
    }

    #[test]
    fn a_sync_shows_up() {
        let monitor = testing::monitor(config(), true);
        monitor.miniserver.record_sync(Ok(()));
        let text = monitor.prometheus();
        assert!(text.contains("loxmqttrelay_whitelist_sync_ok 1\n"));
        assert!(text.contains("loxmqttrelay_whitelist_last_sync_timestamp_seconds 1"));

        monitor
            .miniserver
            .record_sync(Err(SyncProblem::AccessDenied));
        let text = monitor.prometheus();
        assert!(text.contains("loxmqttrelay_whitelist_sync_ok 0\n"));
        assert!(text.contains("loxmqttrelay_whitelist_sync_failures_total 1\n"));
        assert!(text.contains("loxmqttrelay_whitelist_last_sync_timestamp_seconds 1"));
    }
}
