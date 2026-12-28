//! What the API can try out with a device before or while it is polled: read it once, run the field check, list what is in it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use opentag_api::{BrowseFailure, BrowseTarget, FieldCheckFailure, FieldCheckRequest};
use opentag_core::config::device_files::check_unsaved;
use opentag_core::config::loader::from_json;
use opentag_core::config::{read_config, Channel, Device};
use opentag_core::driver::{BrowseRequest, BrowseResult, DriverError};
use opentag_core::registry::plan_device;
use opentag_core::store::{Snapshot, TagStore};
use opentag_core::sync::rlock;
use opentag_core::value::Quality;
use opentag_core::worker::{BrowseError, ChannelWorker, WorkerOptions};

use super::Poller;
use crate::fieldcheck;

/// The device a request describes, checked as the loader checks one.
fn device_from(value: Value) -> Result<Device, String> {
    let device: Device = from_json(value).map_err(|e| format!("device: {e}"))?;
    device.validate().map_err(|e| format!("device: {e}"))?;
    Ok(device)
}

impl Poller {
    /// The device of a request that is not in the project. It names no file that the project does not (D-772).
    fn unsaved(&self, device: Value) -> Result<Device, String> {
        check_unsaved(&self.config_dir, &device)?;
        device_from(device)
    }

    /// A worker for one device, apart from the project and the tag store: it does what it is asked and polls nothing. `Err`: the
    /// driver refuses the settings of the device.
    fn worker_apart(&self, device: Device) -> Result<Arc<ChannelWorker>, String> {
        let plan = plan_device(&device, &self.factory);
        if let Some(e) = plan.error {
            return Err(e);
        }
        let plans = [(device.id.clone(), Arc::new(plan))].into_iter().collect();
        let channel = Channel { name: device.channel.clone(), enabled: true, description: None, devices: vec![device] };
        let store = Arc::new(TagStore::new());
        Ok(ChannelWorker::new(&channel, &plans, store, self.factory.clone(), WorkerOptions::default()))
    }

    /// `POST /api/v1/devices/test`: read a device that need not be in the project. A device that does not answer is a result, not
    /// an error.
    pub(super) async fn test_device_json(&self, device: Value) -> Result<Value, String> {
        let device = self.unsaved(device)?;
        let started = Instant::now();
        let failed = |stage: &str, error: String| {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            Ok(json!({"ok": false, "stage": stage, "error": error, "elapsed_ms": elapsed_ms}))
        };
        let (id, timeout_ms) = (device.id.clone(), u64::try_from(device.timeout_ms).unwrap_or(3000));
        let limit = Duration::from_millis(timeout_ms.saturating_mul(4).clamp(2000, 30_000));
        if device.tags.is_empty() {
            // Nothing to read, so the connection itself is the test: a dead address must not pass for a good one.
            let mut driver = match (self.factory)(&device) {
                Ok(driver) => driver,
                Err(e) => return failed("plan", e.to_string()),
            };
            let connected = tokio::time::timeout(limit, driver.connect()).await;
            driver.close().await;
            return match connected {
                Err(_) => failed("read", format!("no answer within {} ms", limit.as_millis())),
                Ok(Err(e)) => failed("read", e.to_string()),
                Ok(Ok(())) => Ok(json!({"ok": true, "stage": "read", "tags": 0, "good": 0, "values": {},
                                        "elapsed_ms": started.elapsed().as_millis() as u64})),
            };
        }
        let worker = match self.worker_apart(device) {
            Ok(worker) => worker,
            Err(e) => return failed("plan", e),
        };
        let read = tokio::time::timeout(limit, worker.read_once(&id)).await;
        worker.stop().await;
        let values = match read {
            Err(_) => return failed("read", format!("no answer within {} ms", limit.as_millis())),
            Ok(Err(e)) => return failed("read", e.to_string()),
            Ok(Ok(values)) => values,
        };
        let good = values.values().filter(|tv| tv.quality == Quality::Good).count();
        Ok(json!({"ok": good == values.len(), "stage": "read", "tags": values.len(), "good": good,
                  "values": values_json(&values), "elapsed_ms": started.elapsed().as_millis() as u64}))
    }

    /// `POST /api/v1/devices/{id}/field-check`: the report of `opentag-engine field-check` for a device of the project.
    pub(super) async fn field_check_json(
        &self,
        device_id: &str,
        request: FieldCheckRequest,
    ) -> Result<Value, FieldCheckFailure> {
        let (_, project) = read_config(&self.config_dir)
            .await
            .map_err(|e| FieldCheckFailure::Unsupported(format!("the configuration does not load: {e}")))?;
        if !project.devices().any(|d| d.id == device_id) {
            return Err(FieldCheckFailure::UnknownDevice);
        }
        let options = fieldcheck::Options {
            config_dir: self.config_dir.clone(),
            device_id: device_id.to_string(),
            expect: None,
            expect_text: request.expect,
            cycles: request.cycles,
            interval_ms: None,
            redact: true,
            redact_names: request.redact_names,
        };
        let mut log: Vec<String> = Vec::new();
        let outcome = fieldcheck::run(&options, &self.factory, &mut |line| log.push(line))
            .await
            .map_err(|e| FieldCheckFailure::Invalid(format!("{e:#}")))?;
        let markdown = fieldcheck::render_markdown(&outcome.report);
        Ok(json!({"failed": outcome.failed, "report": outcome.report, "markdown": markdown, "log": log}))
    }

    /// `POST /api/v1/devices/browse` and `/devices/{id}/browse`. A device that is polled is asked over the connection it has.
    pub(super) async fn browse(
        &self,
        target: BrowseTarget,
        request: BrowseRequest,
    ) -> Result<BrowseResult, BrowseFailure> {
        let failed = |e: BrowseError| match e {
            BrowseError::UnknownDevice(..) => BrowseFailure::UnknownDevice,
            BrowseError::Unsupported(why) => BrowseFailure::Unsupported(why),
            BrowseError::Failed(why) => BrowseFailure::Failed(why),
        };
        let (device, polled) = match target {
            BrowseTarget::Device(id) => (self.device_of_the_project(&id).await?, self.worker_for(&id)),
            BrowseTarget::Unsaved(value) => (self.unsaved(value).map_err(BrowseFailure::Invalid)?, None),
        };
        // A protocol without a browse service says so before any connection is tried: a refused connection must not hide the
        // real reason.
        if opentag_drivers::catalogue_entry(&device.driver).is_some_and(|e| e["supports_browse"] == false) {
            if let Ok(mut driver) = (self.factory)(&device) {
                if let Err(DriverError::NotImplemented(why)) = driver.browse(&request).await {
                    return Err(BrowseFailure::Unsupported(why));
                }
            }
        }
        let id = device.id.clone();
        if let Some(worker) = polled {
            return worker.browse(&id, &request).await.map_err(failed);
        }
        let worker = self.worker_apart(device).map_err(BrowseFailure::Unsupported)?;
        let found = worker.browse(&id, &request).await;
        worker.stop().await;
        found.map_err(failed)
    }

    /// As it runs, else as it is in the files: one that is disabled, or was added since the last reload.
    async fn device_of_the_project(&self, id: &str) -> Result<Device, BrowseFailure> {
        if let Some(plan) = rlock(&self.channels).registry.plans.get(id) {
            return Ok(Device::clone(&plan.device));
        }
        let (_, project) = read_config(&self.config_dir).await.map_err(|e| BrowseFailure::Failed(e.to_string()))?;
        let found = project.devices().find(|d| d.id == id).cloned();
        found.ok_or(BrowseFailure::UnknownDevice)
    }
}

/// The values of a device by the names of its tags, as the API shows them.
pub(super) fn values_json(values: &Snapshot) -> Map<String, Value> {
    values.iter().map(|(name, tv)| (name.to_string(), tv.to_api_json())).collect()
}
