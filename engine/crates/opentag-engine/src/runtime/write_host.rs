//! What the write pipeline (RFC 0002, feature `writes`) needs of the engine: the config that runs, the tag store and the wire of
//! the device's channel.

use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value};

use opentag_core::config::grants::WritesCfg;
use opentag_core::config::{Device, Tag};
use opentag_core::sync::rlock;
use opentag_core::value::TagValue;
use opentag_core::writes::service::WriteService;
use opentag_core::writes::{Code, Look, Refusal, WriteFrame, WriteHost, WriteOutcome};

use super::client_writes::RoleOf;
use super::Poller;

impl Poller {
    /// The `writes` section of `node.yaml` as it runs.
    pub fn writes_cfg(&self) -> WritesCfg {
        rlock(&self.loaded).poller.writes.clone()
    }

    /// Give the engine its write pipeline, once: a reload hands it the new settings from then on. `roles` says what the write roles of the
    /// OPC UA server allow; until both are there it refuses every write.
    pub fn set_write_service(&self, service: Arc<WriteService>, roles: RoleOf) {
        let _ = self.write_roles.set(roles);
        let _ = self.write_service.set(service);
    }

    /// Wait until what became of the writes that were sent is on record, `at_most` this long.
    pub(super) async fn writes_settled(&self, at_most: Duration) {
        if let Some(service) = self.write_service.get() {
            let _ = tokio::time::timeout(at_most, service.settled()).await;
        }
    }
}

#[async_trait]
impl WriteHost for Poller {
    fn is_active(&self) -> bool {
        Poller::is_active(self)
    }

    fn running(&self, id: &str) -> (String, Option<Device>) {
        // a reload puts both in place under this lock
        let channels = rlock(&self.channels);
        (channels.revision.clone(), channels.registry.device(id).cloned())
    }

    fn devices_with_grants(&self) -> Vec<String> {
        let channels = rlock(&self.channels);
        let devices =
            channels.registry.plans.values().map(|p| &p.device).filter(|d| d.tags.iter().any(|t| t.write.is_some()));
        devices.map(|d| d.id.clone()).collect()
    }

    fn tag_value(&self, device: &str, tag: &str) -> Option<TagValue> {
        self.store.get_current(device, tag)
    }

    fn config_revision(&self) -> String {
        self.loaded_revision()
    }

    async fn identity(&self, device: &str) -> Option<Map<String, Value>> {
        let worker = self.worker_for(device)?;
        worker.identity(device).await.ok().flatten()
    }

    /// A tag the driver cannot write (a bit in a word, an array, no `Writer` at all): asked of a driver built from the
    /// device's config, which opens no connection.
    fn address_refusal(&self, device: &Device, tag: &Tag) -> Option<Refusal> {
        let mut driver = match (self.factory)(device) {
            Ok(d) => d,
            Err(e) => return Some(Refusal::new(Code::NoWriter, format!("the device's driver cannot be built: {e}"))),
        };
        let Some(writer) = driver.as_writer() else {
            return Some(Refusal::new(Code::NoWriter, format!("the {} driver has no write capability", device.driver)));
        };
        writer.refusal(tag).map(|why| Refusal::new(Code::BitInWord, why))
    }

    async fn send(&self, device: &str, frame: &WriteFrame, look: Look<'_>) -> Result<WriteOutcome, Refusal> {
        let Some(worker) = self.worker_for(device) else {
            return Ok(WriteOutcome::NotSent { reason: format!("device {device} is not polled") });
        };
        let not_sent = |why: &str| Err(Refusal::new(Code::NotSent, why));
        let running = || if self.stopping.load(SeqCst) { not_sent("the engine is stopping") } else { Ok(()) };
        let checks = |known: &Device| {
            let allowed = (look.checks)(known);
            let replaced = !self.worker_for(device).is_some_and(|now| Arc::ptr_eq(&now, &worker));
            match allowed {
                // the worker of the reload has not read these values yet: the reload is the reason
                Err(why) if replaced && matches!(why.code, Code::Stale | Code::InterlockUnknown) => {}
                allowed => allowed?,
            }
            running()?; // it has no workers any more when it stops
            if replaced {
                return not_sent("a reload started the channel again while the write waited");
            }
            Ok(())
        };
        let switches = || (look.switches)().and_then(|()| running());
        worker.write(device, frame, Look { checks: &checks, switches: &switches }).await
    }

    async fn read_back(&self, device: &str, tag: &str) -> Option<TagValue> {
        let worker = self.worker_for(device)?;
        worker.read_once(device).await.ok()?;
        // a reload in this moment has kept the value from before the write
        let value = self.store.get_current(device, tag);
        // over another path it may be another PLC, which says nothing about this write
        value.filter(|_| worker.on_the_path_of_the_write(device))
    }
}
