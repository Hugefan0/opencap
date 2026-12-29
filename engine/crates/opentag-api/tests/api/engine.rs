//! An engine that polls one device, for the tests that do not need one of their own.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Map, Value};

use opentag_api::{
    BrowseFailure, BrowseTarget, DerivedFailure, EngineView, FieldCheckFailure, FieldCheckRequest, ReadOnceError,
};
use opentag_core::chunks::Chunks;
use opentag_core::config::connection_edit::Trial;
use opentag_core::config::DType;
use opentag_core::driver::{BrowseNode, BrowseRequest, BrowseResult};
use opentag_core::eventlog::{EventQuery, EventRing};

use crate::client::{people, Api};

/// The device it polls: with a space and a `/` in its id.
pub const DEV: &str = "Site 001/8 PUMP";

#[derive(Default)]
pub struct Engine {
    pub reloads: AtomicUsize,
    /// How often the device was asked who it is.
    pub identity_asks: AtomicUsize,
    /// Is the device connected?
    pub connected: AtomicBool,
}

/// The API of such an engine, without a configuration.
pub fn api() -> (Api, Arc<Engine>) {
    let engine = Arc::new(Engine::default());
    (Api::bare(engine.clone(), people()), engine)
}

#[async_trait]
impl EngineView for Engine {
    fn health(&self) -> Value {
        json!({"status": "ok", "mqtt_connected": true})
    }

    fn metrics(&self) -> Chunks {
        let mut text = Chunks::new();
        text.write_all(b"# HELP poll_requests_total x\n").unwrap();
        text
    }

    /// Ready after the first reload.
    fn readiness(&self) -> Value {
        let ready = self.reloads.load(Ordering::SeqCst) > 0;
        json!({"ready": ready, "waiting": if ready { json!([]) } else { json!([DEV]) }})
    }

    fn about(&self) -> Value {
        json!({"product": "opentag", "engine": "rust"})
    }

    fn support(&self) -> Value {
        json!({"product": "opentag", "config_revision": "0123456789abcdef"})
    }

    async fn reload_by(&self, who: &str, via: &str) -> Result<Value, String> {
        self.reloads.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"started": [], "restarted": ["X"], "stopped": [], "unchanged": [], "who": who, "via": via}))
    }

    fn events(&self, query: &EventQuery) -> Value {
        let log = EventRing::new(10);
        let events = [("info", "device.online"), ("warning", "device.offline"), ("error", "mqtt_disconnected")];
        for (second, (level, event)) in (1..).zip(events) {
            let time = format!("2026-01-01T00:00:0{second}.000000Z");
            log.push_line(&json!({"timestamp": time, "level": level, "event": event}).to_string());
        }
        log.query(query)
    }

    fn validate(&self, site: Option<&str>, verbose: bool) -> Value {
        json!({"ok": site.is_none(), "site": site, "verbose": verbose})
    }

    fn drivers(&self) -> Vec<Value> {
        vec![json!({"name": "modbus_tcp", "transport": "tcp", "supports_identity": true, "supports_browse": false,
                    "supports_discovery": false, "params_schema": {"type": "object"}, "dtypes": ["int16"], "address_examples": ["400001"],
                    "address_help": [{"area": "Holding registers", "form": "4xxxxx", "example": "400001", "dtype": "int16"}]})]
    }

    // ------------------------------------------------------------------------------------------------ the device

    fn channels_summary(&self) -> Value {
        json!([{"name": "Site 001", "devices": [{"id": DEV, "state": "ok"}]}])
    }

    fn device_detail(&self, id: &str) -> Option<Value> {
        (id == DEV).then(|| json!({"id": id, "state": "ok"}))
    }

    fn device_values(&self, id: &str) -> Option<Value> {
        (id == DEV).then(|| json!({"FLOW_1": {"value": 1.5, "quality": "good", "source_ts": null}}))
    }

    fn device_system_values(&self, id: &str) -> Option<Value> {
        (id == DEV).then(|| json!({"_System._Error": {"value": false, "quality": "good", "source_ts": null}}))
    }

    fn device_dtypes(&self, id: &str, with_system: bool) -> Option<Map<String, Value>> {
        let mut dtypes = Map::from_iter([("FLOW_1".to_string(), json!("float32"))]);
        if with_system {
            dtypes.insert("_System._Error".into(), "bool".into());
        }
        (id == DEV).then_some(dtypes)
    }

    fn device_plan(&self, id: &str) -> Option<Value> {
        (id == DEV).then(|| json!({"id": id, "blocks": 1, "block_plan": []}))
    }

    async fn read_once(&self, id: &str) -> Result<Value, ReadOnceError> {
        if id != DEV {
            return Err(ReadOnceError::UnknownDevice);
        }
        Ok(json!({"FLOW_1": {"value": 2.0, "quality": "good", "source_ts": null}}))
    }

    async fn device_identity(&self, id: &str) -> Result<Value, ReadOnceError> {
        match id {
            DEV => {
                self.identity_asks.fetch_add(1, Ordering::SeqCst);
                let connected = self.connected.load(Ordering::SeqCst);
                let identity = if connected { json!({"vendor": "ACME"}) } else { json!({}) };
                Ok(json!({"connected": connected, "identity": identity}))
            }
            "Site 001/BOOM" => Err(ReadOnceError::Failed("the identity request timed out".into())),
            _ => Err(ReadOnceError::UnknownDevice),
        }
    }

    async fn test_device(&self, device: Value) -> Result<Value, String> {
        if device["driver"] == "bad" {
            return Err("device: unknown driver".into());
        }
        Ok(json!({"ok": true, "echo": device["host"]}))
    }

    /// Busy with a folder; of the rest it says with how many secrets it was asked.
    async fn test_connection(&self, trial: Trial) -> Result<Value, String> {
        match trial.connection.kind() {
            "file" => Err("other connections are being tried right now".into()),
            kind => Ok(json!({"ok": false, "message": kind, "elapsed_ms": 1, "secrets": trial.secrets.len()})),
        }
    }

    async fn browse_device(&self, target: BrowseTarget, request: BrowseRequest) -> Result<BrowseResult, BrowseFailure> {
        let id = match target {
            BrowseTarget::Device(id) => id,
            BrowseTarget::Unsaved(device) if device["driver"] == "bad" => {
                return Err(BrowseFailure::Invalid("device: unknown driver".into()))
            }
            BrowseTarget::Unsaved(_) => "unsaved".into(),
        };
        match id.as_str() {
            "Site 001/NOPE" => Err(BrowseFailure::UnknownDevice),
            "Site 001/S7" => Err(BrowseFailure::Unsupported("s7: S7 has no tag-list service".into())),
            "Site 001/DOWN" => Err(BrowseFailure::Failed("connect failed: refused".into())),
            _ => Ok(BrowseResult {
                nodes: vec![
                    BrowseNode::folder("Program:Main", request.parent.clone(), "Program:Main", true),
                    BrowseNode::tag("Count", None, "Count", "Count", Some(DType::Int32)),
                    BrowseNode::tag("Depth", None, "Depth", "Depth", Some(DType::Float32)),
                ],
                truncated: request.depth > 1,
                notes: vec![format!("limit {}", request.limit)],
            }),
        }
    }

    async fn field_check(&self, id: &str, request: FieldCheckRequest) -> Result<Value, FieldCheckFailure> {
        match id {
            "Site 001/NOPE" => Err(FieldCheckFailure::UnknownDevice),
            "Site 001/NOCHECK" => Err(FieldCheckFailure::Unsupported("the check is not offered".into())),
            _ if request.expect.as_deref() == Some("bad") => {
                Err(FieldCheckFailure::Invalid("expected values: row 1: no tag".into()))
            }
            _ => Ok(json!({"failed": false, "report": {"report": "opentag-field-check", "cycles": request.cycles,
                           "redact_names": request.redact_names}, "markdown": "# report", "log": ["pass config"]})),
        }
    }

    // --------------------------------------------------------------------------------------------- a derived tag

    /// `total` is a totalizer, `calc` is none, and the state file of `stuck` cannot be written.
    fn derived_reset_total(
        &self,
        id: &str,
        value: f64,
        record: &mut dyn FnMut(&Value) -> Result<(), String>,
    ) -> Result<Value, DerivedFailure> {
        match id {
            "total" => {
                record(&json!({"derived": id, "previous": 12.5, "value": value})).map_err(DerivedFailure::Audit)?;
                Ok(json!({"id": id, "previous": 12.5, "value": value, "persists": true, "saved": true}))
            }
            "calc" => Err(DerivedFailure::NotATotalizer(format!("the derived tag {id:?} is not a totalizer"))),
            "stuck" => Err(DerivedFailure::Persist("derived-state.json: read-only file system".into())),
            _ => Err(DerivedFailure::NotFound),
        }
    }
}
