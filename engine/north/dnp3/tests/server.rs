//! The outstation over a real TCP socket, driven by raw frames built with the codec: link requests and addressing,
//! every application function, events from the change bus, two masters, limits and a stop. A master written here, from
//! the codec, shares nothing with the outstation's own code but the frame layouts.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

use opencap_core::config::dnp3_server::Dnp3ServerCfg;
use opencap_core::config::{DType, Device, Tag};
use opencap_core::health::{HealthStatus, State};
use opencap_core::store::{DeviceWriter, TagStore, TagStoreReader};
use opencap_core::value::{now_utc, Quality, TagValue, Value};
use opencap_dnp3::link::{self, Decoder, Frame};
use opencap_dnp3::request::function;
use opencap_dnp3::response::{parse_response, Iin, PointKind, PointValue, Response};
use opencap_dnp3::transport::{segment, Reassembler};
use opencap_north::plugin::{DeviceStatusReader, NorthContext, NorthPlugin};
use opencap_north_dnp3::{Dnp3North, Dnp3Status};

const OUTSTATION: u16 = 10;
const MASTER: u16 = 1;
const DEVICE: &str = "SITE/PLC";

fn hex(s: &str) -> Vec<u8> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

struct Rig {
    port: u16,
    writer: DeviceWriter,
    reader: TagStoreReader,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    status: Dnp3Status,
}

impl Rig {
    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }
    fn set(&self, tag: &str, v: Value) {
        let tv = TagValue::new(Some(v), Quality::Good, Some(now_utc()));
        assert!(self.writer.update([(tag, &tv)]));
    }
    fn version(&self) -> u64 {
        self.reader.snapshot(DEVICE).version()
    }
}

fn device() -> Device {
    let tags = vec![
        Tag::new("Level", "40001", DType::Float32),
        Tag::new("Count", "40003", DType::Uint32),
        Tag::new("Temp", "40005", DType::Int16),
        Tag::new("Run", "00001", DType::Bool),
        Tag::new("Alarm", "10001", DType::Bool),
    ];
    Device::new(DEVICE, "SITE", "PLC", "modbus_tcp", "192.0.2.1", 502, tags)
}

fn base_cfg() -> Dnp3ServerCfg {
    serde_json::from_value(serde_json::json!({
        "enabled": true,
        "outstation_address": OUTSTATION,
        "master_addresses": [MASTER, 2],
        "confirm_timeout_s": 1,
        "map": [
            {"tag": "SITE.PLC.Level", "type": "analog_input", "index": 0},
            {"tag": "SITE.PLC.Temp", "type": "analog_input", "index": 1, "variation": 2, "event_variation": 4},
            {"tag": "SITE.PLC.Count", "type": "counter", "index": 0},
            {"tag": "SITE.PLC.Run", "type": "binary_input", "index": 0},
            {"tag": "SITE.PLC.Alarm", "type": "binary_input", "index": 1, "class": 2},
            {"tag": "SITE.PLC.Gone", "type": "analog_input", "index": 50}
        ]
    }))
    .unwrap()
}

async fn rig(edit: impl FnOnce(&mut Dnp3ServerCfg)) -> Rig {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let dev = device();
    let store = Arc::new(TagStore::with_options(64, None));
    let writer = store.register(&dev);
    let mut cfg = base_cfg();
    edit(&mut cfg);
    let north = Dnp3North::new(cfg, &[dev]).unwrap().with_listener(listener);
    let status = north.status();
    let st = DeviceStatusReader::new(|_| Some(HealthStatus { state: State::Ok, last_good: None, errors: 0 }));
    let mut ctx = NorthContext::new("dnp3", store.reader(), st);
    let shutdown = CancellationToken::new();
    ctx.shutdown = shutdown.clone();
    let task = tokio::spawn(async move {
        if let Err(e) = Box::new(north).run(ctx).await {
            panic!("plugin: {e}")
        }
    });
    let r = Rig { port, writer, reader: store.reader(), shutdown, task, status };
    r.set("Level", Value::Float(12.5));
    r.set("Count", Value::Int(7));
    r.set("Temp", Value::Int(-40));
    r.set("Run", Value::Bool(true));
    r.set("Alarm", Value::Bool(false));
    r
}

/// A master built from the codec.
struct Master {
    stream: TcpStream,
    decoder: Decoder,
    reassembler: Reassembler,
    tx_seq: u8,
    me: u16,
    to: u16,
}

impl Master {
    async fn connect(port: u16) -> Self {
        Self::connect_as(port, MASTER, OUTSTATION).await
    }

    async fn connect_as(port: u16, me: u16, to: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        Master { stream, decoder: Decoder::new(), reassembler: Reassembler::new(1 << 16), tx_seq: 0, me, to }
    }

    async fn send_frame(&mut self, control: u8, dest: u16, data: Vec<u8>) {
        let bytes = link::encode(&Frame { control, dest, src: self.me, data }).unwrap();
        self.stream.write_all(&bytes).await.unwrap();
    }

    /// An application fragment as unconfirmed user data.
    async fn send(&mut self, fragment: &[u8]) {
        for seg in segment(fragment, &mut self.tx_seq) {
            self.send_frame(0xC4, self.to, seg).await;
        }
    }

    async fn frame(&mut self) -> Option<Frame> {
        self.frame_within(Duration::from_secs(3)).await
    }

    async fn frame_within(&mut self, wait: Duration) -> Option<Frame> {
        let deadline = tokio::time::Instant::now() + wait;
        let mut buf = [0u8; 4096];
        loop {
            if let Some(f) = self.decoder.next_frame() {
                return Some(f);
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(left, self.stream.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => self.decoder.push(&buf[..n]),
                _ => return None,
            }
        }
    }

    /// The next application fragment from the outstation.
    async fn app(&mut self) -> Vec<u8> {
        loop {
            let f = self.frame().await.expect("a frame from the outstation");
            assert!(!f.from_master(), "the outstation sends with DIR clear");
            assert_eq!((f.dest, f.src), (self.me, OUTSTATION), "addresses");
            assert!(f.is_primary() && f.function() == link::primary::UNCONFIRMED_USER_DATA, "{f:?}");
            if let Some(whole) = self.reassembler.push(&f.data).unwrap() {
                return whole;
            }
        }
    }

    async fn response(&mut self) -> Response {
        parse_response(&self.app().await).unwrap()
    }

    /// Nothing arrives within a short while.
    async fn silent(&mut self) -> bool {
        self.silent_for(300).await
    }

    async fn silent_for(&mut self, ms: u64) -> bool {
        self.frame_within(Duration::from_millis(ms)).await.is_none()
    }

    async fn read(&mut self, seq: u8, objects: &str) -> Response {
        let mut f = vec![0xC0 | seq, function::READ];
        f.extend(hex(objects));
        self.send(&f).await;
        self.response().await
    }

    async fn confirm(&mut self, seq: u8) {
        self.send(&[0xC0 | seq, function::CONFIRM]).await;
    }
}

async fn closed(s: &mut TcpStream) -> bool {
    let mut buf = [0u8; 16];
    matches!(tokio::time::timeout(Duration::from_secs(2), s.read(&mut buf)).await, Ok(Ok(0)) | Ok(Err(_)))
}

#[tokio::test]
async fn an_integrity_poll_over_the_wire_returns_the_tags_and_the_restart_bit() {
    let r = rig(|_| {}).await;
    let mut m = Master::connect(r.port).await;
    let resp = m.read(2, "3C 02 06 3C 03 06 3C 04 06 3C 01 06").await;
    assert_eq!((resp.fir, resp.fin, resp.seq), (true, true, 2));
    assert!(resp.iin.device_restart());
    let got: Vec<(PointKind, u32, PointValue)> = resp.measurements.iter().map(|x| (x.kind, x.index, x.value)).collect();
    assert_eq!(
        got,
        vec![
            (PointKind::BinaryInput, 0, PointValue::Binary(true)),
            (PointKind::BinaryInput, 1, PointValue::Binary(false)),
            (PointKind::Counter, 0, PointValue::Count(7)),
            (PointKind::AnalogInput, 0, PointValue::Float(12.5)),
            (PointKind::AnalogInput, 1, PointValue::Int(-40)),
        ],
        "the mapped tag that is not in the project is skipped, the rest are served"
    );
    assert_eq!(r.status.mapped, 5);
    assert_eq!(r.status.skipped, vec!["SITE.PLC.Gone".to_string()]);
    // a value follows the store
    r.set("Level", Value::Float(-1.0));
    let resp = m.read(3, "1E 00 06").await;
    assert_eq!(resp.measurements[0].value, PointValue::Float(-1.0));
    r.stop().await;
}

#[tokio::test]
async fn link_requests_are_answered_by_the_link_layer() {
    let r = rig(|_| {}).await;
    let mut m = Master::connect(r.port).await;
    // request link status -> LINK_STATUS
    m.send_frame(0xC9, OUTSTATION, vec![]).await;
    let f = m.frame().await.unwrap();
    assert_eq!((f.control, f.dest, f.src), (0x0B, MASTER, OUTSTATION));
    // a confirmed frame before the link is reset: NACK
    m.send_frame(0xD3, OUTSTATION, vec![0xC0, 0xC0, 0x01]).await;
    assert_eq!(m.frame().await.unwrap().control, 0x01, "NACK");
    // reset link states -> ACK, then confirmed user data with FCB 1, then 0
    m.send_frame(0xC0, OUTSTATION, vec![]).await;
    assert_eq!(m.frame().await.unwrap().control, 0x00, "ACK");
    let read = |seq: u8| segment(&[0xC0 | seq, 0x01, 0x3C, 0x01, 0x06], &mut 0);
    m.send_frame(0xF3, OUTSTATION, read(1).remove(0)).await; // DIR PRM FCB FCV, function 3
    assert_eq!(m.frame().await.unwrap().control, 0x00, "ACK");
    assert_eq!(m.response().await.seq, 1);
    // the same frame again (its ACK was lost): acknowledged, not used twice
    m.send_frame(0xF3, OUTSTATION, read(1).remove(0)).await;
    assert_eq!(m.frame().await.unwrap().control, 0x00);
    assert!(m.silent().await, "no second response to a repeated frame");
    m.send_frame(0xD3, OUTSTATION, read(2).remove(0)).await; // FCB 0
    assert_eq!(m.frame().await.unwrap().control, 0x00);
    assert!(m.response().await.fin);
    // test link states with the right FCB
    m.send_frame(0xF2, OUTSTATION, vec![]).await;
    assert_eq!(m.frame().await.unwrap().control, 0x00);
    // a function the link layer does not have
    m.send_frame(0xC7, OUTSTATION, vec![]).await;
    assert_eq!(m.frame().await.unwrap().control, 0x0F, "NOT_SUPPORTED");
    r.stop().await;
}

#[tokio::test]
async fn frames_for_another_station_or_from_a_master_not_listed_get_no_answer() {
    let r = rig(|_| {}).await;
    let mut m = Master::connect(r.port).await;
    let request = [0xC0, 0x01, 0x3C, 0x01, 0x06];
    // another outstation's address, the broadcast addresses
    for dest in [11u16, 0, 0xFFFC, 0xFFFD, 0xFFFE, 0xFFFF] {
        m.send_frame(0xC4, dest, segment(&request, &mut 0).remove(0)).await;
    }
    assert!(m.silent().await);
    // a frame with DIR clear (it claims to come from an outstation), and one that is a secondary frame
    m.send_frame(0x44, OUTSTATION, request.to_vec()).await;
    m.send_frame(0x80, OUTSTATION, vec![]).await;
    assert!(m.silent().await);
    // a master that is not in master_addresses
    let mut other = Master::connect_as(r.port, 77, OUTSTATION).await;
    other.send(&request).await;
    assert!(other.silent().await);
    // the real master is served on the same outstation, and the other one's frames were counted
    assert_eq!(m.read(0, "3C 01 06").await.seq, 0);
    assert!(r.status.counters.frames_dropped.load(Ordering::Relaxed) >= 8);
    // the second listed master is a master too
    let mut two = Master::connect_as(r.port, 2, OUTSTATION).await;
    two.send(&request).await;
    assert!(two.response().await.fin);
    r.stop().await;
}

#[tokio::test]
async fn an_empty_master_list_accepts_any_master() {
    let r = rig(|c| c.master_addresses.clear()).await;
    let mut m = Master::connect_as(r.port, 4242, OUTSTATION).await;
    assert_eq!(m.read(0, "3C 01 06").await.seq, 0);
    r.stop().await;
}

#[tokio::test]
async fn bytes_arriving_one_at_a_time_and_requests_in_one_write_are_both_handled() {
    let r = rig(|_| {}).await;
    let mut m = Master::connect(r.port).await;
    let one = link::encode(&Frame {
        control: 0xC4,
        dest: OUTSTATION,
        src: MASTER,
        data: segment(&[0xC1, 0x01, 0x3C, 0x01, 0x06], &mut 0).remove(0),
    })
    .unwrap();
    for byte in &one {
        m.stream.write_all(&[*byte]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(m.response().await.seq, 1);
    // two requests in one TCP write, answered in order
    let mut two = Vec::new();
    for seq in [2u8, 3] {
        two.extend(
            link::encode(&Frame {
                control: 0xC4,
                dest: OUTSTATION,
                src: MASTER,
                data: segment(&[0xC0 | seq, 0x01, 0x14, 0x00, 0x06], &mut 0).remove(0),
            })
            .unwrap(),
        );
    }
    m.stream.write_all(&two).await.unwrap();
    assert_eq!(m.response().await.seq, 2);
    assert_eq!(m.response().await.seq, 3);
    // garbage and a frame with a bad CRC in between do not stop it
    let mut bad = link::encode(&Frame { control: 0xC4, dest: OUTSTATION, src: MASTER, data: vec![0, 1, 2] }).unwrap();
    *bad.last_mut().unwrap() ^= 0xFF;
    m.stream.write_all(&[0x00, 0x05, 0x13, 0x42]).await.unwrap();
    m.stream.write_all(&bad).await.unwrap();
    assert_eq!(m.read(4, "3C 01 06").await.seq, 4);
    assert!(r.status.counters.frames_dropped.load(Ordering::Relaxed) >= 1);
    r.stop().await;
}

struct Resp {
    iin: Iin,
}

/// The refusal expected for each function code, and what a request of it looks like on the wire.
fn request_of(code: u8) -> Vec<u8> {
    let objects = match code {
        function::WRITE => "32 01 07 01 00 68 E5 CF 8B 01", // g50v1: the time
        function::SELECT | function::OPERATE | function::DIRECT_OPERATE | function::DIRECT_OPERATE_NR => {
            "0C 01 17 01 05 41 01 E8 03 00 00 00 00 00 00 00"
        }
        function::IMMED_FREEZE..=function::FREEZE_AT_TIME_NR => "14 00 06",
        function::ENABLE_UNSOLICITED | function::DISABLE_UNSOLICITED => "3C 02 06 3C 03 06 3C 04 06",
        function::ASSIGN_CLASS => "3C 02 06 14 01 06",
        _ => "",
    };
    let mut f = vec![0xC4, code];
    f.extend(hex(objects));
    f
}

#[tokio::test]
async fn every_function_code_but_read_confirm_and_delay_measure_is_refused_on_the_wire_and_changes_nothing() {
    let r = rig(|_| {}).await;
    let mut m = Master::connect(r.port).await;
    // the master clears the restart bit first, so that every IIN seen below is the refusal's
    m.send(&hex("C0 02 50 01 00 07 07 00")).await;
    assert!(!m.response().await.iin.device_restart());
    let before = (r.version(), r.reader.get(DEVICE, "Level"), r.reader.get(DEVICE, "Run"));
    let mut silent = 0;
    let mut answered = 0;
    let mut ignored = 0;
    for code in (0..=255u8).filter(|c| !matches!(*c, function::CONFIRM | function::READ | function::DELAY_MEASURE)) {
        let name = function::name(code);
        let request = request_of(code);
        m.send(&request).await;
        if function::is_no_response(code) {
            assert!(m.silent_for(60).await, "{name}: the standard says no response");
            silent += 1;
            continue;
        }
        if code >= 0x80 {
            // a response code from a master is not a request; the check is made once, below, for all of them
            ignored += 1;
            continue;
        }
        let frag = m.app().await;
        // the header by hand: the master side of the codec cannot read control objects
        let (control, response_code, iin) = (frag[0], frag[1], Iin(u16::from_le_bytes([frag[2], frag[3]])));
        assert_eq!(
            (control & 0xF0, response_code),
            (0xC0, 0x81),
            "{name}: one whole response, no confirm, not unsolicited"
        );
        let resp = Resp { iin };
        answered += 1;
        match code {
            function::SELECT | function::OPERATE | function::DIRECT_OPERATE => {
                // the CROB echoed with status 4
                assert_eq!(&frag[4..], hex("0C 01 17 01 05 41 01 E8 03 00 00 00 00 00 00 04").as_slice(), "{name}");
                assert!(!resp.iin.no_func_code(), "{name}: the function is known, the control is not supported");
            }
            function::WRITE => {
                assert!(resp.iin.no_func_code(), "{name} of the time: {}", resp.iin);
                assert_eq!(frag.len(), 4);
            }
            _ => {
                assert!(resp.iin.no_func_code(), "{name}: {}", resp.iin);
                assert_eq!(frag.len(), 4, "{name}: nothing but the header");
            }
        }
        assert!(
            !resp.iin.need_time() && !resp.iin.object_unknown() && !resp.iin.parameter_error(),
            "{name}: {}",
            resp.iin
        );
    }
    assert_eq!(ignored, 128);
    assert!(m.silent().await, "128 response function codes from a master: not requests, not answered");
    assert_eq!(
        silent, 5,
        "DIRECT_OPERATE_NR, IMMED_FREEZE_NR, FREEZE_CLEAR_NR, FREEZE_AT_TIME_NR, AUTHENTICATION_REQUEST_NO_ACK"
    );
    assert!(answered >= 30, "{answered}");
    // nothing reached the store: the version of the device and its values are what they were, and the connection works
    let after = (r.version(), r.reader.get(DEVICE, "Level"), r.reader.get(DEVICE, "Run"));
    assert_eq!(before, after);
    assert_eq!(m.read(9, "1E 00 06").await.measurements[0].value, PointValue::Float(12.5));
    // the server counted every refusal, by function code
    let counters = &r.status.counters;
    let refused = counters.refused_requests.load(Ordering::Relaxed);
    assert_eq!(refused, silent + answered, "every refusal counted once");
    let by_code = r.status.refusals.lock().unwrap().clone();
    assert_eq!(by_code.get(&function::DIRECT_OPERATE_NR), Some(&1));
    assert_eq!(by_code.get(&function::COLD_RESTART), Some(&1));
    assert_eq!(by_code.get(&function::ENABLE_UNSOLICITED), Some(&1));
    assert!(!by_code.contains_key(&function::READ));
    r.stop().await;
}

#[tokio::test]
async fn a_write_that_clears_the_restart_bit_is_the_only_write_that_does_anything_and_only_for_that_connection() {
    let r = rig(|_| {}).await;
    let mut a = Master::connect(r.port).await;
    let mut b = Master::connect_as(r.port, 2, OUTSTATION).await;
    assert!(a.read(0, "3C 01 06").await.iin.device_restart());
    a.send(&hex("C1 02 50 01 00 07 07 00")).await;
    let resp = a.response().await;
    assert!(!resp.iin.device_restart() && !resp.iin.parameter_error());
    assert!(!a.read(2, "3C 01 06").await.iin.device_restart());
    assert!(b.read(0, "3C 01 06").await.iin.device_restart(), "another connection is another restart");
    assert_eq!(r.status.counters.refused_requests.load(Ordering::Relaxed), 0, "a restart clear is not a refusal");
    r.stop().await;
}

#[tokio::test]
async fn changes_in_the_store_are_events_with_the_time_of_the_value() {
    let r = rig(|_| {}).await;
    let mut m = Master::connect(r.port).await;
    assert!(!m.read(0, "3C 02 06").await.iin.class_events(1));
    let before = now_utc().timestamp_millis() as u64;
    r.set("Run", Value::Bool(false)); // class 1
    r.set("Level", Value::Float(13.0)); // class 2
    r.set("Count", Value::Int(8)); // class 3
    tokio::time::sleep(Duration::from_millis(200)).await;
    let status = m.read(1, "3C 01 06").await;
    assert!(status.iin.class_events(1) && status.iin.class_events(2) && status.iin.class_events(3));
    let resp = m.read(2, "3C 02 06").await;
    assert!(resp.con);
    assert_eq!(resp.measurements.len(), 1);
    let e = &resp.measurements[0];
    assert_eq!(
        (e.kind, e.index, e.value, e.group, e.variation),
        (PointKind::BinaryInput, 0, PointValue::Binary(false), 2, 2)
    );
    let t = e.time.unwrap().ms;
    assert!(
        t >= before && t <= now_utc().timestamp_millis() as u64,
        "the time of the value, in milliseconds since 1970"
    );
    m.confirm(2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(m.read(3, "3C 02 06").await.measurements.is_empty(), "confirmed events are gone");
    let rest = m.read(4, "3C 03 06 3C 04 06").await;
    let got: Vec<(u8, u8, PointValue)> = rest.measurements.iter().map(|x| (x.group, x.variation, x.value)).collect();
    assert_eq!(got, vec![(32, 7, PointValue::Float(13.0)), (22, 5, PointValue::Count(8))]);
    r.stop().await;
}

#[tokio::test]
async fn an_unconfirmed_response_gives_its_events_back_after_the_timeout() {
    let r = rig(|_| {}).await; // confirm_timeout_s: 1
    let mut m = Master::connect(r.port).await;
    m.read(0, "3C 01 06").await;
    r.set("Run", Value::Bool(false));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let first = m.read(1, "3C 02 06").await;
    assert_eq!(first.measurements.len(), 1);
    // no confirm; the timeout passes; the next request has the event again (and a late confirm does no harm)
    tokio::time::sleep(Duration::from_millis(1300)).await;
    m.confirm(1).await;
    assert!(m.silent().await);
    let again = m.read(2, "3C 02 06").await;
    assert_eq!(again.measurements.len(), 1);
    assert_eq!(r.status.counters.confirm_timeouts.load(Ordering::Relaxed), 1);
    r.stop().await;
}

#[tokio::test]
async fn two_masters_each_get_every_event() {
    let r = rig(|_| {}).await;
    let mut a = Master::connect(r.port).await;
    let mut b = Master::connect_as(r.port, 2, OUTSTATION).await;
    a.read(0, "3C 01 06").await;
    b.read(0, "3C 01 06").await;
    r.set("Run", Value::Bool(false));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let ea = a.read(1, "3C 02 06").await;
    let eb = b.read(1, "3C 02 06").await;
    assert_eq!((ea.measurements.len(), eb.measurements.len()), (1, 1));
    a.confirm(1).await;
    assert!(a.silent().await);
    // a's confirm did not take b's event
    let again = b.read(2, "3C 02 06").await;
    assert_eq!(again.measurements.len(), 1);
    r.stop().await;
}

#[tokio::test]
async fn a_burst_of_changes_past_the_buffer_is_an_overflow_the_master_is_told_about() {
    let r = rig(|c| c.event_buffer_size = 5).await;
    let mut m = Master::connect(r.port).await;
    m.read(0, "3C 01 06").await;
    for n in 0..20 {
        r.set("Run", Value::Bool(n % 2 == 1));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let resp = m.read(1, "3C 02 06").await;
    assert!(resp.iin.event_buffer_overflow());
    assert_eq!(resp.measurements.len(), 5, "the newest five of the class");
    m.confirm(1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!m.read(2, "3C 02 06").await.iin.event_buffer_overflow());
    assert!(r.status.counters.events_dropped.load(Ordering::Relaxed) >= 15);
    r.stop().await;
}

#[tokio::test]
async fn a_long_response_over_the_wire_is_confirmed_fragment_by_fragment() {
    let entries: Vec<serde_json::Value> = (0..400)
        .map(|i| serde_json::json!({"tag": "SITE.PLC.Temp", "type": "analog_input", "index": i, "variation": 1, "class": 0}))
        .collect();
    let r = rig(|c| {
        c.map = serde_json::from_value(serde_json::Value::Array(entries)).unwrap();
        c.max_fragment_size = 249;
    })
    .await;
    let mut m = Master::connect(r.port).await;
    let mut resp = m.read(5, "3C 01 06").await;
    let mut seen = resp.measurements.len();
    let mut seq = 5u8;
    while !resp.fin {
        assert!(resp.con, "a fragment that is not the last asks for a confirm");
        m.confirm(seq).await;
        resp = m.response().await;
        seq = (seq + 1) & 0x0F;
        assert_eq!((resp.seq, resp.fir), (seq, false));
        seen += resp.measurements.len();
    }
    assert_eq!(seen, 400);
    r.stop().await;
}

#[tokio::test]
async fn the_connection_limit_and_the_allow_list() {
    let r = rig(|c| c.max_connections = 2).await;
    let (mut a, mut b) = (Master::connect(r.port).await, Master::connect(r.port).await);
    assert!(a.read(0, "3C 01 06").await.fin && b.read(0, "3C 01 06").await.fin);
    let mut third = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    assert!(closed(&mut third).await, "refused");
    drop(a);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut again = Master::connect(r.port).await;
    assert!(again.read(0, "3C 01 06").await.fin, "a slot came free");
    drop((again, b));
    r.stop().await;

    let r = rig(|c| c.allowed_clients = vec!["10.9.9.9".into()]).await;
    let mut s = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    assert!(closed(&mut s).await);
    assert_eq!(r.status.counters.refused_connections.load(Ordering::Relaxed), 1);
    r.stop().await;
}

#[tokio::test]
async fn an_idle_connection_is_closed_even_while_the_store_changes_and_a_stop_closes_the_rest() {
    let r = rig(|c| c.idle_timeout_s = 1).await;
    let mut s = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    // changes keep arriving, the master says nothing
    for n in 0..8 {
        r.set("Run", Value::Bool(n % 2 == 0));
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(closed(&mut s).await);
    let mut open = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    let port = r.port;
    r.stop().await;
    assert!(closed(&mut open).await);
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err(), "the listener is gone");
}

// ---- the status (`GET /api/v1/dnp3-server/status`, D-610)

/// Wait until `f` holds: the server updates its status after it has answered, so a read right after a reply may be early.
async fn until(what: &str, f: impl Fn() -> bool) {
    let t0 = std::time::Instant::now();
    while !f() {
        assert!(t0.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn the_status_says_it_listens_which_points_it_serves_and_which_it_could_not_resolve() {
    let r = rig(|_| {}).await;
    until("the server to listen", || r.status.core().running()).await;
    let v = r.status.snapshot();
    assert_eq!((v["name"].clone(), v["running"].clone()), (serde_json::json!("dnp3"), serde_json::json!(true)));
    assert_eq!(v["listen"], format!("127.0.0.1:{}", r.port));
    assert_eq!(
        (v["outstation_address"].clone(), v["master_addresses"].clone()),
        (10.into(), serde_json::json!([1, 2]))
    );
    assert_eq!(v["points"]["mapped"], 5);
    assert_eq!(v["points"]["unresolved"], 1);
    assert_eq!(
        v["points"]["unresolved_list"][0],
        serde_json::json!({"tag": "SITE.PLC.Gone", "reason": "device SITE.PLC has no tag Gone"})
    );
    let core = r.status.core().clone();
    r.stop().await;
    assert!(!core.running());
}

#[tokio::test]
async fn a_master_is_listed_with_its_address_and_a_link_frame_and_a_read_are_answered_requests() {
    let r = rig(|_| {}).await;
    let mut m = Master::connect(r.port).await;
    let core = r.status.core().clone();
    until("the connection", || core.connections() == 1).await;
    // not heard from yet: the master's address is not known
    assert!(r.status.snapshot()["connections"]["listed"][0]["master"].is_null());
    // a link frame (request link status) and an integrity poll
    m.send_frame(0xC9, OUTSTATION, vec![]).await;
    assert_eq!(m.frame().await.unwrap().control, 0x0B);
    let _ = m.read(2, "3C 02 06 3C 03 06 3C 04 06 3C 01 06").await;
    until("the poll to be counted", || core.answered() == 2).await;
    let v = r.status.snapshot();
    assert_eq!(v["requests"], serde_json::json!({"answered": 2, "refused": 0, "refused_commands": 0}));
    assert_eq!((v["link_replies"].clone(), v["reads"].clone()), (1.into(), 1.into()));
    let conn = &v["connections"]["listed"][0];
    assert!(conn["peer"].as_str().is_some_and(|p| p.starts_with("127.0.0.1:")), "{conn}");
    assert_eq!(conn["master"], MASTER);
    assert_eq!(conn["requests"], 2);
    assert!(conn["bytes_in"].as_u64().unwrap() > 0 && conn["bytes_out"].as_u64().unwrap() > 0, "{conn}");
    assert_eq!(v["bytes"]["in"], conn["bytes_in"]);
    assert_eq!(v["connections"]["max"], 4, "the default limit of connections");
    drop(m);
    until("the connection to leave", || core.connections() == 0).await;
    let v = r.status.snapshot();
    assert_eq!((v["connections"]["total"].clone(), v["requests"]["answered"].clone()), (1.into(), 2.into()));
    r.stop().await;
}

#[tokio::test]
async fn controls_writes_and_restarts_are_refused_and_counted_as_commands_other_refusals_are_not() {
    let r = rig(|_| {}).await;
    let mut m = Master::connect(r.port).await;
    m.send(&hex("C0 02 50 01 00 07 07 00")).await; // clear the restart bit: a write that is allowed
    let _ = m.response().await;
    let core = r.status.core().clone();
    // commands: write of the time, select, operate, direct operate, direct operate without response, a freeze, a cold restart
    for code in [
        function::WRITE,
        function::SELECT,
        function::OPERATE,
        function::DIRECT_OPERATE,
        function::DIRECT_OPERATE_NR,
        function::IMMED_FREEZE,
        function::COLD_RESTART,
    ] {
        m.send(&request_of(code)).await;
        if !function::is_no_response(code) {
            let _ = m.app().await;
        }
    }
    // not commands: unsolicited reporting and the assignment of a class
    for code in [function::ENABLE_UNSOLICITED, function::ASSIGN_CLASS] {
        m.send(&request_of(code)).await;
        let _ = m.app().await;
    }
    until("nine requests", || core.answered() + core.refused() == 10).await;
    let v = r.status.snapshot();
    assert_eq!(v["requests"], serde_json::json!({"answered": 1, "refused": 9, "refused_commands": 7}));
    let by_function = v["refused_by_function"].as_array().unwrap();
    assert_eq!(by_function.len(), 9);
    assert!(by_function.iter().all(|f| f["count"] == 1));
    let direct = by_function.iter().find(|f| f["code"] == function::DIRECT_OPERATE_NR).unwrap();
    assert!(direct["name"].as_str().unwrap().to_lowercase().contains("direct"), "{direct}");
    let conn = &v["connections"]["listed"][0];
    assert_eq!((conn["refused"].clone(), conn["refused_commands"].clone()), (9.into(), 7.into()));
    r.stop().await;
}

#[tokio::test]
async fn events_are_counted_as_buffered_confirmed_and_overflowed_and_the_buffer_depth_is_per_connection() {
    let r = rig(|c| c.event_buffer_size = 3).await;
    let mut m = Master::connect(r.port).await;
    m.read(0, "3C 01 06").await;
    let core = r.status.core().clone();
    // five changes of a class 1 point into a buffer of three: two are dropped
    for n in 0..5 {
        r.set("Run", Value::Bool(n % 2 == 1));
    }
    until("the events", || r.status.counters.events_buffered.load(Ordering::Relaxed) == 5).await;
    let v = r.status.snapshot();
    assert_eq!(v["events"], serde_json::json!({"buffered": 5, "confirmed": 0, "overflowed": 2, "buffer_size": 3}));
    until("the depth", || r.status.snapshot()["connections"]["listed"][0]["event_buffer"] == 3).await;
    // the master takes the class 1 events and confirms them
    let resp = m.read(1, "3C 02 06").await;
    assert_eq!(resp.measurements.len(), 3);
    m.confirm(1).await;
    until("the confirm", || r.status.counters.events_confirmed.load(Ordering::Relaxed) == 3).await;
    let v = r.status.snapshot();
    assert_eq!(v["events"]["confirmed"], 3);
    assert_eq!(v["connections"]["listed"][0]["event_buffer"], 0);
    assert_eq!(v["confirms"], 1);
    drop(m);
    until("the connection to leave", || core.connections() == 0).await;
    r.stop().await;
}

#[tokio::test]
async fn a_connection_over_the_limit_is_turned_away_and_never_accepted() {
    let r = rig(|c| c.max_connections = 1).await;
    let mut first = Master::connect(r.port).await;
    assert_eq!(first.read(0, "3C 01 06").await.seq, 0);
    let mut second = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    assert!(closed(&mut second).await);
    let v = r.status.snapshot();
    assert_eq!((v["connections"]["current"].clone(), v["connections"]["turned_away"].clone()), (1.into(), 1.into()));
    assert_eq!(v["connections"]["total"], 1);
    r.stop().await;
}

#[tokio::test]
async fn a_server_that_cannot_bind_says_why_and_is_not_running() {
    let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = taken.local_addr().unwrap().port();
    let mut cfg = base_cfg();
    cfg.port = i64::from(port);
    let north = Dnp3North::new(cfg, &[device()]).unwrap();
    let status = north.status();
    let store = Arc::new(TagStore::with_options(64, None));
    let st = DeviceStatusReader::new(|_| None);
    let ctx = NorthContext::new("dnp3", store.reader(), st);
    let err = Box::new(north).run(ctx).await.unwrap_err().to_string();
    assert!(err.contains("cannot listen"), "{err}");
    let v = status.snapshot();
    assert_eq!(v["running"], false);
    assert!(v["last_error"].as_str().unwrap().contains(&format!("127.0.0.1:{port}")), "{v}");
    assert_eq!(v["points"]["mapped"], 5);
}

#[tokio::test]
async fn a_status_made_for_a_server_that_is_off_has_the_settings_and_zeros() {
    let mut cfg = base_cfg();
    cfg.enabled = false;
    cfg.port = 20001;
    let v = Dnp3Status::new(&cfg).snapshot();
    assert_eq!(
        (v["enabled"].clone(), v["running"].clone(), v["port"].clone()),
        (false.into(), false.into(), 20001.into())
    );
    assert_eq!(v["requests"], serde_json::json!({"answered": 0, "refused": 0, "refused_commands": 0}));
    assert_eq!(v["events"]["buffered"], 0);
    assert_eq!(v["refused_by_function"], serde_json::json!([]));
}
