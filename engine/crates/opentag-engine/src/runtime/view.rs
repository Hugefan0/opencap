//! What the API asks of the engine ([`EngineView`]). A feature answers in its own file; the questions about the process, the
//! project and one device are answered here.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Map, Value};

use opentag_alarms::Service as Alarms;
use opentag_api::{
    BrowseFailure, BrowseTarget, CertAction, CertFailure, DerivedFailure, DiscoveryFailure, DiscoveryRequest,
    DiscoveryRun, EngineView, FieldCheckFailure, FieldCheckRequest, HistoryFailure, HistoryRequest, OutboxFailure,
    OutboxOp, ReadOnceError, StreamFailure, StreamOp, TraceFailure, TraceRequest,
};
use opentag_core::chunks::Chunks;
use opentag_core::config::connection_edit::Trial;
use opentag_core::config::loader::from_json;
use opentag_core::config::timing::connect_limit;
use opentag_core::config::{config_revision, Device};
use opentag_core::driver::{BrowseRequest, BrowseResult};
use opentag_core::dynamic::slot_name;
use opentag_core::eventlog::{self, EventQuery};
use opentag_core::registry::{device_plan_json, plan_device, DevicePlan};
use opentag_core::sync::rlock;
use opentag_core::value::iso_utc;
use opentag_core::worker::ReadOnceError as WorkerError;

use super::channels::device_status_json;
use super::probe::values_json;
use super::{derived, logger, opcua, Poller};
use crate::{check, support};

/// What an action writes to the audit log before it is done.
type Audit<'a> = &'a mut dyn FnMut(&Value) -> Result<(), String>;

#[async_trait]
impl EngineView for Poller {
    // --- the process ------------------------------------------------------------

    fn about(&self) -> Value {
        support::about()
    }

    fn support(&self) -> Value {
        support::support_info(Some(config_revision(&self.config_dir)))
    }

    fn health(&self) -> Value {
        self.health_json()
    }

    fn readiness(&self) -> Value {
        self.readiness_json()
    }

    fn metrics(&self) -> Chunks {
        self.refresh_outbox_metrics();
        self.streams.refresh_metrics();
        let mut text = Chunks::new();
        opentag_core::metrics::write(&mut text).expect("the text has room for everything");
        text
    }

    fn events(&self, query: &EventQuery) -> Value {
        eventlog::global().query(query)
    }

    fn system_tags(&self, prefix: &str) -> Value {
        json!({"items": self.systags.items(prefix), "revision": config_revision(&self.config_dir)})
    }

    fn system_tags_at(&self, paths: &[String]) -> Value {
        json!({"items": self.systags.items_at(paths), "revision": config_revision(&self.config_dir)})
    }

    fn system_tag_names(&self, prefix: &str) -> Vec<(String, &'static str)> {
        self.systags.names(prefix)
    }

    fn redundancy(&self) -> Value {
        self.pair_json()
    }

    async fn redundancy_switchover(&self, who: &str) -> Result<Value, String> {
        self.switch_over(who).await
    }

    fn standby_peer(&self) -> Option<String> {
        self.active_peer()
    }

    // --- the project ------------------------------------------------------------

    fn config_status(&self) -> Value {
        self.config_status_json()
    }

    fn validate(&self, site: Option<&str>, verbose: bool) -> Value {
        check::check_report(&self.config_dir, site, verbose, &self.factory)
    }

    async fn reload_by(&self, who: &str, via: &str) -> Result<Value, String> {
        self.reload_as(Some((who, via))).await
    }

    fn drivers(&self) -> Vec<Value> {
        opentag_drivers::catalogue_entries()
    }

    fn check_device_tags(&self, device: &Value) -> Vec<(String, String)> {
        let Ok(device) = from_json::<Device>(device.clone()) else {
            return Vec::new(); // the model check of the write reports what is wrong with the document
        };
        plan_device(&device, &self.factory).invalid().into_iter().collect()
    }

    fn check_device_config(&self, device: &Value) -> Option<String> {
        let device: Device = from_json(device.clone()).ok()?;
        opentag_drivers::catalogue_entry(&device.driver)?; // a driver this build lacks is not judged
        (self.factory)(&device).err()
    }

    async fn test_device(&self, device: Value) -> Result<Value, String> {
        self.test_device_json(device).await
    }

    async fn test_connection(&self, trial: Trial) -> Result<Value, String> {
        super::streams::trial::try_connection(trial).await
    }

    async fn field_check(&self, device_id: &str, request: FieldCheckRequest) -> Result<Value, FieldCheckFailure> {
        self.field_check_json(device_id, request).await
    }

    async fn browse_device(&self, target: BrowseTarget, request: BrowseRequest) -> Result<BrowseResult, BrowseFailure> {
        self.browse(target, request).await
    }

    fn discovery_start(
        &self,
        request: DiscoveryRequest,
        record: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<DiscoveryRun, DiscoveryFailure> {
        self.start_discovery(request, record)
    }

    fn discovery_state(&self, channel: &str) -> Option<DiscoveryRun> {
        self.discovery.state(channel)
    }

    async fn discovery_cancel(&self, channel: &str, who: &str) -> Option<DiscoveryRun> {
        self.discovery.cancel(channel, who).await
    }

    // --- the devices that run ---------------------------------------------------

    fn channels_summary(&self) -> Value {
        self.channels_summary_json()
    }

    fn device_detail(&self, device_id: &str) -> Option<Value> {
        if let Some(device) = self.derived_device(device_id) {
            return Some(json!({
                "id": device.id, "channel": device.channel, "driver": device.driver, "host": "", "port": 0,
                "enabled": true, "tags": device.tags.len(), "blocks": 0, "bad_config": [], "plan_error": null,
                "topic": device.publish.topic, "sub_device_id": device.publish.sub_device_id,
                "state": "ok", "last_good": null, "errors": 0, "connected": true,
                "qualities": self.store.qualities(device_id),
            }));
        }
        let worker = self.worker_for(device_id)?;
        let plan = self.device_plan_of(device_id)?;
        let device = &plan.device;
        let (connect, from) = connect_limit(device, plan.connect_timeout);
        let mut out = json!({
            "id": device.id, "channel": device.channel, "driver": device.driver, "host": device.host, "port": device.port,
            "enabled": device.enabled, "tags": device.tags.len(), "blocks": plan.blocks(),
            "bad_config": plan.invalid().keys().cloned().collect::<Vec<_>>(), "plan_error": plan.error,
            "topic": device.publish.topic, "sub_device_id": device.publish.sub_device_id,
            "connect_timeout": {"effective_ms": connect.as_millis() as u64, "source": from.as_str()},
            "qualities": self.store.qualities(device_id),
        });
        if let (Value::Object(out), Value::Object(status)) = (&mut out, device_status_json(&worker, device_id)) {
            out.extend(status);
        }
        Some(out)
    }

    fn device_values(&self, device_id: &str) -> Option<Value> {
        self.has_values(device_id).then(|| Value::Object(values_json(&self.store.snapshot(device_id))))
    }

    fn device_values_of(&self, device_id: &str, tags: &[&str]) -> Option<Value> {
        self.has_values(device_id).then(|| {
            let values = self.store.snapshot(device_id);
            let one = |name: &&str| Some(((*name).to_string(), values.get(name)?.to_api_json()));
            Value::Object(tags.iter().filter_map(one).collect())
        })
    }

    fn device_system_values(&self, device_id: &str) -> Option<Value> {
        let (channel, device) = device_id.split_once('/')?;
        Some(Value::Object(self.systags.device_values(channel, device)))
    }

    fn device_dtypes(&self, device_id: &str, include_system: bool) -> Option<Map<String, Value>> {
        let of = |device: &Device| -> Map<String, Value> {
            device.tags.iter().map(|t| (t.name.clone(), json!(t.dtype))).collect()
        };
        if let Some(device) = self.derived_device(device_id) {
            return Some(of(&device));
        }
        let mut out = of(&self.device_plan_of(device_id)?.device);
        if include_system {
            let (channel, device) = device_id.split_once('/')?;
            out.extend(self.systags.device_dtypes(channel, device));
        }
        Some(out)
    }

    fn live_version(&self, device_id: &str) -> Option<u64> {
        self.has_values(device_id).then(|| self.store.version(device_id))
    }

    fn device_plan(&self, device_id: &str) -> Option<Value> {
        self.worker_for(device_id)?;
        let plan = self.device_plan_of(device_id)?;
        Some(device_plan_json(&plan, rlock(&self.loaded).poller.check.est_rtt_ms))
    }

    fn device_dynamic_tags(&self, device_id: &str) -> Option<Value> {
        self.worker_for(device_id)?;
        let (cfg, tags) = self.dynamic.list(device_id)?;
        let slot = slot_name(device_id);
        let items: Vec<Value> = tags
            .into_iter()
            .map(|t| {
                let now = self.store.get(&slot, &t.key);
                json!({
                    "key": t.key,
                    "address": t.address,
                    "dtype": t.dtype.as_str(),
                    "dims": t.dims,
                    "created": iso_utc(t.created),
                    "last_used": iso_utc(t.last_used),
                    "items": t.items,
                    "value": now.as_ref().and_then(|v| v.value.as_ref()).map_or(Value::Null, |v| v.to_json()),
                    "quality": now.as_ref().map_or("stale", |v| v.quality.as_str()),
                })
            })
            .collect();
        Some(
            json!({"enabled": cfg.enabled, "max": cfg.max, "idle_s": cfg.idle_s, "count": items.len(), "items": items}),
        )
    }

    async fn device_identity(&self, device_id: &str) -> Result<Value, ReadOnceError> {
        let worker = self.worker_for(device_id).ok_or(ReadOnceError::UnknownDevice)?;
        let identity = worker.identity(device_id).await.map_err(read_failure)?;
        Ok(json!({"connected": identity.is_some(), "identity": identity.unwrap_or_default()}))
    }

    async fn read_once(&self, device_id: &str) -> Result<Value, ReadOnceError> {
        let worker = self.worker_for(device_id).ok_or(ReadOnceError::UnknownDevice)?;
        let values = worker.read_once(device_id).await.map_err(read_failure)?;
        Ok(Value::Object(values_json(&values)))
    }

    // --- the features -----------------------------------------------------------

    fn alarms(&self) -> Result<Arc<Alarms>, String> {
        self.alarms.service()
    }

    fn derived_state(&self) -> Value {
        self.derived.state_json()
    }

    fn derived_reset_total(&self, id: &str, value: f64, audit: Audit) -> Result<Value, DerivedFailure> {
        // the running configuration decides what exists (a tag created on disk and not reloaded yet is not here)
        let spec = rlock(&self.loaded).derived.iter().find(|s| s.id == id).cloned().ok_or(DerivedFailure::NotFound)?;
        self.derived.reset_total(&spec, value, audit)
    }

    fn logger_status(&self) -> Value {
        self.logger.status_json()
    }

    fn logger_backlog(&self, destination: &str, limit: usize) -> Option<Value> {
        self.logger.backlog(destination, limit)
    }

    fn logger_history(&self, req: &HistoryRequest) -> Result<Value, HistoryFailure> {
        logger::history_json(req)
    }

    fn streams_status(&self) -> Value {
        self.streams_json()
    }

    fn stream_metrics(&self, id: &str) -> Option<Value> {
        self.streams.metrics_json(id)
    }

    fn stream_outbox(&self, id: &str, limit: usize) -> Option<Value> {
        self.streams.outbox_json(id, limit)
    }

    fn stream_dead(&self, id: &str, limit: usize) -> Option<Value> {
        self.streams.dead_json(id, limit)
    }

    fn stream_control(&self, id: &str, op: &StreamOp, audit: Audit) -> Result<Value, StreamFailure> {
        self.streams.control(id, op, audit)
    }

    fn outboxes(&self) -> Value {
        self.outboxes_json()
    }

    fn outbox(&self, agent: &str) -> Option<Value> {
        self.outbox_status_json(agent)
    }

    fn outbox_control(&self, agent: &str, op: &OutboxOp, audit: Audit) -> Result<Value, OutboxFailure> {
        self.control_outbox(agent, op, audit)
    }

    fn opcua_server(&self) -> Value {
        self.opcua.status_json(&rlock(&self.loaded).poller.opcua_server)
    }

    fn opcua_certificates(&self) -> Result<Value, String> {
        opcua::certificates(&rlock(&self.loaded).poller.opcua_server)
    }

    fn opcua_certificate_action(&self, thumbprint: &str, action: CertAction) -> Result<Value, CertFailure> {
        let cfg = rlock(&self.loaded).poller.opcua_server.clone();
        opcua::certificate_action(&cfg, thumbprint, action)
    }

    fn trace_start(
        &self,
        server: &str,
        request: TraceRequest,
        who: &str,
        record: &mut dyn FnMut(&Value) -> Result<(), String>,
    ) -> Result<Value, TraceFailure> {
        opcua::trace_start(&self.opcua, server, request, who, record)
    }

    fn trace_stop(
        &self,
        server: &str,
        record: &mut dyn FnMut(&Value) -> Result<(), String>,
    ) -> Result<Value, TraceFailure> {
        opcua::trace_stop(server, record)
    }

    fn trace_read(&self, server: &str, after: u64, limit: usize) -> Result<Value, TraceFailure> {
        opcua::trace_read(server, after, limit)
    }

    fn north_server_status(&self, name: &str) -> Option<Value> {
        self.server_status_json(name)
    }

    fn north_servers(&self) -> Value {
        self.servers_json()
    }
}

impl Poller {
    /// The virtual device `device_id`, if it is one that holds derived tags.
    fn derived_device(&self, device_id: &str) -> Option<Device> {
        if !self.derived.is_device(device_id) {
            return None;
        }
        derived::devices(&rlock(&self.loaded)).into_iter().find(|d| d.id == device_id)
    }

    /// Does the tag store hold values of this device: is it polled, or one of derived tags?
    fn has_values(&self, device_id: &str) -> bool {
        self.derived.is_device(device_id) || self.worker_for(device_id).is_some()
    }

    fn device_plan_of(&self, device_id: &str) -> Option<Arc<DevicePlan>> {
        rlock(&self.channels).registry.plans.get(device_id).cloned()
    }
}

fn read_failure(e: WorkerError) -> ReadOnceError {
    match e {
        WorkerError::UnknownDevice(..) => ReadOnceError::UnknownDevice,
        other => ReadOnceError::Failed(other.to_string()),
    }
}
