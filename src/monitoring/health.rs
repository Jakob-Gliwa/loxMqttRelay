//! Whether the relay does its job, and if not, what is in the way.

use serde::Serialize;

use crate::miniserver::{MiniserverLink, SyncProblem, SyncState};
use crate::mqtt::Subscriptions;

/// What the verdict is made from, read once so that it fits together.
pub(super) struct Observed {
    pub(super) broker_connected: bool,
    pub(super) subscriptions: Subscriptions,
    pub(super) miniserver: MiniserverLink,
    /// `None` with `sync_with_miniserver` off.
    pub(super) sync: Option<SyncState>,
    pub(super) whitelist_entries: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Overall {
    Ok,
    /// Values arrive, but something is not as configured.
    Degraded,
    /// No value can reach the Miniserver.
    Down,
}

/// The `/health` document, field for field.
#[derive(Debug, Serialize)]
pub(crate) struct Health {
    status: Overall,
    /// Whether a value received now would reach the Miniserver.
    forwarding: bool,
    checks: Checks,
}

#[derive(Debug, Serialize)]
struct Checks {
    broker: Check,
    subscriptions: Check,
    miniserver: Check,
    whitelist_sync: SyncCheck,
}

/// One part, with a fixed code and a fixed sentence when something is wrong.
#[derive(Debug, Serialize)]
struct Check {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    since: Option<String>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    problem: Option<Problem>,
}

#[derive(Clone, Copy, Debug, Serialize)]
struct Problem {
    reason: &'static str,
    hint: &'static str,
}

#[derive(Debug, Serialize)]
struct SyncCheck {
    #[serde(flatten)]
    check: Check,
    /// Whether `sync_with_miniserver` is on at all.
    enabled: bool,
    entries_in_use: usize,
}

impl Check {
    fn from(problem: Option<Problem>) -> Self {
        Check {
            ok: problem.is_none(),
            since: None,
            problem,
        }
    }
}

const fn problem(reason: &'static str, hint: &'static str) -> Option<Problem> {
    Some(Problem { reason, hint })
}

impl Health {
    pub(super) fn of(observed: &Observed) -> Self {
        let broker = Check::from(if observed.broker_connected {
            None
        } else {
            problem(
                "not_connected",
                "No session with the MQTT broker; the relay keeps trying",
            )
        });
        // What the last session was granted says nothing once it is gone.
        let subscriptions = if observed.broker_connected {
            observed.subscriptions
        } else {
            Subscriptions::Pending
        };
        let miniserver = Check::from(match observed.miniserver {
            MiniserverLink::Connected => None,
            MiniserverLink::NotStarted => problem(
                "not_connected",
                "The relay is starting or stopping; there is no session with the Miniserver",
            ),
            MiniserverLink::Reconnecting => problem(
                "not_connected",
                "No session with the Miniserver; the relay keeps trying",
            ),
            MiniserverLink::GaveUp => problem(
                "gave_up",
                "The relay stopped reconnecting, usually because the user was refused; the log says why. Fix it and restart the relay",
            ),
        });
        let whitelist_sync = SyncCheck::of(observed);

        // With the sync on, an empty list lets nothing through.
        let blocked = observed.sync.is_some() && observed.whitelist_entries == 0;
        let receiving = matches!(
            subscriptions,
            Subscriptions::Complete | Subscriptions::Incomplete
        );
        let forwarding = broker.ok && receiving && miniserver.ok && !blocked;

        let subscriptions = Check::from(match subscriptions {
            Subscriptions::Complete => None,
            Subscriptions::Pending => problem(
                "pending",
                "The broker has not confirmed the subscriptions yet",
            ),
            Subscriptions::Incomplete => problem(
                "partly_refused",
                "The broker refused some subscriptions; check its access rules",
            ),
            Subscriptions::Missing => problem(
                "none_in_place",
                "The broker confirmed no subscription; check its access rules",
            ),
        });

        let complete = subscriptions.ok && whitelist_sync.check.ok;
        Health {
            status: match (forwarding, complete) {
                (true, true) => Overall::Ok,
                (true, false) => Overall::Degraded,
                (false, _) => Overall::Down,
            },
            forwarding,
            checks: Checks {
                broker,
                subscriptions,
                miniserver,
                whitelist_sync,
            },
        }
    }

    pub(crate) fn status(&self) -> Overall {
        self.status
    }

    pub(super) fn broker_ok(&self) -> bool {
        self.checks.broker.ok
    }

    pub(super) fn subscriptions_ok(&self) -> bool {
        self.checks.subscriptions.ok
    }

    pub(super) fn miniserver_ok(&self) -> bool {
        self.checks.miniserver.ok
    }

    pub(super) fn whitelist_sync_ok(&self) -> bool {
        self.checks.whitelist_sync.check.ok
    }
}

impl SyncCheck {
    fn of(observed: &Observed) -> Self {
        let mut check = Check::from(None);
        match &observed.sync {
            None => {}
            Some(SyncState {
                failing: Some((since, reason)),
                ..
            }) => {
                check = Check::from(Some(describe(*reason)));
                check.since = jiff::Timestamp::from_second(*since)
                    .ok()
                    .map(|at| at.to_string());
            }
            Some(SyncState {
                last_success: None, ..
            }) => {
                check = Check::from(problem(
                    "pending",
                    "The first whitelist sync has not finished yet",
                ));
            }
            Some(_) => {}
        }
        SyncCheck {
            check,
            enabled: observed.sync.is_some(),
            entries_in_use: observed.whitelist_entries,
        }
    }
}

fn describe(reason: SyncProblem) -> Problem {
    let (reason, hint) = match reason {
        SyncProblem::AccessDenied => (
            "access_denied",
            "The Miniserver user needs admin rights for the whitelist sync",
        ),
        SyncProblem::NotConnected => (
            "not_connected",
            "The session with the Miniserver was gone; the next reconnect syncs again",
        ),
        SyncProblem::LoadFailed => (
            "load_failed",
            "The Miniserver configuration could not be loaded; the log says why",
        ),
        SyncProblem::Unreadable => (
            "unreadable",
            "The Miniserver configuration could not be read; the log says why",
        ),
        SyncProblem::NoInputs => (
            "no_inputs",
            "The Miniserver configuration names no virtual inputs",
        ),
    };
    Problem { reason, hint }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_well() -> Observed {
        Observed {
            broker_connected: true,
            subscriptions: Subscriptions::Complete,
            miniserver: MiniserverLink::Connected,
            sync: Some(SyncState {
                last_success: Some(1),
                failing: None,
            }),
            whitelist_entries: 161,
        }
    }

    fn failing(reason: SyncProblem) -> Option<SyncState> {
        Some(SyncState {
            last_success: None,
            failing: Some((1_798_041_731, reason)),
        })
    }

    fn status(observed: &Observed) -> Overall {
        Health::of(observed).status()
    }

    #[test]
    fn all_well_is_ok() {
        assert_eq!(status(&all_well()), Overall::Ok);
    }

    /// The document as documented, byte for byte.
    #[test]
    fn a_failed_sync_is_degraded_and_says_why() {
        let health = Health::of(&Observed {
            sync: failing(SyncProblem::AccessDenied),
            ..all_well()
        });
        assert_eq!(health.status(), Overall::Degraded);
        assert_eq!(
            serde_json::to_string(&health).expect("a document"),
            concat!(
                r#"{"status":"degraded","forwarding":true,"checks":{"#,
                r#""broker":{"ok":true},"subscriptions":{"ok":true},"miniserver":{"ok":true},"#,
                r#""whitelist_sync":{"ok":false,"since":"2026-12-23T16:02:11Z","#,
                r#""reason":"access_denied","#,
                r#""hint":"The Miniserver user needs admin rights for the whitelist sync","#,
                r#""enabled":true,"entries_in_use":161}}}"#,
            )
        );
    }

    /// Without a single entry the failed sync is not a blemish but the end.
    #[test]
    fn an_empty_whitelist_is_down_only_with_the_sync_on() {
        let mut observed = Observed {
            sync: failing(SyncProblem::NoInputs),
            whitelist_entries: 0,
            ..all_well()
        };
        assert_eq!(status(&observed), Overall::Down);
        // Off, an empty list means "forward everything".
        observed.sync = None;
        assert_eq!(status(&observed), Overall::Ok);
    }

    #[test]
    fn a_lost_connection_on_either_side_is_down() {
        for observed in [
            Observed {
                broker_connected: false,
                ..all_well()
            },
            Observed {
                miniserver: MiniserverLink::Reconnecting,
                ..all_well()
            },
            Observed {
                miniserver: MiniserverLink::GaveUp,
                ..all_well()
            },
            Observed {
                miniserver: MiniserverLink::NotStarted,
                ..all_well()
            },
        ] {
            assert_eq!(status(&observed), Overall::Down);
        }
    }

    #[test]
    fn subscriptions_are_down_only_when_none_is_in_place() {
        for (subscriptions, expected) in [
            (Subscriptions::Complete, Overall::Ok),
            (Subscriptions::Incomplete, Overall::Degraded),
            (Subscriptions::Missing, Overall::Down),
            (Subscriptions::Pending, Overall::Down),
        ] {
            let observed = Observed {
                subscriptions,
                ..all_well()
            };
            assert_eq!(status(&observed), expected, "{subscriptions:?}");
        }
    }

    /// A session that is gone took its subscriptions along.
    #[test]
    fn subscriptions_are_not_vouched_for_without_a_broker() {
        let health = Health::of(&Observed {
            broker_connected: false,
            ..all_well()
        });
        assert!(!health.subscriptions_ok());
    }
}
