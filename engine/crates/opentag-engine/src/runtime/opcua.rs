//! The OPC UA server (#50), its certificates and what the API shows of it.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};
use tracing::error;

use opentag_api::{CertAction, CertFailure, TraceFailure, TraceRequest};
use opentag_core::config::{OpcUaServerCfg, PollerConfig};
use opentag_core::health::State;
use opentag_core::secrets;
use opentag_core::sync::{lock, rlock};
use opentag_core::system_tags::NorthState;
use opentag_core::worker::fence_closed;
use opentag_north_opcua::trace::{self, TraceOptions};
use opentag_north_opcua::trust::{self, TrustError};
use opentag_north_opcua::{OpcUaNorth, OpcUaStatus, KIND};

use super::agent::{Fingerprint, NorthAgent, Slot};
use super::Poller;

/// `ServiceLevel` of a node without a pair.
const ALONE: u8 = 255;

pub(super) struct OpcUaAgent {
    slot: Slot,
    /// What the server reports; `None` while it is disabled.
    status: Mutex<Option<OpcUaStatus>>,
    level: Arc<AtomicU8>,
}

impl Default for OpcUaAgent {
    fn default() -> Self {
        Self { slot: Slot::default(), status: Mutex::new(None), level: Arc::new(AtomicU8::new(ALONE)) }
    }
}

impl OpcUaAgent {
    /// What clients read as `ServiceLevel`: with a pair 200 on the active node, 100 on a standby and 0 on a node that is
    /// neither (RFC 0003 §9). A client that follows it goes to the other server by itself.
    pub fn set_level(&self, level: u8) {
        self.level.store(level, Ordering::SeqCst);
    }

    /// `GET /api/v1/opcua-server/status`.
    pub fn status_json(&self, cfg: &OpcUaServerCfg) -> Value {
        if let Some(status) = &*lock(&self.status) {
            return status.snapshot();
        }
        // disabled, or the status of a server that was never started: the configured limits, nothing running
        let mut described = opentag_north_opcua::status::describe(cfg);
        described["running"] = json!(false);
        described["last_error"] = Value::Null;
        described
    }

    /// Its line of `GET /api/v1/north-servers`.
    pub fn summary(&self, cfg: &OpcUaServerCfg) -> Value {
        let status = self.status_json(cfg);
        json!({"name": KIND, "enabled": status["enabled"], "running": status["running"],
               "port": endpoint_port(&cfg.endpoint), "connections": status["sessions"]["current"].as_u64().unwrap_or(0),
               "last_error": status["last_error"]})
    }

    /// What `/health` says of it.
    pub fn health(&self, cfg: &OpcUaServerCfg) -> Value {
        let status = lock(&self.status);
        json!({"enabled": cfg.enabled, "running": status.as_ref().is_some_and(OpcUaStatus::running),
               "connections": status.as_ref().map_or(0, OpcUaStatus::sessions)})
    }
}

#[async_trait]
impl NorthAgent for OpcUaAgent {
    fn name(&self) -> &'static str {
        KIND
    }

    fn slot(&self) -> &Slot {
        &self.slot
    }

    fn on_standby(&self) -> bool {
        true
    }

    /// Started again when its settings or the devices changed: the address space is built from the devices. Clients reconnect.
    async fn start(&self, engine: &Poller) {
        let cfg = rlock(&engine.loaded).poller.opcua_server.clone();
        let devices = engine.publish_devices();
        // what can be written is in the address space, so the switch of the writes starts it again as well
        #[cfg(feature = "writes")]
        let writer = super::client_writes::Writer::of(engine, &cfg);
        #[cfg(not(feature = "writes"))]
        let writer: Option<Arc<dyn opentag_north_opcua::clientwrite::TagWriter>> = None;
        let from = Fingerprint { settings: json!([cfg, writer.is_some()]), devices: devices.clone() };
        let Some(mut run) = self.slot.restart_from(from).await else { return };
        *lock(&self.status) = None;
        if !cfg.enabled {
            return;
        }
        let endpoint = cfg.endpoint.clone();
        let failed = OpcUaStatus::new(&cfg);
        let server = match OpcUaNorth::new(cfg, devices, &secrets::value) {
            Ok(server) => server,
            Err(e) => {
                error!(endpoint = %endpoint, error = %e, "opcua_server_start_failed");
                // the status page says why instead of showing nothing
                failed.set_error(e);
                *lock(&self.status) = Some(failed);
                return;
            }
        };
        let mut server = server
            .with_service_level(self.level.clone())
            .with_dynamic_tags(engine.dynamic.clone())
            .with_dynamic_gate(can_be_asked(engine))
            .with_client_rates(&engine.client_rates);
        // the alarms of the node are shown to OPC UA clients as Alarms and Conditions events (read-only, D-582)
        if let Ok(alarms) = engine.alarms.service() {
            server = server.with_alarms(alarms);
        }
        if let Some(writer) = writer {
            server = server.with_writer(writer);
        }
        *lock(&self.status) = Some(server.status());
        run.spawn(Box::new(server), engine.north_context(KIND));
    }

    fn folders(&self, cfg: &PollerConfig) -> Vec<NorthState> {
        if !cfg.opcua_server.enabled {
            return Vec::new();
        }
        let mut folder = NorthState::new("opcua_server", "opcua_server");
        // a server that has not been started yet is not running, with no error
        if let Some(status) = &*lock(&self.status) {
            folder.running = status.running();
            folder.clients = status.sessions();
            folder.last_error = status.last_error();
        }
        vec![folder]
    }
}

/// Whether a device can be asked now: this node holds its lease and the device is not demoted. A Read of a new dynamic tag
/// waits for its first value only then.
fn can_be_asked(engine: &Poller) -> Arc<dyn Fn(&str) -> bool + Send + Sync> {
    let (me, fence) = (engine.me.clone(), engine.fence.clone());
    Arc::new(move |id: &str| {
        let health = me.upgrade().and_then(|engine| engine.worker_for(id)).and_then(|worker| worker.health(id));
        !fence_closed(&fence) && health.is_none_or(|h| h.state != State::Demoted)
    })
}

/// `GET /api/v1/opcua-server/certificates`.
pub(super) fn certificates(cfg: &OpcUaServerCfg) -> Result<Value, String> {
    if !cfg.security_policies.iter().any(|p| p != "None") {
        return Err("the OPC UA server offers no secure policy, so it has no certificates (security_policies)".into());
    }
    Ok(trust::list(&trust::pki_root(cfg)))
}

/// Trust, reject or delete one client certificate.
pub(super) fn certificate_action(
    cfg: &OpcUaServerCfg,
    thumbprint: &str,
    action: CertAction,
) -> Result<Value, CertFailure> {
    if cfg.trusted_certs_dir.as_deref().is_some_and(|d| !d.is_empty()) && action != CertAction::Delete {
        return Err(CertFailure::Conflict(
            "the trust list is the folder trusted_certs_dir: put the certificate in it or remove it there".into(),
        ));
    }
    let pki = trust::pki_root(cfg);
    let done = match action {
        CertAction::Trust => trust::trust(&pki, thumbprint),
        CertAction::Reject => trust::reject(&pki, thumbprint),
        CertAction::Delete => trust::remove(&pki, thumbprint).map(|()| Value::Null),
    };
    done.map_err(|e| match e {
        TrustError::NotFound => CertFailure::NotFound,
        TrustError::BadThumbprint => CertFailure::BadThumbprint,
        TrustError::Io(m) => CertFailure::Failed(m),
    })
}

/// Only the OPC UA server has a protocol trace (#137).
fn traced(server: &str) -> Result<(), TraceFailure> {
    if server == KIND {
        Ok(())
    } else {
        Err(TraceFailure::UnknownServer)
    }
}

/// `POST /api/v1/diagnostics/north/opcua/trace`.
pub(super) fn trace_start(
    agent: &OpcUaAgent,
    server: &str,
    request: TraceRequest,
    who: &str,
    record: &mut dyn FnMut(&Value) -> Result<(), String>,
) -> Result<Value, TraceFailure> {
    traced(server)?;
    if !lock(&agent.status).as_ref().is_some_and(OpcUaStatus::running) {
        return Err(TraceFailure::Conflict("the OPC UA server is not running".into()));
    }
    if trace::global().active() {
        return Err(TraceFailure::Conflict("a trace runs already: stop it first".into()));
    }
    let TraceRequest { duration_s, max_entries_per_s, max_nodes, include_values } = request;
    record(&json!({"duration_s": duration_s, "max_entries_per_s": max_entries_per_s, "max_nodes": max_nodes,
                   "include_values": include_values}))
    .map_err(TraceFailure::NotRecorded)?;
    let options = TraceOptions { duration_s, max_entries_per_s, max_nodes, include_values };
    trace::global().start(options, who).map_err(|why| TraceFailure::Conflict(why.into()))
}

pub(super) fn trace_stop(
    server: &str,
    record: &mut dyn FnMut(&Value) -> Result<(), String>,
) -> Result<Value, TraceFailure> {
    traced(server)?;
    // ending a capture does not wait for the audit log: it is ended even when that cannot be written, and the answer says so
    let recorded = record(&json!({}));
    let mut status = trace::global().stop();
    if let Err(why) = recorded {
        status["warning"] = json!(format!("not written to the audit log: {why}"));
    }
    Ok(status)
}

pub(super) fn trace_read(server: &str, after: u64, limit: usize) -> Result<Value, TraceFailure> {
    traced(server)?;
    Ok(trace::global().read(after, limit))
}

/// The port of an `opc.tcp://host:port/path` endpoint.
fn endpoint_port(endpoint: &str) -> Option<u16> {
    let rest = endpoint.split_once("://").map_or(endpoint, |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or(rest);
    authority.rsplit_once(':').and_then(|(_, p)| p.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_port_of_an_opc_tcp_endpoint_is_read_for_the_north_server_list() {
        assert_eq!(endpoint_port("opc.tcp://0.0.0.0:4840/opentag"), Some(4840));
        assert_eq!(endpoint_port("opc.tcp://plant.example:48010"), Some(48010));
        assert_eq!(endpoint_port("opc.tcp://[::1]:4841/x"), Some(4841));
        assert_eq!(endpoint_port("opc.tcp://host/path"), None);
    }
}
