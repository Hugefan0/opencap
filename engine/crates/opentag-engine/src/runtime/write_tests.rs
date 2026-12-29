//! A write that waits for the wire of a channel (D-753), and one that meets a reload (D-754), with everything real but the PLCs: the
//! engine, its Modbus TCP and RTU drivers and the write pipeline, over slaves on loopback that answer when the test lets them.

use std::future::Future;
use std::sync::atomic::AtomicI64;
use std::sync::mpsc;
use std::sync::Mutex as StdMutex;
use std::time::Instant;

use opentag_core::config::audit::{AuditFilter, AuditLog};
use opentag_core::config::Role;
use opentag_core::value::{now_utc, Clock, Quality};
use opentag_core::writes::service::{NewRequest, People, Principal, Via, WriteService};
use opentag_core::writes::{Refusal, WriteHost};
use opentag_testkit::wait::{eventually, until};
use opentag_testkit::{CountingProxy, ModbusSlave};

use super::tests::Rig;
use super::*;
use opentag_core::time::Span;

const DEV: &str = "Plant/PLC1";
const OTHER: &str = "Other/PLC3";

/// The two devices of the channel, the one that is written and the one whose answers hold the wire, and a device of another
/// channel.
#[derive(Clone)]
struct Project {
    port: u16,
    scan_ms: u64,
    /// The address of the tag that is written, and its confirmation.
    sp: &'static str,
    confirm: &'static str,
    max: i64,
    /// The address of its interlock, and how often that is read.
    remote: &'static str,
    remote_scan_ms: u64,
    neighbour: u16,
    neighbour_scan_ms: u64,
    other: u16,
    other_scan_ms: u64,
    timeout_ms: u64,
    /// The written device and the one of the other channel are units 1 and 2 of one serial line (Modbus RTU).
    one_line: bool,
}

impl Project {
    fn json(&self) -> Value {
        let device = |channel: &str, name: &str, port: u16, scan_ms: u64, tags: Value| {
            json!({"name": channel, "devices": [{"id": format!("{channel}/{name}"), "channel": channel, "name": name,
                "driver": "modbus_tcp", "host": "127.0.0.1", "port": port, "scan_ms": scan_ms, "min_scan_ms": 100,
                "timeout_ms": 30000, "retries": 0, "publish": {"sub_device_id": name}, "tags": tags}]})
        };
        let grant = json!({"roles": ["operator"], "interfaces": ["rest"], "confirm": self.confirm, "min": 0, "max": self.max,
                           "interlocks": ["REMOTE == 1"]});
        let mut plant = device(
            "Plant",
            "PLC1",
            self.port,
            self.scan_ms,
            json!([{"name": "SP", "address": self.sp, "dtype": "uint16", "write": grant},
                   {"name": "REMOTE", "address": self.remote, "dtype": "uint16", "scan_ms": self.remote_scan_ms}]),
        );
        plant["devices"][0]["writes"] = json!({"enabled": true, "identity": "none"});
        let plain = json!([{"name": "T", "address": "400001", "dtype": "uint16"}]);
        let neighbour = device("Plant", "PLC2", self.neighbour, self.neighbour_scan_ms, plain.clone());
        plant["devices"].as_array_mut().unwrap().push(neighbour["devices"][0].clone());
        let mut other = device("Other", "PLC3", self.other, self.other_scan_ms, plain);
        plant["devices"][0]["timeout_ms"] = json!(self.timeout_ms);
        if self.one_line {
            for (unit, channel) in [(1, &mut plant), (2, &mut other)] {
                channel["devices"][0]["driver"] = json!("modbus_rtu");
                channel["devices"][0]["params"] = json!({"transport": "tcp", "unit_id": unit});
            }
        }
        json!({"version": 2, "revision": 1, "name": "last-look", "channels": [plant, other]})
    }
}

/// Holds a reload up when it has read its files, before its devices are in place: it asks the driver of every device for its plan.
#[derive(Default)]
struct Gate {
    closed: AtomicBool,
    reached: AtomicBool,
}

impl Gate {
    fn factory(self: &Arc<Self>) -> DriverFactory {
        let (gate, drivers) = (self.clone(), opentag_drivers::default_factory());
        Arc::new(move |device| {
            if device.id == OTHER && gate.closed.load(SeqCst) {
                gate.reached.store(true, SeqCst);
                until("the reload may go on", 60, || !gate.closed.load(SeqCst));
            }
            drivers(device)
        })
    }
}

/// An engine that has read its devices, and its write pipeline.
struct Plant {
    rig: Rig,
    writes: Arc<WriteService>,
    audit: Arc<AuditLog>,
    /// By how many seconds the clock of the write pipeline is ahead.
    ahead: Arc<AtomicI64>,
    gate: Arc<Gate>,
    project: Project,
    plc: ModbusSlave,
    /// Counts what the engine sends to the device.
    wire: CountingProxy,
    neighbour: ModbusSlave,
    _other: ModbusSlave,
}

type Answer = Result<Value, Refusal>;

fn person(name: &str) -> Principal {
    Principal { name: name.into(), person: 1, role: Role::Operator, client: "192.0.2.50".into(), via: Via::Rest }
}

/// Runs a write, and says when it has to wait for something, once `from` is set.
fn watched(
    write: impl Future<Output = Answer> + Send + 'static,
    from: Arc<AtomicBool>,
) -> (JoinHandle<Answer>, Arc<AtomicBool>) {
    let waits = Arc::new(AtomicBool::new(false));
    let seen = waits.clone();
    let task = tokio::spawn(async move {
        let mut write = std::pin::pin!(write);
        std::future::poll_fn(|cx| {
            let answer = write.as_mut().poll(cx);
            seen.fetch_or(answer.is_pending() && from.load(SeqCst), SeqCst);
            answer
        })
        .await
    });
    (task, waits)
}

impl Plant {
    /// `people`: whoever looks the accounts up.
    async fn start(name: &str, people: People, change: impl FnOnce(&mut Project)) -> Self {
        let mut project = Project {
            port: 0,
            scan_ms: 10_000,
            sp: "400001",
            confirm: "none",
            max: 1000,
            remote: "400002",
            remote_scan_ms: 10_000,
            neighbour: 0,
            neighbour_scan_ms: 100,
            other: 0,
            other_scan_ms: 500,
            timeout_ms: 30_000,
            one_line: false,
        };
        change(&mut project);
        let one_line = project.one_line;
        let plc = if one_line { ModbusSlave::start_rtu(&[1, 2]).await } else { ModbusSlave::start().await }.unwrap();
        let (neighbour, other) = (ModbusSlave::start().await.unwrap(), ModbusSlave::start().await.unwrap());
        plc.set_holding(0, 100);
        plc.set_holding(1, 1); // REMOTE
        let at = plc.addr();
        let wire = if one_line { CountingProxy::start_rtu(at).await } else { CountingProxy::start(at).await }.unwrap();
        project.port = wire.addr().port();
        project.neighbour = neighbour.addr().port();
        project.other = if one_line { wire.addr().port() } else { other.addr().port() };
        let node = |_: &str| {
            "writes: {enabled: true, interfaces: [rest], limits: {refusals_before_suspension: 100000}}\n".to_string()
        };
        let gate = Arc::new(Gate::default());
        let rig = Rig::start_with(name, &project.json(), node, gate.factory()).await;
        let poller = rig.poller.clone();
        let audit = Arc::new(AuditLog::new(Some(rig.dir().join("audit.jsonl"))));
        let kill_file = rig.dir().join("config/writes.disabled");
        let ahead = Arc::new(AtomicI64::new(0));
        let clock: Clock = Arc::new({
            let ahead = ahead.clone();
            move || now_utc() + Span::from_secs(ahead.load(SeqCst))
        });
        let node = poller.writes_cfg();
        let writes = WriteService::new(poller.clone(), people, audit.clone(), node, kill_file, Some(clock));
        poller.set_write_service(writes.clone(), Arc::new(Role::built_in));
        eventually("the devices are polled", 30, || {
            let good = |tag: &str| poller.store.get(DEV, tag).is_some_and(|v| v.quality == Quality::Good);
            good("SP") && good("REMOTE") && !neighbour.requests().is_empty()
        })
        .await;
        Self { rig, writes, audit, ahead, gate, project, plc, wire, neighbour, _other: other }
    }

    /// An operator asks for a write of `SP`.
    fn ask(&self, value: i64) -> impl Future<Output = Answer> + Send + 'static {
        let (device, tag, value) = (DEV.into(), "SP".into(), json!(value));
        let idempotency_key = opentag_core::text::hex(&rand::random::<[u8; 8]>());
        let request = NewRequest { device, tag, value, idempotency_key, client_time: now_utc() };
        let writes = self.writes.clone();
        async move { writes.request(&person("olga"), request).await }
    }

    /// What was asked for is confirmed, by whoever has to.
    async fn confirm(&self, asked: &Value) -> Answer {
        let id = asked["request_id"].as_str().unwrap();
        match asked["token"].as_str() {
            Some(token) => self.writes.confirm(&person("olga"), id, token, &asked["preview"]["requested"]).await,
            None => self.writes.approve(&person("omar"), id).await,
        }
    }

    async fn reload(&self, project: &Project) {
        self.rig.write_project(&project.json());
        self.rig.poller.reload().await.expect("reload");
    }

    /// What the engine has read since the last reload.
    fn value(&self, tag: &str) -> Option<i64> {
        let read = self.rig.poller.store.get_current(DEV, tag).filter(|v| v.quality == Quality::Good)?;
        read.value?.as_f64().map(|v| v as i64)
    }
}

/// A plant whose write to `SP` waits: its checks have passed, and a request of somebody else is on the wire.
struct Waiting {
    plant: Plant,
    asked: JoinHandle<Answer>,
}

impl std::ops::Deref for Waiting {
    type Target = Plant;

    fn deref(&self) -> &Plant {
        &self.plant
    }
}

/// Who holds the wire up.
#[derive(Clone, Copy, PartialEq)]
enum Busy {
    /// A poll of the device itself, which has its state as well.
    Device,
    /// A poll of another device of the channel.
    Neighbour,
    /// Not the wire of the channel but the serial line that its driver shares with another channel.
    Line,
}

impl Waiting {
    async fn start(name: &str, busy: Busy) -> Self {
        Self::start_with(name, busy, 30_000).await
    }

    /// `timeout_ms`: of the device that is written.
    async fn start_with(name: &str, busy: Busy, timeout_ms: u64) -> Self {
        // the accounts are looked at after the checks and before the line `write.sending`: there the test takes the wire
        let ((passed, checks), (go, taken)) = (mpsc::channel(), mpsc::channel::<()>());
        let taken = StdMutex::new(Some(taken));
        let past_the_gate = Arc::new(AtomicBool::new(false));
        let people: People = Arc::new({
            let past_the_gate = past_the_gate.clone();
            move |_| {
                if let Some(taken) = taken.lock().unwrap().take() {
                    // the tasks of this thread go on elsewhere
                    tokio::task::block_in_place(|| {
                        passed.send(()).unwrap();
                        taken.recv().unwrap();
                    });
                    past_the_gate.store(true, SeqCst);
                }
                true
            }
        });
        let plant = Plant::start(name, people, |project| {
            project.timeout_ms = timeout_ms;
            if busy == Busy::Device {
                // a poll of the device has to come soon, or none at all
                (project.scan_ms, project.remote_scan_ms) = (1000, 1000);
            }
            if busy == Busy::Line {
                project.one_line = true;
                (project.neighbour_scan_ms, project.other_scan_ms) = (10_000, 100);
            }
        })
        .await;
        // past the gate the write goes on without a break until it has to wait for the device or its wire
        let (asked, waits) = watched(plant.ask(500), past_the_gate);
        let mut there = false;
        eventually("the checks have passed", 30, || {
            there = checks.try_recv().is_ok();
            there || asked.is_finished()
        })
        .await;
        assert!(there, "the write did not get as far as the wire: {:?}", asked.await.unwrap());
        let slave = if busy == Busy::Neighbour { &plant.neighbour } else { &plant.plc };
        slave.hold();
        eventually("another request holds the wire", 30, || slave.waiting() > 0).await;
        go.send(()).unwrap();
        eventually("the write waits for the wire", 30, || waits.load(SeqCst)).await;
        let sending = AuditFilter { action: Some("write.sending".into()), ..Default::default() };
        assert_eq!(plant.audit.tail(9, 0, &sending).len(), 1);
        Self { plant, asked }
    }

    /// Let the wire go. The answer of the write, and how many frames that write something reached the device.
    async fn go(self) -> (Answer, usize) {
        let Self { plant, asked } = self;
        plant.plc.release();
        plant.neighbour.release();
        let answer = asked.await.unwrap();
        plant.rig.finish().await;
        (answer, plant.wire.non_read_frames().len())
    }
}

/// The write was not sent, for this reason.
#[track_caller]
fn refused((answer, frames): (Answer, usize), reason: &str, text: &str) {
    assert_eq!(frames, 0, "{reason}: {answer:?}");
    let refusal = answer.unwrap_err();
    assert_eq!(refusal.code.as_str(), reason, "{refusal}");
    assert!(refusal.message.starts_with("nothing was sent: ") && refusal.message.contains(text), "{refusal}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_that_waited_for_the_wire_goes_out_once_when_nothing_changed() {
    for busy in [Busy::Device, Busy::Neighbour, Busy::Line] {
        let w = Waiting::start("look-same", busy).await;
        let (answer, frames) = w.go().await;
        assert_eq!(answer.unwrap()["state"], "written");
        assert_eq!(frames, 1);
    }
    // a reload of another channel is nothing to this one
    let w = Waiting::start("look-other", Busy::Neighbour).await;
    w.reload(&Project { other_scan_ms: 700, ..w.project.clone() }).await;
    let (answer, frames) = w.go().await;
    assert_eq!(answer.unwrap()["state"], "written");
    assert_eq!(frames, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_is_not_sent_when_the_kill_switch_is_thrown_while_it_waits() {
    for busy in [Busy::Neighbour, Busy::Line] {
        let w = Waiting::start("look-kill", busy).await;
        let who =
            Principal { name: "ada".into(), person: 2, role: Role::Admin, client: "192.0.2.51".into(), via: Via::Rest };
        assert_eq!(w.writes.kill(&who, "test").unwrap()["kill_switch"], true);
        refused(w.go().await, "write.killswitch", "the kill switch is on");
    }
}

/// The write had to wait for longer than an answer may take. No frame has gone out by then, so it is not `unknown`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_whose_serial_line_stays_busy_was_not_sent() {
    let Waiting { plant, asked } = Waiting::start_with("look-line", Busy::Line, 400).await;
    let answer = asked.await.unwrap();
    refused((answer, plant.wire.non_read_frames().len()), "write.not_sent", "busy for 0.6 s");
    plant.plc.release();
    plant.rig.finish().await;
    assert!(plant.wire.non_read_frames().is_empty(), "nor does it go out later");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_is_not_sent_when_a_reload_turns_writes_off_while_it_waits() {
    let w = Waiting::start("look-off", Busy::Neighbour).await;
    let node = w.rig.dir().join("config/node.yaml");
    let text = std::fs::read_to_string(&node).unwrap();
    std::fs::write(&node, text.replace("writes: {enabled: true", "writes: {enabled: false")).unwrap();
    w.reload(&w.project).await;
    refused(w.go().await, "write.node_disabled", "writes are not enabled on this node");
}

/// The device is polled between the checks and the frame when one of its polls is on the wire first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_is_not_sent_when_the_poll_it_waited_for_says_that_its_interlock_is_false() {
    let w = Waiting::start("look-interlock", Busy::Device).await;
    w.plc.set_holding(1, 0);
    refused(w.go().await, "write.interlock", "REMOTE");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_is_not_sent_when_the_value_became_too_old_while_it_waited() {
    let w = Waiting::start("look-stale", Busy::Neighbour).await;
    w.ahead.store(21, SeqCst);
    refused(w.go().await, "write.stale", "SP has no good value from the last 20.0 s");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_is_not_sent_when_the_node_became_the_standby_while_it_waited() {
    let w = Waiting::start("look-standby", Busy::Neighbour).await;
    w.rig.poller.set_active(false).await;
    refused(w.go().await, "write.standby", "not the active node");
}

/// The lease of the pair can run out while the role is still the active one (RFC 0003 section 10).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_is_not_sent_when_the_lease_of_the_pair_ran_out_while_it_waited() {
    for busy in [Busy::Neighbour, Busy::Line] {
        let w = Waiting::start("look-fence", busy).await;
        w.rig.poller.fence.store(0, SeqCst);
        refused(w.go().await, "write.standby", "lease");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_is_not_sent_when_a_reload_changed_its_device_or_its_grant_while_it_waited() {
    // another PLC: neither the old one nor the new one gets the frame
    let w = Waiting::start("look-host", Busy::Neighbour).await;
    let elsewhere = ModbusSlave::start().await.unwrap();
    elsewhere.set_holding(0, 100);
    elsewhere.set_holding(1, 1);
    let there = CountingProxy::start(elsewhere.addr()).await.unwrap();
    w.reload(&Project { port: there.addr().port(), ..w.project.clone() }).await;
    refused(w.go().await, "write.state", "a reload changed");
    assert!(there.non_read_frames().is_empty());

    let w = Waiting::start("look-grant", Busy::Neighbour).await;
    w.reload(&Project { max: 400, ..w.project.clone() }).await;
    refused(w.go().await, "write.range", "400");
    let w = Waiting::start("look-grant-2", Busy::Neighbour).await;
    w.reload(&Project { max: 600, ..w.project.clone() }).await;
    refused(w.go().await, "write.state", "a reload changed");
}

/// The device is the same, and another worker has it: the old one has no say on the wire any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_is_not_sent_by_a_worker_that_a_reload_replaced() {
    let w = Waiting::start("look-worker", Busy::Neighbour).await;
    w.reload(&Project { neighbour_scan_ms: 200, ..w.project.clone() }).await;
    refused(w.go().await, "write.not_sent", "a reload started the channel again");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_is_not_sent_when_the_engine_stops_while_it_waits() {
    let w = Waiting::start("look-stop", Busy::Neighbour).await;
    w.rig.poller.stop().await;
    refused(w.go().await, "write.not_sent", "the engine is stopping");
}

// --- a write that meets a reload (D-754) --------------------------------------------------------------------

fn everybody() -> People {
    Arc::new(|_| true)
}

/// The store keeps the last values over a reload, and the interlock was true where the engine read it before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_reload_no_write_goes_out_on_an_interlock_that_was_read_at_its_old_place() {
    let elsewhere = ModbusSlave::start().await.unwrap();
    elsewhere.set_holding(0, 100);
    let there = CountingProxy::start(elsewhere.addr()).await.unwrap();
    for what in ["the tag", "the device"] {
        // SP is read again soon, and its interlock up to half a second later
        let p = Plant::start("reload-interlock", everybody(), |project| project.scan_ms = 1000).await;
        let mut project = p.project.clone();
        if what == "the tag" {
            project.remote = "400003";
        } else {
            project.port = there.addr().port();
        }
        p.reload(&project).await;
        let started = Instant::now();
        loop {
            let asked = tokio::spawn(p.ask(500));
            eventually("an answer", 30, || asked.is_finished()).await;
            let answer = asked.await.unwrap();
            let frames = [p.wire.non_read_frames(), there.non_read_frames()].concat();
            assert!(frames.is_empty(), "{what} moved, and the interlock is false there: {answer:?}");
            match answer.unwrap_err().code.as_str() {
                "write.interlock" => break, // it has been read there
                "write.stale" | "write.interlock_unknown" => assert!(started.elapsed().as_secs() < 30, "{what}"),
                other => panic!("{what}: {other}"),
            }
        }
        assert_eq!(p.value("REMOTE"), Some(0), "{what}");
        p.rig.finish().await;
    }
}

/// Nothing of the device changed here. Nobody looks whether that is so, because its values are there a moment later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_reload_that_starts_its_channel_again_a_write_is_refused_at_once_until_its_tags_have_been_read() {
    let p = Plant::start("reload-read", everybody(), |_| ()).await;
    p.plc.hold();
    p.reload(&Project { neighbour_scan_ms: 200, ..p.project.clone() }).await;
    let asked = tokio::spawn(p.ask(500));
    eventually("the write is refused, whatever the device does", 30, || asked.is_finished()).await;
    let refusal = asked.await.unwrap().unwrap_err();
    assert_eq!(refusal.code.as_str(), "write.stale", "{refusal}");
    assert!(refusal.message.contains("SP has not been read since its channel was started"), "{refusal}");
    p.plc.release();
    eventually("the tags are read", 30, || p.value("SP").is_some() && p.value("REMOTE").is_some()).await;
    assert_eq!(p.ask(500).await.unwrap()["state"], "written");
    assert_eq!(p.wire.non_read_frames().len(), 1);
    p.rig.finish().await;
}

/// Its tags are read every ten seconds here, and the write does not wait for that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reload_that_leaves_its_channel_alone_does_not_hold_a_write_up() {
    let p = Plant::start("reload-other", everybody(), |_| ()).await;
    p.reload(&Project { other_scan_ms: 700, ..p.project.clone() }).await;
    assert_eq!(p.ask(500).await.unwrap()["state"], "written");
    assert_eq!(p.wire.non_read_frames().len(), 1);
    p.rig.finish().await;
}

/// The code of a confirmation that is void, by the way to confirm.
const VOID: [(&str, &str); 2] = [("single", "write.token"), ("two_person", "write.state")];

/// `SP` was at 400001 when somebody was shown the preview, and is at 400005 when it is confirmed.
async fn is_void(p: Plant, asked: Value, code: &str) {
    assert_eq!(asked["preview"]["address"], "400001");
    eventually("the tag is read at its new address", 30, || p.value("SP") == Some(101) && p.value("REMOTE") == Some(1))
        .await;
    let answer = p.confirm(&asked).await;
    assert!(p.wire.non_read_frames().is_empty(), "nobody was shown this address: {answer:?}");
    assert_eq!(answer.unwrap_err().code.as_str(), code);
    p.rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_somebody_was_shown_is_void_when_a_reload_came_while_the_request_waited_for_the_device() {
    for (confirm, code) in VOID {
        let p = Plant::start("reload-preview", everybody(), |project| project.confirm = confirm).await;
        p.plc.set_holding(4, 101);
        p.neighbour.hold();
        eventually("a poll of the neighbour holds the wire", 30, || p.neighbour.waiting() > 0).await;
        let (asked, waits) = watched(p.ask(500), Arc::new(AtomicBool::new(true)));
        eventually("the request waits for the device", 30, || waits.load(SeqCst)).await;
        p.reload(&Project { sp: "400005", ..p.project.clone() }).await;
        p.neighbour.release();
        let asked = asked.await.unwrap().unwrap();
        is_void(p, asked, code).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_somebody_was_shown_while_a_reload_had_not_put_its_devices_in_place_is_void_after_it() {
    for (confirm, code) in VOID {
        let p = Plant::start("reload-gap", everybody(), |project| project.confirm = confirm).await;
        p.plc.set_holding(4, 101);
        p.gate.closed.store(true, SeqCst);
        p.rig.write_project(&Project { sp: "400005", ..p.project.clone() }.json());
        let poller = p.rig.poller.clone();
        let reload = tokio::spawn(async move { poller.reload().await });
        eventually("the reload has read its files", 30, || p.gate.reached.load(SeqCst)).await;
        let asked = p.ask(500).await.unwrap();
        p.gate.closed.store(false, SeqCst);
        reload.await.unwrap().expect("reload");
        is_void(p, asked, code).await;
    }
}

/// A reload registers the device for its new worker and stops the old one after that, so a read of the old one can still come to its
/// end. The store does not take what it read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_back_that_a_reload_overtook_does_not_give_the_value_from_before_the_write() {
    let p = Plant::start("reload-read-back", everybody(), |_| ()).await;
    let poller = p.rig.poller.clone();
    let read_back = || {
        let poller = poller.clone();
        tokio::spawn(async move { poller.read_back(DEV, "SP").await.and_then(|v| v.value?.as_f64()) })
    };
    p.plc.set_holding(0, 500);
    assert_eq!(read_back().await.unwrap(), Some(500.0));
    p.plc.set_holding(0, 600);
    p.plc.hold();
    let overtaken = read_back();
    eventually("the device is asked", 30, || p.plc.waiting() > 0).await;
    let _new = poller.store.register(&poller.device(DEV).unwrap());
    p.plc.release();
    assert_eq!(overtaken.await.unwrap(), None);
    p.rig.finish().await;
}

// --- a change of the role cancels what waits for somebody (D-754) -------------------------------------------

/// Who has to say yes: whoever asked, or somebody else.
const ASKED: [&str; 2] = ["single", "two_person"];

/// The node is the standby, and then the active one again: nothing waits any more, nobody can bring the request back, also not with its
/// `token`, and the log says why.
async fn is_cancelled_by_the_failover(p: Plant, token: &Value) {
    assert_eq!(p.writes.status()["waiting"], 0, "on the standby");
    let mut record = p.writes.list(None).remove(0);
    assert_eq!(record["state"], "cancelled");
    record["token"] = token.clone();
    p.rig.poller.set_active(true).await;
    eventually("the tags are read", 30, || p.value("SP").is_some() && p.value("REMOTE") == Some(1)).await;
    let answer = p.confirm(&record).await;
    assert!(p.wire.non_read_frames().is_empty(), "{answer:?}");
    assert_eq!(answer.unwrap_err().code.as_str(), "write.state");
    let cancelled = AuditFilter { action: Some("write.cancelled".into()), ..Default::default() };
    let lines = || p.audit.tail(9, 0, &cancelled);
    eventually("the log says so", 30, || !lines().is_empty()).await;
    let said: Vec<_> = lines().iter().map(|l| json!([l["detail"]["request_id"], l["detail"]["reason"]])).collect();
    assert_eq!(said, [json!([record["request_id"], "failover"])]);
    p.rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_waits_for_somebody_is_cancelled_when_the_node_becomes_the_standby() {
    for confirm in ASKED {
        let p = Plant::start("role-waits", everybody(), |project| project.confirm = confirm).await;
        let asked = p.ask(500).await.unwrap();
        assert_eq!(p.writes.status()["waiting"], 1);
        p.rig.poller.set_active(false).await;
        is_cancelled_by_the_failover(p, &asked["token"]).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_that_is_in_its_checks_when_the_node_becomes_the_standby_does_not_begin_to_wait() {
    for confirm in ASKED {
        let p = Plant::start("role-checks", everybody(), |project| project.confirm = confirm).await;
        p.neighbour.hold();
        eventually("a poll of the neighbour holds the wire", 30, || p.neighbour.waiting() > 0).await;
        let (asked, waits) = watched(p.ask(500), Arc::new(AtomicBool::new(true)));
        eventually("the request waits for the device", 30, || waits.load(SeqCst)).await;
        p.rig.poller.set_active(false).await;
        p.neighbour.release();
        assert_eq!(asked.await.unwrap().unwrap_err().code.as_str(), "write.standby");
        // nobody was given a token
        is_cancelled_by_the_failover(p, &json!((confirm == "single").then_some("-"))).await;
    }
}

/// The other node waits for this one, and this one can have to take over again: neither may depend on the disk of the log.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_changes_its_role_while_the_disk_of_the_log_hangs() {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt;
    const O_NONBLOCK: i32 = 0o4000;
    let p = Plant::start("role-disk", everybody(), |project| project.confirm = "single").await;
    p.ask(500).await.unwrap();
    // a pipe that nobody reads: whoever writes a line into the log waits
    let log = p.rig.dir().join("audit.jsonl");
    std::fs::remove_file(&log).unwrap();
    assert!(std::process::Command::new("mkfifo").arg(&log).status().unwrap().success());
    let there_and_back = tokio::spawn({
        let (poller, writes) = (p.rig.poller.clone(), p.writes.clone());
        async move {
            poller.set_active(false).await;
            let waiting = writes.list(Some("pending")).len();
            poller.set_active(true).await;
            waiting
        }
    });
    let waiting = tokio::time::timeout(std::time::Duration::from_secs(30), there_and_back).await;
    // the disk answers again, whatever came of it
    let mut pipe = std::fs::OpenOptions::new().read(true).write(true).custom_flags(O_NONBLOCK).open(&log).unwrap();
    assert_eq!(waiting.expect("the change of the role does not wait for the disk").unwrap(), 0);
    let (mut line, mut part) = (String::new(), [0; 4096]);
    eventually("the line that waited for the disk", 30, || {
        let read = pipe.read(&mut part).unwrap_or(0);
        line += &String::from_utf8_lossy(&part[..read]);
        line.ends_with('\n')
    })
    .await;
    assert!(line.contains("write.cancelled") && line.contains("failover"), "{line}");
    p.rig.finish().await;
}
