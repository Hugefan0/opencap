//! Channels of one `serialization_group` (CH-14, D-768), against PLCs that write down when each request began and ended.

mod plant;

use std::sync::Arc;
use std::time::Duration;

use opentag_core::client_rates::ClientRates;
use opentag_core::config::{Channel, HostPort, ScanMode, SerializationMode};
use opentag_core::health::State;
use opentag_core::store::TagStore;
use opentag_core::turn::TurnGroups;
use opentag_core::value::Quality;
use opentag_core::worker::{ChannelWorker, WorkerOptions};
use opentag_testkit::wait::eventually;
use plant::{device, opts, Plant, Request};

struct Radio {
    plant: Plant,
    store: Arc<TagStore>,
    groups: Arc<TurnGroups>,
}

impl Radio {
    fn new(takes_ms: u64) -> Self {
        let plant = Plant::default();
        plant.site().takes = Duration::from_millis(takes_ms);
        Self { plant, store: Arc::new(TagStore::new()), groups: Arc::default() }
    }

    /// A channel of the group with one device `D1` of `tags` requests.
    fn channel(&self, name: &str, tags: usize, per_turn: i64) -> Arc<ChannelWorker> {
        let mut d = device(&format!("{name}/D1"), &format!("{name}.example"), tags);
        d.scan_ms = 1;
        self.start(Channel { transactions_per_turn: per_turn, ..Channel::new(name, vec![d]) })
    }

    fn start(&self, channel: Channel) -> Arc<ChannelWorker> {
        let channel = Channel { serialization_group: Some("Radio".into()), ..channel };
        self.plant.worker(channel, &self.store, WorkerOptions { turns: self.groups.clone(), ..opts() })
    }

    /// Every request until now in the order they went out; no two were on the medium together.
    fn requests(&self) -> Vec<Request> {
        let all = self.plant.site().requests.clone();
        for pair in all.windows(2) {
            assert!(pair[1].began >= pair[0].ended, "one at a time over all channels: {pair:?}");
        }
        all
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn three_channels_take_turns_of_the_requests_each_may_send() {
    let radio = Radio::new(0);
    let per_turn = [("A", 2), ("B", 1), ("C", 3)];
    let tags = [("A", 5), ("B", 4), ("C", 7)];
    let workers = [0, 1, 2].map(|i| radio.channel(per_turn[i].0, tags[i].1, per_turn[i].1));
    let [a, b, c] = &workers;
    for (w, id) in [(a, "A/D1"), (b, "B/D1"), (c, "C/D1")] {
        w.read_once(id).await.unwrap();
    }
    // connected: from here on each has nothing but its reads. The first is slow enough for all to be waiting after it.
    radio.plant.site().takes = Duration::from_millis(40);
    radio.plant.site().requests.clear();
    let before = workers.each_ref().map(|w| w.turns().unwrap().turns);
    tokio::try_join!(a.read_once("A/D1"), b.read_once("B/D1"), c.read_once("C/D1")).unwrap();

    let order: String = radio.requests().iter().map(|r| r.channel.clone()).collect();
    let mut left = tags.map(|(_, n)| n);
    let mut at = tags.iter().position(|(name, _)| order.starts_with(name)).unwrap();
    let mut expected = String::new();
    while left != [0; 3] {
        let n = left[at].min(per_turn[at].1 as usize);
        expected += &per_turn[at].0.repeat(n);
        left[at] -= n;
        at = (at + 1) % 3;
    }
    assert_eq!(order, expected);
    let turns = [0, 1, 2].map(|i| workers[i].turns().unwrap().turns - before[i]);
    assert_eq!(turns, [3, 4, 3]);
    let status = a.turns().unwrap();
    assert_eq!((status.group.as_str(), status.transactions_per_turn, status.owner), ("Radio", 2, false));
    assert!(status.owned_seconds >= 0.2, "five requests of 40 ms: {status:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_does_not_answer_holds_up_the_others_only_until_it_is_demoted() {
    let radio = Radio::new(1);
    radio.plant.site().mute.insert("Mute.example:502".into());
    let (mute, good) = (radio.channel("Mute", 1, 1), radio.channel("Good", 3, 2));
    mute.start();
    good.start();
    let state = |w: &ChannelWorker, id: &str| w.device_status(id).unwrap().state;
    eventually("demoted", 20.0, || state(&mute, "Mute/D1") == State::Demoted).await;
    let asked = radio.plant.count("read", "Mute/D1");
    let read = radio.plant.count("read", "Good/D1");
    assert!(read > 0, "the other channel had its turns between the timeouts");
    eventually("the other goes on", 20.0, || radio.plant.count("read", "Good/D1") > read + 50).await;
    assert_eq!((state(&good, "Good/D1"), radio.plant.count("read", "Mute/D1")), (State::Ok, asked));
    let all = radio.requests();
    let demoted = all.iter().rposition(|r| r.channel == "Mute").unwrap();
    assert!(all[demoted + 1..].iter().all(|r| r.channel == "Good"));
    // a channel that is stopped leaves the group, also in the middle of a request
    radio.plant.site().mute.insert("Good.example:502".into());
    good.stop().await;
    mute.stop().await;
    radio.plant.site().mute.clear();
    radio.channel("Next", 1, 1).read_once("Next/D1").await.unwrap();
}

/// Requests of the other channels between two of a read-once on `Asked`, the most there were.
async fn most_between(mode: SerializationMode) -> usize {
    let radio = Radio::new(3);
    radio.groups.set_mode(mode);
    let busy = ["X", "Y", "Z"].map(|name| radio.channel(name, 8, 1));
    let asked = radio.channel("Asked", 8, 1);
    for w in &busy {
        w.start();
    }
    eventually("all are read", 20.0, || ["X/D1", "Y/D1", "Z/D1"].iter().all(|id| radio.plant.count("read", id) > 3))
        .await;
    asked.read_once("Asked/D1").await.unwrap();
    for w in &busy {
        w.stop().await;
    }
    let all = radio.requests();
    let mine: Vec<usize> = (0..all.len()).filter(|i| all[*i].channel == "Asked").collect();
    mine.windows(2).map(|p| p[1] - p[0] - 1).max().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn with_priority_a_read_once_has_the_next_turn() {
    assert!(most_between(SerializationMode::LoadBalanced).await >= 2, "in turn with three busy channels");
    assert!(most_between(SerializationMode::Priority).await <= 1, "after the turn that is going on");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_channel_that_waits_out_its_delay_leaves_the_medium_to_the_others() {
    let radio = Radio::new(1);
    let mut slow = device("Slow/D1", "Slow.example", 3);
    slow.inter_request_delay_ms = 300;
    let slow = radio.start(Channel { transactions_per_turn: 99, ..Channel::new("Slow", vec![slow]) });
    let fast = radio.channel("Fast", 3, 1);
    fast.start();
    eventually("read", 20.0, || radio.plant.count("read", "Fast/D1") > 3).await;
    slow.read_once("Slow/D1").await.unwrap();
    fast.stop().await;
    let all = radio.requests();
    let reads: Vec<usize> = (0..all.len()).filter(|i| all[*i].device == "Slow/D1").collect();
    assert_eq!(reads.len(), 4, "a connect and three reads");
    for pair in reads.windows(2) {
        assert!(all[pair[1]].began - all[pair[0]].ended >= 0.299, "the delay holds");
        assert!(pair[1] - pair[0] > 5, "the other channel used it: {pair:?}");
    }
}

/// The scan modes (D-769) send nothing past the rules of the wire: a read-once of devices on demand waits for its delays, takes
/// its turns, and goes over the alternate.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_on_demand_waits_its_delays_takes_its_turn_and_uses_the_alternate() {
    let radio = Radio::new(2);
    let on_demand = |id: &str, host: &str, pause: i64| {
        let mut d = device(id, host, 3);
        d.scan_mode = ScanMode::Demand;
        (d.inter_request_delay_ms, d.scan_ms) = (pause, 60_000);
        d
    };
    let mut first = on_demand("Demand/D1", "192.0.2.1", 60);
    first.hosts = vec![HostPort { host: "192.0.2.2".into(), port: 502 }];
    let devices = vec![first, on_demand("Demand/D2", "192.0.2.3", 0)];
    let asked = radio.start(Channel { inter_device_delay_ms: 120, ..Channel::new("Demand", devices) });
    let busy = radio.channel("Busy", 5, 1);
    asked.start();
    busy.start();
    eventually("the other channel is read", 20.0, || radio.plant.count("read", "Busy/D1") > 10).await;
    assert_eq!(radio.plant.count("connect", "Demand/D1"), 0, "nobody asked");
    let of = |id: &str| radio.requests().into_iter().filter(|r| r.device == id).collect::<Vec<Request>>();
    let good = |id: &str| radio.store.get(id, "T2").is_some_and(|v| v.quality == Quality::Good);
    let status = |id: &str| asked.device_status(id).unwrap();

    asked.read_once("Demand/D1").await.unwrap();
    asked.read_once("Demand/D2").await.unwrap();
    assert!(good("Demand/D1") && good("Demand/D2"));
    let (one, two) = (of("Demand/D1"), of("Demand/D2"));
    assert_eq!((one.len(), two.len()), (4, 4), "a connect and three reads each");
    assert!(one.windows(2).all(|p| p[1].began - p[0].ended >= 0.059), "the pause between requests: {one:?}");
    assert!(two[0].began - one[3].ended >= 0.119, "the gap between devices: {one:?} {two:?}");

    // the first address connects and does not answer any more: the same read-once goes on over the other
    radio.plant.site().mute.insert("192.0.2.1:502".into());
    asked.read_once("Demand/D1").await.unwrap();
    assert!(good("Demand/D1"));
    let path = status("Demand/D1").path.unwrap();
    assert_eq!((path.active.as_str(), path.switches), ("192.0.2.2:502", 1));
    // neither answers: each is tried once more, and then the read has failed
    radio.plant.site().down.insert("192.0.2.2:502".into());
    asked.read_once("Demand/D1").await.unwrap();
    assert_eq!((status("Demand/D1").state, status("Demand/D1").path.unwrap().switches), (State::Offline, 3));
    assert_eq!(radio.plant.site().most_open["Demand/D1"], 1, "never two connections");
    assert!(asked.turns().unwrap().turns >= 12, "every request had its turn: {:?}", asked.turns());
    busy.stop().await;
    asked.stop().await;
    radio.requests();
}

/// A block that a client's rate moved to another schedule slot is read by the same cycle, under the same rules.
#[tokio::test(flavor = "multi_thread")]
async fn blocks_that_follow_the_clients_take_their_turns_in_every_slot() {
    let radio = Radio::new(2);
    let rates = ClientRates::new();
    let mut d = device("Follows/D1", "Follows.example", 4);
    d.scan_mode = ScanMode::Client;
    (d.scan_ms, d.inter_request_delay_ms) = (60_000, 15);
    let channel = Channel { serialization_group: Some("Radio".into()), ..Channel::new("Follows", vec![d]) };
    let options = WorkerOptions { turns: radio.groups.clone(), client_rates: Some(rates.clone()), ..opts() };
    let follows = radio.plant.worker(channel, &radio.store, options);
    let busy = radio.channel("Busy", 5, 2);
    busy.start();
    follows.start();
    eventually("each tag once", 20.0, || radio.plant.count("read", "Follows/D1") >= 4).await;
    let (holder, id) = (rates.holder(), Arc::from("Follows/D1"));
    for (item, tag) in ["T0", "T1", "T2", "T3"].into_iter().enumerate() {
        holder.set(item as u64, &id, &Arc::from(tag), if item < 2 { 50.0 } else { 100.0 });
    }
    eventually("as often as the clients ask", 20.0, || radio.plant.count("read", "Follows/D1") >= 30).await;
    follows.stop().await;
    busy.stop().await;
    let mine: Vec<Request> = radio.requests().into_iter().filter(|r| r.device == "Follows/D1").collect();
    assert!(mine.windows(2).all(|p| p[1].began - p[0].ended >= 0.014), "the pause holds in every slot: {mine:?}");
    let turns = follows.turns().unwrap().turns;
    assert!(turns >= mine.len() as u64, "one request a turn: {turns} for {}", mine.len());
}

#[cfg(feature = "writes")]
mod writes {
    use std::sync::Mutex;

    use opentag_core::value::{mono, Value};
    use opentag_core::writes::{Look, WriteFrame, WriteOutcome};

    use super::*;

    fn frame(id: &str) -> WriteFrame {
        let d = device(id, "192.0.2.1", 1);
        WriteFrame::unchecked_for_tests(&d, &d.tags[0], Value::Int(1))
    }

    /// The last look (D-753) is taken when the turn has come, directly before the frame.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_waits_for_its_turn_and_looks_once_more_after_it() {
        let radio = Radio::new(0);
        let (other, w) = (radio.channel("Other", 1, 1), radio.channel("Written", 1, 1));
        w.read_once("Written/D1").await.unwrap();
        other.read_once("Other/D1").await.unwrap();
        radio.plant.site().takes = Duration::from_millis(300);
        let reading = tokio::spawn({
            let other = other.clone();
            async move { other.read_once("Other/D1").await.map(drop) }
        });
        eventually("the other has the medium", 10.0, || other.turns().unwrap().owner).await;
        let looked = Mutex::new(0.0);
        let look = Look {
            checks: &|_| {
                *looked.lock().unwrap() = mono();
                Ok(())
            },
            switches: &|| Ok(()),
        };
        let answer = w.write("Written/D1", &frame("Written/D1"), look).await.unwrap();
        assert!(matches!(answer, WriteOutcome::Written { .. }), "{answer:?}");
        reading.await.unwrap().unwrap();
        let all = radio.requests();
        let [.., read, write] = &all[..] else { panic!("{all:?}") };
        assert_eq!((read.what, write.what), ("read", "write"));
        let looked = *looked.lock().unwrap();
        assert!(looked >= read.ended && looked <= write.began, "{looked} {all:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_that_waits_for_its_turn_when_the_channel_stops_is_not_sent() {
        let radio = Radio::new(0);
        let (other, w) = (radio.channel("Holder", 1, 1), radio.channel("Stopped", 1, 1));
        w.read_once("Stopped/D1").await.unwrap();
        other.read_once("Holder/D1").await.unwrap();
        radio.plant.site().takes = Duration::from_millis(400);
        let reading = tokio::spawn({
            let other = other.clone();
            async move { other.read_once("Holder/D1").await.map(drop) }
        });
        eventually("the other has the medium", 10.0, || other.turns().unwrap().owner).await;
        let writing = tokio::spawn({
            let w = w.clone();
            async move {
                w.write("Stopped/D1", &frame("Stopped/D1"), Look { checks: &|_| Ok(()), switches: &|| Ok(()) }).await
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await; // it waits now; if not yet, it is refused for the same reason
        w.stop().await;
        let answer = writing.await.unwrap();
        assert!(!matches!(answer, Ok(WriteOutcome::Written { .. })), "{answer:?}");
        reading.await.unwrap().unwrap();
        assert_eq!(radio.plant.count("write", "Stopped/D1"), 0);
        radio.requests();
    }
}
