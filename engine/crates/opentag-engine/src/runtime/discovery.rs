//! The searches for devices that the API starts (D-755). The loop that asks is [`discover::run`], as for the command line. Here is
//! what the engine adds: one search at a time, which one request starts, others follow and another one ends.
//!
//! - **It needs nobody.** A search runs in a task of its own. It goes on when whoever started it leaves, and over a reload, because
//!   it uses nothing of the project.
//! - **The end is an end.** Whoever ends a search gets an answer when no question goes out any more, and what has ended does not
//!   go on, also when this node may ask again.
//! - **Nobody waits for the disk.** A search counts as running from before its start is written to the audit log, so that no other
//!   one gets in, and that can take long. No lock is held meanwhile, and one that is ended then is over at once: it asks nobody
//!   when the entry has been written.
//! - **It always ends,** also when the loop breaks off with a panic.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opentag_core::time::Timestamp;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use opentag_api::{DiscoveredDevice, DiscoveryFailure, DiscoveryRequest, DiscoveryRun, DiscoveryState};
use opentag_core::discover::{Search, MAX_ADDRESSES, PACE};
use opentag_core::reasons::classify_comm;
use opentag_core::sync::lock;
use opentag_core::worker::fence_closed;

use super::Poller;
use crate::discover::{self, Answer, End, Job, Progress};

/// Who ended a search when it was no person: this node is not the active one of its pair, or the engine stops.
const STANDBY: &str = "standby";
const STOPPING: &str = "engine_stopping";

/// The search that runs or ran last. A clone is the same one.
#[derive(Clone, Default)]
pub(super) struct Discovery(Arc<Mutex<Searches>>);

#[derive(Default)]
struct Searches {
    last: Option<Arc<Run>>,
    /// When the next question may go out. The pace goes from search to search.
    not_before: Option<Instant>,
    /// The engine stops: no search starts any more.
    closed: bool,
}

/// One search, from the moment when its start is about to be recorded.
struct Run {
    request: DiscoveryRequest,
    started_at: Timestamp,
    started: Instant,
    /// Tells the loop that it has to end.
    cancel: CancellationToken,
    /// Cancelled when the search has ended.
    over: CancellationToken,
    now: Mutex<Now>,
}

struct Now {
    state: DiscoveryState,
    /// There is a loop. Before that nobody asks, and there is nothing to wait for at the end.
    asks: bool,
    asked: usize,
    devices: Vec<DiscoveredDevice>,
    /// From the start to the end, once it has ended.
    took: Option<Duration>,
    /// Who ended it, or wants to: the first who did.
    by: Option<String>,
}

impl Discovery {
    /// Start a search. `may_send` says whether this node may ask devices, now and before each question; it is called under a lock.
    pub fn start(
        &self,
        request: DiscoveryRequest,
        may_send: impl Fn() -> bool + Send + 'static,
        record: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<DiscoveryRun, DiscoveryFailure> {
        let search = discover::search_of(&request.driver).map_err(DiscoveryFailure::Unsupported)?;
        let place = self.enter(request, &may_send)?;
        record().map_err(DiscoveryFailure::Audit)?;
        let run = place.keep();
        run.log_start();
        let asks = run.begin();
        let begun = run.shown();
        if asks {
            tokio::spawn(self.clone().ask(run, search, may_send));
        } else {
            run.log_end(&begun.state);
        }
        Ok(begun)
    }

    /// The last search, when it was started from this channel.
    pub fn state(&self, channel: &str) -> Option<DiscoveryRun> {
        let last = lock(&self.0).last.clone();
        last.filter(|run| run.request.channel == channel).map(|run| run.shown())
    }

    /// End the search of this channel and give it back, if it was this call that ended it.
    pub async fn cancel(&self, channel: &str, who: &str) -> Option<DiscoveryRun> {
        self.end(who, |request| request.channel == channel).await
    }

    /// End the search that runs, whatever its channel.
    pub async fn stop(&self) {
        self.end(STANDBY, |_| true).await;
    }

    /// The same, and none starts any more.
    pub async fn close(&self) {
        lock(&self.0).closed = true;
        self.end(STOPPING, |_| true).await;
    }

    async fn end(&self, by: &str, is_meant: impl Fn(&DiscoveryRequest) -> bool) -> Option<DiscoveryRun> {
        let run = lock(&self.0).last.clone().filter(|run| is_meant(&run.request))?;
        let first = run.end_by(by);
        run.over.cancelled().await;
        // it can have come to its end by itself before it heard of this
        Some(run.shown()).filter(|run| first && run.state == DiscoveryState::Cancelled)
    }

    /// The place of the one search, if it is free.
    fn enter(&self, request: DiscoveryRequest, may_send: &impl Fn() -> bool) -> Result<Place, DiscoveryFailure> {
        let mut searches = lock(&self.0);
        if searches.closed {
            return Err(DiscoveryFailure::Stopping);
        }
        // Asked under the lock: a node that becomes the standby says so first and ends the search then. So it finds this one, or
        // this one finds that it may not send.
        if !may_send() {
            return Err(DiscoveryFailure::NotActive);
        }
        if let Some(running) = searches.last.as_ref().filter(|run| run.is_running()) {
            return Err(DiscoveryFailure::Running(running.request.channel.clone()));
        }
        let run = Arc::new(Run::new(request));
        let before = searches.last.replace(run.clone());
        Ok(Place { discovery: self.clone(), run, before, kept: false })
    }

    /// The task of a search, to its end.
    async fn ask(self, run: Arc<Run>, search: &'static Search, may_send: impl Fn() -> bool + Send + 'static) {
        let not_before = lock(&self.0).not_before.unwrap_or(run.started);
        let loop_of = run.clone();
        let asking = tokio::spawn(async move {
            let DiscoveryRequest { range, timeout, .. } = &loop_of.request;
            let job = Job { search, range, timeout: *timeout, not_before };
            discover::run(job, may_send, &loop_of.cancel, |progress| loop_of.tell(progress)).await
        });
        let (how, not_before) = match asking.await {
            Ok((ended, not_before)) => (ended.how, not_before),
            // the panic has a line of its own in the log; its last question can have gone out a moment ago
            Err(_) => (End::Failed(BROKEN_OFF.into()), Instant::now() + PACE),
        };
        lock(&self.0).not_before = Some(not_before);
        run.ended(how);
    }
}

const BROKEN_OFF: &str = "the search broke off with an internal error, which is in the log of the engine";

/// The place of a search whose start is being recorded. If it is not kept, because that failed or broke off, there was no search:
/// the one before it is the last one again.
struct Place {
    discovery: Discovery,
    run: Arc<Run>,
    before: Option<Arc<Run>>,
    kept: bool,
}

impl Place {
    fn keep(mut self) -> Arc<Run> {
        self.kept = true;
        self.run.clone()
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut searches = lock(&self.discovery.0);
        // when this one was ended meanwhile, another one can have its place
        if !self.kept && searches.last.as_ref().is_some_and(|last| Arc::ptr_eq(last, &self.run)) {
            searches.last = self.before.take();
        }
    }
}

impl Run {
    fn new(request: DiscoveryRequest) -> Self {
        let now =
            Now { state: DiscoveryState::Running, asks: false, asked: 0, devices: Vec::new(), took: None, by: None };
        Self {
            request,
            started_at: Timestamp::now(),
            started: Instant::now(),
            cancel: CancellationToken::new(),
            over: CancellationToken::new(),
            now: Mutex::new(now),
        }
    }

    fn is_running(&self) -> bool {
        lock(&self.now).state == DiscoveryState::Running
    }

    fn shown(&self) -> DiscoveryRun {
        let now = lock(&self.now);
        DiscoveryRun {
            request: self.request.clone(),
            state: now.state.clone(),
            started_at: self.started_at,
            elapsed: now.took.unwrap_or_else(|| self.started.elapsed()),
            asked: now.asked,
            devices: now.devices.clone(),
        }
    }

    /// The start is recorded, so the loop may begin. False when somebody has ended the search meanwhile.
    fn begin(&self) -> bool {
        let mut now = lock(&self.now);
        now.asks = now.state == DiscoveryState::Running;
        now.asks
    }

    fn tell(&self, progress: Progress) {
        let mut now = lock(&self.now);
        match progress {
            Progress::Asked(asked) => now.asked = asked,
            Progress::Found(Answer { host, port, found }) => now.devices.push(DiscoveredDevice { host, port, found }),
        }
    }

    /// Somebody wants it to end; `over` tells when it has. True for the first who does.
    fn end_by(&self, by: &str) -> bool {
        let mut now = lock(&self.now);
        if now.state != DiscoveryState::Running || now.by.is_some() {
            return false;
        }
        now.by = Some(by.into());
        self.cancel.cancel();
        if !now.asks {
            self.set_over(&mut now, DiscoveryState::Cancelled);
        }
        true
    }

    /// The loop has ended.
    fn ended(&self, how: End) {
        let state = match how {
            End::Done => DiscoveryState::Done,
            End::Cancelled => DiscoveryState::Cancelled,
            End::MayNotSend => {
                lock(&self.now).by.get_or_insert_with(|| STANDBY.into());
                DiscoveryState::Cancelled
            }
            End::Failed(why) => DiscoveryState::Failed(why),
        };
        // whoever sees that it has ended finds the line in the log
        self.log_end(&state);
        self.set_over(&mut lock(&self.now), state);
    }

    fn set_over(&self, now: &mut Now, state: DiscoveryState) {
        now.state = state;
        now.took = Some(self.started.elapsed());
        self.over.cancel();
    }

    fn log_start(&self) {
        let DiscoveryRequest { channel, driver, range, who, .. } = &self.request;
        let addresses = range.addresses().len();
        info!(who, channel, driver, range = %range, addresses, "discovery.started");
        if range.limit_reached() {
            info!(channel, range = %range, limit = MAX_ADDRESSES, "discovery.limit_reached");
        }
    }

    /// Without the addresses that answered.
    fn log_end(&self, state: &DiscoveryState) {
        let channel = &self.request.channel;
        let DiscoveryRun { asked, elapsed, devices, .. } = self.shown();
        let found = devices.len();
        match state {
            DiscoveryState::Running => {}
            DiscoveryState::Done => {
                info!(channel, asked, found, elapsed_ms = elapsed.as_millis() as u64, "discovery.completed");
            }
            DiscoveryState::Cancelled => {
                let by = lock(&self.now).by.clone();
                info!(channel, asked, found, by, "discovery.cancelled");
            }
            DiscoveryState::Failed(why) => error!(channel, error = %why, reason = reason(why), "discovery.failed"),
        }
    }
}

/// The code for a search that could not ask.
fn reason(why: &str) -> &'static str {
    match classify_comm(why) {
        // what these words mean for a serial port or for an answer they do not mean here
        "port_missing" | "port_busy" | "protocol_error" => "internal",
        code => code,
    }
}

impl Poller {
    /// `POST /api/v1/channels/{channel}/discover`.
    pub(super) fn start_discovery(
        &self,
        request: DiscoveryRequest,
        record: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<DiscoveryRun, DiscoveryFailure> {
        let me = self.me.clone();
        // the active node of a pair can have lost its lease and not know it yet (RFC 0003 section 10)
        let may_send = move || me.upgrade().is_some_and(|node| node.is_active() && !fence_closed(&node.fence));
        self.discovery.start(request, may_send, record)
    }

    /// End the search for devices and start none any more. The first step of a stop: the API needs seconds to end, and nothing may
    /// go out to the network of the plant in that time.
    pub async fn close_discovery(&self) {
        self.discovery.close().await;
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::{mpsc, Barrier};

    use serde_json::{json, Value};
    use tokio::task::{spawn_blocking, JoinHandle};

    use opentag_api::EngineView;
    use opentag_core::discover::Range;
    use opentag_testkit::wait::eventually;
    use opentag_testkit::{EnipOptions, EnipSim, UdpBehaviour};

    use super::super::tests::Rig;
    use super::*;
    use crate::logging;

    /// A search for the device. When it does not answer it is asked at the start and 500 ms later, and the search ends after 1 s.
    fn at(device: &EnipSim, channel: &str) -> DiscoveryRequest {
        DiscoveryRequest {
            channel: channel.into(),
            driver: "ab_logix".into(),
            range: Range::parse(&format!("127.0.0.1:{}", device.port())).unwrap(),
            timeout: Duration::from_millis(500),
            who: "ada".into(),
        }
    }

    async fn device() -> EnipSim {
        EnipSim::start(EnipOptions::compact_logix()).await.unwrap()
    }

    async fn silent_device() -> EnipSim {
        let device = device().await;
        device.set_udp_behaviour(UdpBehaviour::Silent);
        device
    }

    /// What must not wait for the disk, while the disk hangs.
    async fn at_once<T>(end: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(30), end).await.expect("it does not wait for the disk")
    }

    fn start(all: &Discovery, request: DiscoveryRequest) -> Result<DiscoveryRun, DiscoveryFailure> {
        all.start(request, || true, &mut || Ok(()))
    }

    /// How the last search of this channel ended.
    async fn ended(all: &Discovery, channel: &str) -> DiscoveryRun {
        eventually("the search to end", 30, || all.state(channel).unwrap().state != DiscoveryState::Running).await;
        all.state(channel).unwrap()
    }

    /// A whole search for a device that does not answer. It takes longer than one that was ended just before would have needed for
    /// its next question.
    async fn time_for_another_question(all: &Discovery) {
        let other = silent_device().await;
        start(all, at(&other, "Other")).unwrap();
        assert_eq!(ended(all, "Other").await.state, DiscoveryState::Done);
        assert_eq!(other.datagrams().len(), 2);
    }

    /// A start whose audit entry hangs, as on a disk that does not answer, until it gets a word.
    async fn start_that_hangs(
        all: &Discovery,
        request: DiscoveryRequest,
    ) -> (mpsc::Sender<Result<(), String>>, JoinHandle<Result<DiscoveryRun, DiscoveryFailure>>) {
        let (go, wait) = mpsc::channel();
        let (channel, starting) = (request.channel.clone(), all.clone());
        let started = spawn_blocking(move || starting.start(request, || true, &mut || wait.recv().unwrap()));
        eventually("the start to be recorded", 30, || all.state(&channel).is_some()).await;
        (go, started)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn of_many_starts_at_once_one_gets_in_and_the_others_hear_which() {
        let device = silent_device().await;
        let (all, together, recorded) = (Discovery::default(), Barrier::new(8), AtomicUsize::new(0));
        let runtime = tokio::runtime::Handle::current();
        let answers: Vec<_> = std::thread::scope(|threads| {
            let one = |n: usize| {
                let (all, together, recorded, runtime) = (&all, &together, &recorded, &runtime);
                let request = at(&device, &format!("Line {n}"));
                threads.spawn(move || {
                    let _on = runtime.enter();
                    together.wait();
                    all.start(request, || true, &mut || {
                        recorded.fetch_add(1, SeqCst);
                        Ok(())
                    })
                })
            };
            let threads: Vec<_> = (0..8).map(one).collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).collect()
        });
        let (started, refused): (Vec<_>, Vec<_>) = answers.into_iter().partition(Result::is_ok);
        assert_eq!((started.len(), recorded.load(SeqCst)), (1, 1));
        let channel = started[0].as_ref().unwrap().request.channel.clone();
        for answer in refused {
            assert_eq!(answer.unwrap_err(), DiscoveryFailure::Running(channel.clone()));
        }
        ended(&all, &channel).await;
        assert_eq!(device.datagrams().len(), 2, "one search, and nobody answered it");
    }

    /// Neither the failover nor the stop nor a person waits for a disk that hangs.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_search_that_is_ended_while_its_start_is_recorded_is_over_at_once_and_asks_nobody() {
        for by in ["ada", STANDBY, STOPPING] {
            let (all, device) = (Discovery::default(), silent_device().await);
            let (go, started) = start_that_hangs(&all, at(&device, "Line 1")).await;
            assert_eq!(start(&all, at(&device, "Line 2")), Err(DiscoveryFailure::Running("Line 1".into())));
            match by {
                STANDBY => at_once(all.stop()).await,
                STOPPING => at_once(all.close()).await,
                who => assert_eq!(at_once(all.cancel("Line 1", who)).await.unwrap().state, DiscoveryState::Cancelled),
            }
            assert_eq!(all.state("Line 1").unwrap().state, DiscoveryState::Cancelled, "{by}");
            if by == STOPPING {
                assert_eq!(start(&all, at(&device, "Line 2")), Err(DiscoveryFailure::Stopping));
            } else {
                time_for_another_question(&all).await;
            }

            go.send(Ok(())).unwrap();
            let run = started.await.unwrap().unwrap();
            assert_eq!((run.state, run.asked), (DiscoveryState::Cancelled, 0), "{by}");
            if by != STOPPING {
                time_for_another_question(&all).await;
            }
            assert!(device.datagrams().is_empty(), "{by}: {:?}", device.datagrams());
        }
    }

    #[tokio::test]
    async fn a_search_that_is_ended_before_it_begins_gets_no_loop() {
        let (all, device) = (Discovery::default(), device().await);
        let run = all.enter(at(&device, "Line 1"), &|| true).unwrap().keep();
        assert!(run.end_by("ada"));
        assert!(!run.begin());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_start_that_is_not_recorded_leaves_the_last_search_and_the_place_for_the_next_one() {
        let (all, device) = (Discovery::default(), device().await);
        start(&all, at(&device, "Line 1")).unwrap();
        let last = ended(&all, "Line 1").await;
        assert_eq!((last.state.clone(), last.asked, last.devices.len()), (DiscoveryState::Done, 1, 1));

        let failed = all.start(at(&device, "Line 1"), || true, &mut || Err("disk full".into()));
        assert_eq!(failed, Err(DiscoveryFailure::Audit("disk full".into())));
        assert_eq!(all.state("Line 1").unwrap(), last);
        let broken_off = catch_unwind(AssertUnwindSafe(|| {
            let _ = all.start(at(&device, "Line 1"), || true, &mut || panic!("a panic of this test"));
        }));
        assert!(broken_off.is_err());
        assert_eq!(all.state("Line 1").unwrap(), last);

        // one that was ended meanwhile has lost its place, and does not take it from the next one
        let (go, started) = start_that_hangs(&all, at(&device, "Line 2")).await;
        all.stop().await;
        start(&all, at(&device, "Line 3")).unwrap();
        go.send(Err("disk full".into())).unwrap();
        assert_eq!(started.await.unwrap(), Err(DiscoveryFailure::Audit("disk full".into())));
        assert_eq!(ended(&all, "Line 3").await.state, DiscoveryState::Done);
        assert_eq!(device.datagrams().len(), 2, "of the two that were recorded");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_cannot_be_searched_and_a_node_that_may_not_ask_start_nothing() {
        let (all, device) = (Discovery::default(), device().await);
        let record = &mut || panic!("nothing starts, so nothing is recorded");
        let request = DiscoveryRequest { driver: "modbus_tcp".into(), ..at(&device, "Line 1") };
        let why = "modbus_tcp: this driver cannot look for devices";
        assert_eq!(all.start(request, || true, record), Err(DiscoveryFailure::Unsupported(why.into())));
        assert_eq!(all.start(at(&device, "Line 1"), || false, record), Err(DiscoveryFailure::NotActive));
        all.close().await;
        assert_eq!(all.start(at(&device, "Line 1"), || true, record), Err(DiscoveryFailure::Stopping));
        assert_eq!(all.state("Line 1"), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_search_that_is_ended_by_two_was_ended_by_one_and_asks_nobody_any_more() {
        let (all, device) = (Discovery::default(), silent_device().await);
        start(&all, at(&device, "Line 1")).unwrap();
        eventually("the first question", 30, || !device.datagrams().is_empty()).await;
        assert_eq!(all.cancel("Line 2", "ada").await, None, "it is of another channel");
        let (one, other) = tokio::join!(all.cancel("Line 1", "ada"), all.cancel("Line 1", "eve"));
        let run = one.xor(other).expect("one of them has ended it");
        assert_eq!((run.state.clone(), run.asked), (DiscoveryState::Cancelled, 1));
        assert_eq!(all.state("Line 1"), Some(run), "its time does not go on either");
        assert_eq!(all.cancel("Line 1", "ada").await, None, "it has ended");
        time_for_another_question(&all).await;
        assert_eq!(device.datagrams().len(), 1);
    }

    #[tokio::test]
    async fn who_ends_a_search_that_comes_to_its_end_in_that_moment_has_ended_nothing() {
        let (all, device) = (Discovery::default(), device().await);
        // the task of this search is the test
        let run = all.enter(at(&device, "Line 1"), &|| true).unwrap().keep();
        assert!(run.begin());
        let by = tokio::spawn({
            let all = all.clone();
            async move { all.cancel("Line 1", "ada").await }
        });
        eventually("the wish to end it", 30, || run.cancel.is_cancelled()).await;
        run.ended(End::Done);
        assert_eq!(by.await.unwrap(), None);
        assert_eq!(all.state("Line 1").unwrap().state, DiscoveryState::Done);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_pace_goes_on_from_one_search_to_the_next() {
        let (all, device) = (Discovery::default(), device().await);
        let mut not_before = Instant::now();
        for channel in ["Line 1", "Line 2", "Line 3"] {
            start(&all, at(&device, channel)).unwrap();
            // it answers its only question, so each search is over as soon as it has asked
            assert_eq!(ended(&all, channel).await.devices.len(), 1);
            let next = lock(&all.0).not_before.unwrap();
            assert!(next >= not_before + PACE, "{channel}: {:?}", next - not_before);
            not_before = next;
        }
    }

    /// On one thread, so that this test hears what the task logs.
    #[tokio::test]
    async fn a_search_that_breaks_off_has_failed_each_time_with_a_line_in_the_log() {
        let (log, _guard) = logging::tests::listen(logging::FloodControl::system());
        let (all, device) = (Discovery::default(), device().await);
        for _ in 0..2 {
            let (looks, before) = (AtomicUsize::new(0), Instant::now());
            let may_send = move || looks.fetch_add(1, SeqCst) == 0 || panic!("a panic of this test");
            assert_eq!(
                all.start(at(&device, "Line 1"), may_send, &mut || Ok(())).unwrap().state,
                DiscoveryState::Running
            );
            assert_eq!(ended(&all, "Line 1").await.state, DiscoveryState::Failed(BROKEN_OFF.into()));
            assert!(lock(&all.0).not_before.unwrap() >= before + PACE, "the next one keeps the pace");
        }
        let mut failed = logging::tests::lines(&log);
        failed.retain(|line| line["event"] == "discovery.failed");
        assert_eq!(failed.len(), 2, "{failed:?}");
        for line in failed {
            let of_it = ["level", "channel", "error", "reason"].map(|key| line[key].as_str().unwrap().to_owned());
            assert_eq!(of_it, ["error", "Line 1", BROKEN_OFF, "internal"]);
        }

        start(&all, at(&device, "Line 1")).unwrap();
        assert_eq!(ended(&all, "Line 1").await.state, DiscoveryState::Done, "the next one is not kept from it");
    }

    fn project(channels: Value) -> Value {
        json!({"version": 2, "revision": 1, "name": "x", "channels": channels})
    }

    /// A node that is active, without a device.
    async fn node(name: &str) -> Rig {
        Rig::start(name, &project(json!([{"name": "Line 1", "devices": []}])), |_| String::new()).await
    }

    fn start_on(node: &Rig, request: DiscoveryRequest) -> Result<DiscoveryRun, DiscoveryFailure> {
        node.poller.discovery_start(request, &mut || Ok(()))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_that_becomes_the_standby_ends_its_search_and_does_not_go_on_when_it_is_active_again() {
        let (node, device) = (node("discovery-role").await, silent_device().await);
        start_on(&node, at(&device, "Line 1")).unwrap();
        eventually("the first question", 30, || !device.datagrams().is_empty()).await;
        node.poller.set_active(false).await;
        assert_eq!(node.poller.discovery_state("Line 1").unwrap().state, DiscoveryState::Cancelled);
        assert_eq!(start_on(&node, at(&device, "Line 1")), Err(DiscoveryFailure::NotActive));

        node.poller.set_active(true).await;
        time_for_another_question(&node.poller.discovery).await;
        assert_eq!(device.datagrams().len(), 1);
        node.finish().await;
    }

    /// The lease is lost and nobody has told this node to stand by: it has to find out itself, before its next question.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_closed_fence_ends_a_search_for_good_also_when_it_opens_again() {
        let (node, device) = (node("discovery-fence").await, silent_device().await);
        let fence = &node.poller.fence;
        start_on(&node, at(&device, "Line 1")).unwrap();
        eventually("the first question", 30, || !device.datagrams().is_empty()).await;
        let open = fence.swap(0, SeqCst);
        assert_eq!(start_on(&node, at(&device, "Line 1")), Err(DiscoveryFailure::NotActive));
        assert_eq!(ended(&node.poller.discovery, "Line 1").await.state, DiscoveryState::Cancelled);

        fence.store(open, SeqCst);
        time_for_another_question(&node.poller.discovery).await;
        assert_eq!(device.datagrams().len(), 1);
        node.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reload_does_not_touch_a_search_whose_channel_it_takes_away() {
        let (node, device) = (node("discovery-reload").await, silent_device().await);
        start_on(&node, at(&device, "Line 1")).unwrap();
        eventually("the first question", 30, || !device.datagrams().is_empty()).await;
        node.write_project(&project(json!([])));
        node.poller.reload().await.unwrap();
        assert_eq!(ended(&node.poller.discovery, "Line 1").await.state, DiscoveryState::Done);
        assert_eq!(device.datagrams().len(), 2);
        node.finish().await;
    }

    /// A disk that hangs holds up neither the reload, nor the change of role, nor the stop.
    #[tokio::test(flavor = "multi_thread")]
    async fn while_a_start_is_recorded_the_node_reloads_stands_by_and_stops() {
        let (node, device) = (node("discovery-disk").await, silent_device().await);
        let hangs = |request| {
            let (go, wait) = mpsc::channel::<Result<(), String>>();
            let engine = node.poller.clone();
            (go, spawn_blocking(move || engine.discovery_start(request, &mut || wait.recv().unwrap())))
        };
        let state = |channel| node.poller.discovery_state(channel).map(|run| run.state);

        let (go_1, started_1) = hangs(at(&device, "Line 1"));
        eventually("the start to be recorded", 30, || state("Line 1").is_some()).await;
        at_once(node.poller.reload()).await.unwrap();
        assert_eq!(state("Line 1"), Some(DiscoveryState::Running));
        at_once(node.poller.set_active(false)).await;
        assert_eq!(state("Line 1"), Some(DiscoveryState::Cancelled));

        node.poller.set_active(true).await;
        let (go_2, started_2) = hangs(at(&device, "Line 2"));
        eventually("the second start to be recorded", 30, || state("Line 2").is_some()).await;
        at_once(node.poller.stop()).await;
        assert_eq!(state("Line 2"), Some(DiscoveryState::Cancelled));
        assert_eq!(start_on(&node, at(&device, "Line 3")), Err(DiscoveryFailure::Stopping));

        for (go, started) in [(go_1, started_1), (go_2, started_2)] {
            go.send(Ok(())).unwrap();
            assert_eq!(started.await.unwrap().unwrap().state, DiscoveryState::Cancelled);
        }
        assert!(device.datagrams().is_empty(), "{:?}", device.datagrams());
        node.finish().await;
    }

    /// The texts are those of the loop, with what Linux, macOS and Windows say.
    #[test]
    fn a_search_that_could_not_ask_names_a_reason_that_fits_a_network() {
        for (why, code) in [
            ("no question could be sent: 192.0.2.1: Network is unreachable (os error 101)", "unreachable"),
            ("no question could be sent: 192.0.2.1: No route to host (os error 113)", "unreachable"),
            ("no question could be sent: 192.0.2.1: Operation not permitted (os error 1)", "internal"),
            ("no question could be sent: 192.0.2.1: Permission denied (os error 13)", "internal"),
            ("cannot open a UDP socket: Too many open files (os error 24)", "internal"),
            (BROKEN_OFF, "internal"),
        ] {
            assert_eq!(reason(why), code, "{why}");
        }
    }
}
