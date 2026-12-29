//! What the running OPC UA server reports about itself: the numbers behind `GET /api/v1/opcua-server/status`, the
//! `_System._North.opcua_server.*` system tags and `/metrics` (`opcua_sessions`, `opcua_subscriptions`,
//! `opcua_monitored_items`, `opcua_refused_total{reason}`, `opcua_auth_failures_total`). The handle is made before
//! the server starts and outlives it: a server that could not start is still described, with its error.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex};

use prometheus::{IntCounter, IntCounterVec, IntGauge, Opts};
use serde_json::{json, Value as Json};

use opentag_core::config::OpcUaServerCfg;
use opentag_core::metrics::METRICS;
use opentag_core::sync::lock;

struct Gauges {
    sessions: IntGauge,
    subscriptions: IntGauge,
    items: IntGauge,
    refused: IntCounterVec,
    auth_failures: IntCounter,
    dynamic_tags: IntGauge,
    dynamic_refused: IntCounterVec,
}

static G: LazyLock<Gauges> = LazyLock::new(|| {
    let gauge = |name: &str, help: &str| {
        let g = IntGauge::new(name, help).expect("metric");
        METRICS.registry.register(Box::new(g.clone())).expect("register");
        g
    };
    let refused = IntCounterVec::new(
        Opts::new("opcua_refused_total", "OPC UA requests refused because a configured limit was reached, by reason"),
        &["reason"],
    )
    .expect("metric");
    METRICS.registry.register(Box::new(refused.clone())).expect("register");
    let auth_failures =
        IntCounter::new("opcua_auth_failures_total", "OPC UA user logins refused (wrong or unknown user, anonymous)")
            .expect("metric");
    METRICS.registry.register(Box::new(auth_failures.clone())).expect("register");
    let dynamic_refused = IntCounterVec::new(
        Opts::new(
            "opcua_dynamic_refused_total",
            "Dynamic tags (TAG-13) an OPC UA client asked for and did not get, by reason (anonymous, cap, invalid)",
        ),
        &["reason"],
    )
    .expect("metric");
    METRICS.registry.register(Box::new(dynamic_refused.clone())).expect("register");
    // the series exist at zero whether the feature is on or not
    for reason in DYNAMIC_REFUSALS {
        dynamic_refused.with_label_values(&[reason]);
    }
    Gauges {
        dynamic_tags: gauge(
            "opcua_dynamic_tags",
            "Dynamic tags (TAG-13) the OPC UA server holds now, over every device",
        ),
        dynamic_refused,
        sessions: gauge("opcua_sessions", "OPC UA client sessions open"),
        subscriptions: gauge("opcua_subscriptions", "OPC UA subscriptions open"),
        items: gauge("opcua_monitored_items", "OPC UA monitored items open"),
        refused,
        auth_failures,
    }
});

/// The `reason` labels of `opcua_dynamic_refused_total`.
pub const DYNAMIC_REFUSALS: [&str; 3] = ["anonymous", "cap", "invalid"];

#[derive(Default)]
struct Inner {
    dynamic_tags: AtomicUsize,
    dynamic_refused: [AtomicU64; 3],
    running: AtomicBool,
    sessions: AtomicU32,
    subscriptions: AtomicU32,
    items: AtomicUsize,
    refused_items: AtomicU64,
    rejected_requests: AtomicU32,
    security_rejected: AtomicU32,
    auth_failures: AtomicU64,
    last_error: Mutex<Option<String>>,
    /// The configuration the numbers are read against: limits and security, never a secret.
    config: Mutex<Json>,
}

/// A cheap handle: clone it into the server, the runtime and the API.
#[derive(Clone, Default)]
pub struct OpcUaStatus(Arc<Inner>);

impl OpcUaStatus {
    pub fn new(cfg: &OpcUaServerCfg) -> Self {
        let s = Self::default();
        *lock(&s.0.config) = describe(cfg);
        LazyLock::force(&G);
        s
    }

    pub(crate) fn set_running(&self, running: bool) {
        self.0.running.store(running, Relaxed);
        if !running {
            self.set_sessions(0, 0);
            self.set_items(0);
            self.set_dynamic_tags(0);
        }
    }

    /// Record why the server is not serving (a start that failed, a server that ended).
    pub fn set_error(&self, error: impl Into<String>) {
        *lock(&self.0.last_error) = Some(error.into());
    }

    pub(crate) fn set_sessions(&self, sessions: u32, subscriptions: u32) {
        self.0.sessions.store(sessions, Relaxed);
        self.0.subscriptions.store(subscriptions, Relaxed);
        G.sessions.set(i64::from(sessions));
        G.subscriptions.set(i64::from(subscriptions));
    }

    pub(crate) fn set_rejected(&self, rejected: u32, security_rejected: u32) {
        self.0.rejected_requests.store(rejected, Relaxed);
        self.0.security_rejected.store(security_rejected, Relaxed);
    }

    pub(crate) fn set_items(&self, items: usize) {
        self.0.items.store(items, Relaxed);
        G.items.set(i64::try_from(items).unwrap_or(i64::MAX));
    }

    pub(crate) fn item_refused(&self) {
        self.0.refused_items.fetch_add(1, Relaxed);
        G.refused.with_label_values(&["monitored_items"]).inc();
    }

    /// Dynamic tags held now (TAG-13).
    pub(crate) fn set_dynamic_tags(&self, n: usize) {
        self.0.dynamic_tags.store(n, Relaxed);
        G.dynamic_tags.set(i64::try_from(n).unwrap_or(i64::MAX));
    }

    /// A dynamic tag was refused: `reason` is one of [`DYNAMIC_REFUSALS`].
    pub(crate) fn dynamic_refused(&self, reason: &str) {
        if let Some(i) = DYNAMIC_REFUSALS.iter().position(|r| *r == reason) {
            self.0.dynamic_refused[i].fetch_add(1, Relaxed);
            G.dynamic_refused.with_label_values(&[reason]).inc();
        }
    }

    pub fn dynamic_tags(&self) -> usize {
        self.0.dynamic_tags.load(Relaxed)
    }

    pub(crate) fn auth_failed(&self) {
        self.0.auth_failures.fetch_add(1, Relaxed);
        G.auth_failures.inc();
    }

    pub fn running(&self) -> bool {
        self.0.running.load(Relaxed)
    }

    pub fn sessions(&self) -> u32 {
        self.0.sessions.load(Relaxed)
    }

    pub fn last_error(&self) -> Option<String> {
        lock(&self.0.last_error).clone()
    }

    /// `GET /api/v1/opcua-server/status`.
    pub fn snapshot(&self) -> Json {
        let c = lock(&self.0.config).clone();
        let lim = |k: &str| c["limits"][k].clone();
        json!({
            "enabled": c["enabled"],
            "running": self.running(),
            "last_error": self.last_error(),
            "endpoint": c["endpoint"],
            "sessions": {"current": self.0.sessions.load(Relaxed), "max": lim("max_sessions")},
            "subscriptions": {"current": self.0.subscriptions.load(Relaxed),
                              "max_per_session": lim("max_subscriptions_per_session")},
            "monitored_items": {"current": self.0.items.load(Relaxed), "max": lim("max_monitored_items"),
                                "max_per_subscription": lim("max_monitored_items_per_subscription"),
                                "refused": self.0.refused_items.load(Relaxed)},
            "dynamic_tags": {
                "current": self.0.dynamic_tags.load(Relaxed),
                "refused": {
                    "anonymous": self.0.dynamic_refused[0].load(Relaxed),
                    "cap": self.0.dynamic_refused[1].load(Relaxed),
                    "invalid": self.0.dynamic_refused[2].load(Relaxed),
                },
            },
            "auth_failures": self.0.auth_failures.load(Relaxed),
            "rejected_requests": self.0.rejected_requests.load(Relaxed),
            "security_rejected_requests": self.0.security_rejected.load(Relaxed),
            "limits": c["limits"],
            "security": c["security"],
        })
    }
}

/// The settings page and the status read the same description: limits and security, secrets never.
pub fn describe(cfg: &OpcUaServerCfg) -> Json {
    let users = usize::from(cfg.username_env.as_deref().is_some_and(|s| !s.is_empty())) + cfg.users.len();
    json!({
        "enabled": cfg.enabled,
        "endpoint": cfg.endpoint,
        "limits": {
            "max_sessions": cfg.max_sessions,
            "max_subscriptions_per_session": cfg.max_subscriptions_per_session,
            "max_monitored_items": cfg.max_monitored_items,
            "max_monitored_items_per_subscription": cfg.max_monitored_items_per_subscription,
            "min_publishing_interval_ms": cfg.min_publishing_interval_ms,
            "min_sampling_interval_ms": cfg.min_sampling_interval_ms,
            "max_queue_size": cfg.max_queue_size,
            "max_notifications_per_publish": cfg.max_notifications_per_publish,
            "max_queued_notifications": cfg.max_queued_notifications,
            "max_session_timeout_s": cfg.max_session_timeout_s,
            "max_references_per_browse": cfg.max_references_per_browse,
        },
        "security": {
            "policies": cfg.security_policies,
            "none_offered": cfg.security_policies.iter().any(|p| p == "None"),
            "anonymous": cfg.anonymous,
            "dynamic_tags_anonymous": cfg.dynamic_tags_anonymous,
            "users": users,
            "x509_users": cfg.x509_users,
            // with a role that is worth something once the node lets this server write (RFC 0002)
            "writers": cfg.write_roles().count(),
            "allow_insecure_remote": cfg.allow_insecure_remote,
            "pki_dir": cfg.pki_dir,
            "certificate": cfg.certificate,
            "trusted_certs_dir": cfg.trusted_certs_dir,
            "trust_required": true,
        },
    })
}
