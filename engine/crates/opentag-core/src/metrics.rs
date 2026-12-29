//! Prometheus metrics in the classic text exposition format (`text/plain; version=0.0.4`). Dashboards and alert rules
//! are written against the names, labels and buckets: renaming one breaks them.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::{Arc, LazyLock, Mutex, RwLock};

use crate::sync::{lock, rlock, wlock};
use prometheus::core::Collector;
use prometheus::{
    CounterVec, Encoder, GaugeVec, Histogram, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGauge,
    IntGaugeVec, Opts, TextEncoder,
};

/// The metrics by their names. `prometheus::Registry` gathers the samples of all of them before the first one is written, which for
/// 2,000 devices is 40,000 with their labels; this one has those of one name at a time.
#[derive(Default)]
pub struct Families(Mutex<BTreeMap<String, Arc<dyn Collector>>>);

impl Families {
    /// Take in a metric. `Err`: there is one of this name.
    pub fn register(&self, metric: Box<dyn Collector>) -> prometheus::Result<()> {
        let name = metric.desc().first().map(|d| d.fq_name.clone()).unwrap_or_default();
        let mut all = lock(&self.0);
        if all.contains_key(&name) {
            return Err(prometheus::Error::AlreadyReg);
        }
        all.insert(name, metric.into());
        Ok(())
    }

    /// The text of all of them, by name, and of each the samples by their labels. One without samples is left out.
    fn write(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let all: Vec<Arc<dyn Collector>> = lock(&self.0).values().cloned().collect();
        let mut out = out;
        for metric in all {
            for mut family in metric.collect() {
                if family.get_metric().is_empty() {
                    continue;
                }
                family.mut_metric().sort_by(|a, b| {
                    let (a, b) = (a.get_label().iter(), b.get_label().iter());
                    a.map(|label| label.value()).cmp(b.map(|label| label.value()))
                });
                TextEncoder::new().encode(&[family], &mut out).map_err(io::Error::other)?;
            }
        }
        Ok(())
    }
}

pub struct Metrics {
    pub registry: Families,
    /// result: ok | timeout | conn_error | bad_config | error
    pub poll_requests: IntCounterVec,
    pub poll_cycle: HistogramVec,
    pub poll_overrun: IntCounterVec,
    /// Block reads that ended `bad_comm` after all retries (system tag `_FailedReads`).
    pub poll_failed_reads: IntCounterVec,
    /// 0 = ok, 1 = offline, 2 = demoted
    pub device_state: IntGaugeVec,
    /// Values a driver delivered between scans and the worker wrote to the tag store (D-460).
    pub push_updates: IntCounterVec,
    /// Pushed values dropped because the device's push queue was full (older values of a tag go first).
    pub push_overflow: IntCounterVec,
    /// Changes to another address of a device with `hosts` (DEV-18). A device without them has no series.
    pub device_path_switches: IntCounterVec,
    /// Turns of a channel in its `serialization_group`, and the seconds it had the medium (D-768). Only grouped channels.
    pub serialization_turns: IntCounterVec,
    pub serialization_owned: CounterVec,
    /// Tags delivered by a live subscription right now (0 while the link is down or the device is polled).
    pub push_subscribed_tags: IntGaugeVec,
    /// Things a driver counts that are not a poll: `driver_events_total{driver, event}` (the SNMP trap listener: packets
    /// accepted, dropped by reason, informs acknowledged; D-500). Series appear when the first event is counted.
    pub driver_events: IntCounterVec,
    pub mqtt_published: IntCounter,
    /// Messages the MQTT drain has handed to the client and not yet had acknowledged, per agent (the window, at most
    /// `mqtt.max_inflight`). One series per link: `mqtt`, `streams-<connection>`.
    pub mqtt_inflight: IntGaugeVec,
    /// Seconds from handing a message to the client to its PUBACK (PUBCOMP for QoS 2), per agent.
    pub mqtt_ack_seconds: HistogramVec,
    /// Outbox rows that were in the window when a session ended: the next session sends them again, so this bounds the
    /// messages the broker may get twice, per agent.
    pub mqtt_resent: IntCounterVec,
    pub saf_queue: IntGauge,
    /// Threads that poll the devices (D-782), set once when the engine starts.
    pub engine_worker_threads: IntGauge,
    /// Threads of each of the three runtimes (D-789): `polls`, `engine` and `api`.
    pub engine_runtime_threads: IntGaugeVec,
    pub saf_dropped: IntCounter,
    /// Device loops restarted after a panic (03 section 3.4).
    pub driver_panics: IntCounterVec,
    /// Change batches a north agent skipped because it lagged behind the bus (ADR-0005).
    pub north_lagged: IntCounterVec,
    /// Per outbox (`agent`), set when `/metrics` is read (D-404).
    pub outbox: OutboxGauges,
    /// Messages an outbox dropped, whatever the cause (size cap, disk reserve, full memory queue).
    pub north_dropped: IntCounterVec,
    pub saf_dropped_disk: IntCounterVec,
    pub saf_dropped_memory: IntCounterVec,
    /// What each output stream has done since the last reload (RFC 0006), set when `/metrics` is read: labelled by
    /// `stream` and `counter` (`frames`, `messages`, `skipped`, `filtered`, `errors`, `queued`, `rate_limited`,
    /// `refused`, `paused_dropped`).
    pub stream_count: IntGaugeVec,
    /// The RFC 0006 §11.1 series, one per stream (`stream_*{stream}`), set when `/metrics` is read.
    pub stream: StreamGauges,
}

/// `stream_*{stream="…"}`: the same numbers as the `_System._Streams.<id>` system tags.
pub struct StreamGauges {
    pub published: IntGaugeVec,
    pub dropped: IntGaugeVec,
    pub skipped: IntGaugeVec,
    pub script_errors: IntGaugeVec,
    pub rejected: IntGaugeVec,
    pub outbox_messages: IntGaugeVec,
    pub outbox_bytes: IntGaugeVec,
    pub lag_seconds: GaugeVec,
    pub rate_per_second: GaugeVec,
    /// 1 for the stream's current state (`state` label), 0 elsewhere.
    pub state: IntGaugeVec,
}

impl StreamGauges {
    /// Forget every stream (before the streams that exist now are set again).
    pub fn reset(&self) {
        for gauge in [&self.published, &self.dropped, &self.skipped, &self.script_errors, &self.rejected] {
            gauge.reset();
        }
        for gauge in [&self.outbox_messages, &self.outbox_bytes, &self.state] {
            gauge.reset();
        }
        self.lag_seconds.reset();
        self.rate_per_second.reset();
    }
}

/// The gauges of one outbox (`north_backlog_*`, `saf_*`), labelled by agent.
pub struct OutboxGauges {
    pub messages: IntGaugeVec,
    pub bytes: IntGaugeVec,
    pub age_s: GaugeVec,
    pub capacity_bytes: IntGaugeVec,
    pub disk_free_bytes: IntGaugeVec,
    pub full: IntGaugeVec,
    pub available: IntGaugeVec,
    pub paused: IntGaugeVec,
    pub disk_low: IntGaugeVec,
}

impl OutboxGauges {
    /// Forget every agent (before the outboxes that exist now are set again).
    pub fn reset(&self) {
        self.messages.reset();
        self.bytes.reset();
        self.age_s.reset();
        self.capacity_bytes.reset();
        self.disk_free_bytes.reset();
        self.full.reset();
        self.available.reset();
        self.paused.reset();
        self.disk_low.reset();
    }
}

pub static METRICS: LazyLock<Metrics> = LazyLock::new(|| {
    let registry = Families::default();
    let poll_requests =
        IntCounterVec::new(Opts::new("poll_requests_total", "Wire requests to PLCs by result"), &["device", "result"])
            .expect("metric");
    let poll_cycle = HistogramVec::new(
        HistogramOpts::new("poll_cycle_seconds", "Duration of one rate-group cycle of a device")
            .buckets(vec![0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0]),
        &["device"],
    )
    .expect("metric");
    let poll_overrun = IntCounterVec::new(
        Opts::new("poll_overrun_total", "Cycles that took longer than their scan rate"),
        &["device"],
    )
    .expect("metric");
    let poll_failed_reads = IntCounterVec::new(
        Opts::new("poll_failed_reads_total", "Block reads that ended bad_comm after all retries"),
        &["device"],
    )
    .expect("metric");
    let device_state =
        IntGaugeVec::new(Opts::new("device_state", "Device state: 0 = ok, 1 = offline, 2 = demoted"), &["device"])
            .expect("metric");
    let push_updates = IntCounterVec::new(
        Opts::new(
            "push_updates_total",
            "Tag values a driver delivered between scans (subscriptions, unsolicited data) and the store took",
        ),
        &["device"],
    )
    .expect("metric");
    let push_overflow = IntCounterVec::new(
        Opts::new(
            "push_overflow_total",
            "Pushed tag values dropped because the device's push queue was full (older values of a tag first)",
        ),
        &["device"],
    )
    .expect("metric");
    let device_path_switches = IntCounterVec::new(
        Opts::new("device_path_switches_total", "Changes to the next address of a device with alternates (hosts)"),
        &["device"],
    )
    .expect("metric");
    let serialization_turns = IntCounterVec::new(
        Opts::new("serialization_turns_total", "Turns of a channel in its serialization_group"),
        &["channel"],
    )
    .expect("metric");
    let serialization_owned = CounterVec::new(
        Opts::new("serialization_owned_seconds_total", "Seconds a channel had the medium of its serialization_group"),
        &["channel"],
    )
    .expect("metric");
    let push_subscribed_tags = IntGaugeVec::new(
        Opts::new("push_subscribed_tags", "Tags delivered by a live subscription now (not polled)"),
        &["device"],
    )
    .expect("metric");
    let driver_events = IntCounterVec::new(
        Opts::new(
            "driver_events_total",
            "Events a driver counts on its own (unsolicited data accepted or dropped, by reason)",
        ),
        &["driver", "event"],
    )
    .expect("metric");
    let mqtt_published =
        IntCounter::new("mqtt_published_total", "Messages acknowledged by the broker").expect("metric");
    let mqtt_inflight = IntGaugeVec::new(
        Opts::new("mqtt_inflight", "MQTT messages sent and not yet acknowledged by the broker (the drain's window)"),
        &["agent"],
    )
    .expect("metric");
    let mqtt_ack_seconds = HistogramVec::new(
        HistogramOpts::new("mqtt_ack_seconds", "Seconds from sending an MQTT message to the broker's acknowledgement")
            .buckets(vec![0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0]),
        &["agent"],
    )
    .expect("metric");
    let mqtt_resent = IntCounterVec::new(
        Opts::new(
            "mqtt_resent_total",
            "Outbox rows in flight when an MQTT session ended: the next session sends them again",
        ),
        &["agent"],
    )
    .expect("metric");
    let engine_worker_threads =
        IntGauge::new("engine_worker_threads", "Threads that poll the devices").expect("metric");
    registry.register(Box::new(engine_worker_threads.clone())).expect("register");
    let engine_runtime_threads = IntGaugeVec::new(
        Opts::new("engine_runtime_threads", "Threads of each of the engine's async runtimes"),
        &["runtime"],
    )
    .expect("metric");
    registry.register(Box::new(engine_runtime_threads.clone())).expect("register");
    let saf_queue = IntGauge::new("saf_queue_messages", "Messages waiting in store-and-forward").expect("metric");
    let saf_dropped =
        IntCounter::new("saf_dropped_total", "Messages dropped from store-and-forward because of the size cap")
            .expect("metric");
    let driver_panics = IntCounterVec::new(
        Opts::new("driver_panics_total", "Device loops restarted after an internal error (panic)"),
        &["device"],
    )
    .expect("metric");
    let north_lagged = IntCounterVec::new(
        Opts::new(
            "north_lagged_total",
            "Change batches a north agent skipped because it fell behind (resynced from the store)",
        ),
        &["agent"],
    )
    .expect("metric");
    let gauge = |name: &str, help: &str| IntGaugeVec::new(Opts::new(name, help), &["agent"]).expect("metric");
    let counter = |name: &str, help: &str| IntCounterVec::new(Opts::new(name, help), &["agent"]).expect("metric");
    let outbox = OutboxGauges {
        messages: gauge("north_backlog_messages", "Messages waiting in an agent's outbox"),
        bytes: gauge("north_backlog_bytes", "Topic and payload bytes waiting in an agent's outbox"),
        age_s: GaugeVec::new(
            Opts::new("north_backlog_age_seconds", "Age of the oldest message in an agent's outbox"),
            &["agent"],
        )
        .expect("metric"),
        capacity_bytes: gauge(
            "north_backlog_capacity_bytes",
            "Bytes an agent's outbox may still take (max_bytes minus bytes)",
        ),
        disk_free_bytes: gauge("saf_disk_free_bytes", "Free space of the disk an agent's outbox is on"),
        full: gauge("saf_full", "1 when an agent's outbox is at its size cap"),
        available: gauge("saf_available", "0 while an agent's outbox file cannot be used (degraded mode)"),
        paused: gauge("saf_paused", "1 while forwarding from an agent's outbox is paused"),
        disk_low: gauge("saf_disk_low", "1 while an agent's outbox disk is below the free-space reserve"),
    };
    let north_dropped = counter("north_dropped_total", "Messages an agent's outbox dropped, whatever the cause");
    let saf_dropped_disk =
        counter("saf_dropped_disk_total", "Messages dropped because the outbox disk was below its reserve");
    let saf_dropped_memory = counter(
        "saf_dropped_memory_total",
        "Messages dropped from the memory queue while the outbox file was unavailable",
    );
    for g in [
        &outbox.messages,
        &outbox.bytes,
        &outbox.capacity_bytes,
        &outbox.disk_free_bytes,
        &outbox.full,
        &outbox.available,
        &outbox.paused,
        &outbox.disk_low,
    ] {
        registry.register(Box::new(g.clone())).expect("register");
    }
    registry.register(Box::new(outbox.age_s.clone())).expect("register");
    for c in [&north_dropped, &saf_dropped_disk, &saf_dropped_memory] {
        registry.register(Box::new(c.clone())).expect("register");
    }
    let stream_count = IntGaugeVec::new(
        Opts::new("stream_count", "What an output stream has done since the last reload, by counter"),
        &["stream", "counter"],
    )
    .expect("metric");
    registry.register(Box::new(stream_count.clone())).expect("register");
    let sg = |name: &str, help: &str| IntGaugeVec::new(Opts::new(name, help), &["stream"]).expect("metric");
    let fg = |name: &str, help: &str| GaugeVec::new(Opts::new(name, help), &["stream"]).expect("metric");
    let stream = StreamGauges {
        published: sg("stream_published", "Messages the stream put into its outbox since the last reload"),
        dropped: sg("stream_dropped", "Messages the stream dropped (outbox full, refused, rate limit)"),
        skipped: sg("stream_skipped", "Frames the shape turned into nothing"),
        script_errors: sg("stream_script_errors", "Frames the shape could not render"),
        rejected: sg("stream_rejected", "Messages rejected for good by the sink (dead letters)"),
        outbox_messages: sg("stream_outbox_messages", "Messages waiting in the stream's connection outbox"),
        outbox_bytes: sg("stream_outbox_bytes", "Bytes waiting in the stream's connection outbox"),
        lag_seconds: fg("stream_lag_seconds", "Seconds the oldest unsent message has waited (0 when drained)"),
        rate_per_second: fg("stream_rate_per_second", "Messages a second over the last minute"),
        state: IntGaugeVec::new(Opts::new("stream_state", "1 for the stream's current state"), &["stream", "state"])
            .expect("metric"),
    };
    for g in [
        &stream.published,
        &stream.dropped,
        &stream.skipped,
        &stream.script_errors,
        &stream.rejected,
        &stream.outbox_messages,
        &stream.outbox_bytes,
        &stream.state,
    ] {
        registry.register(Box::new(g.clone())).expect("register");
    }
    registry.register(Box::new(stream.lag_seconds.clone())).expect("register");
    registry.register(Box::new(stream.rate_per_second.clone())).expect("register");
    registry.register(Box::new(driver_panics.clone())).expect("register");
    registry.register(Box::new(north_lagged.clone())).expect("register");
    registry.register(Box::new(poll_requests.clone())).expect("register");
    registry.register(Box::new(poll_cycle.clone())).expect("register");
    registry.register(Box::new(poll_overrun.clone())).expect("register");
    registry.register(Box::new(poll_failed_reads.clone())).expect("register");
    registry.register(Box::new(device_state.clone())).expect("register");
    registry.register(Box::new(push_updates.clone())).expect("register");
    registry.register(Box::new(push_overflow.clone())).expect("register");
    registry.register(Box::new(device_path_switches.clone())).expect("register");
    registry.register(Box::new(serialization_turns.clone())).expect("register");
    registry.register(Box::new(serialization_owned.clone())).expect("register");
    registry.register(Box::new(push_subscribed_tags.clone())).expect("register");
    registry.register(Box::new(driver_events.clone())).expect("register");
    registry.register(Box::new(mqtt_published.clone())).expect("register");
    registry.register(Box::new(mqtt_inflight.clone())).expect("register");
    registry.register(Box::new(mqtt_ack_seconds.clone())).expect("register");
    registry.register(Box::new(mqtt_resent.clone())).expect("register");
    registry.register(Box::new(saf_queue.clone())).expect("register");
    registry.register(Box::new(saf_dropped.clone())).expect("register");
    Metrics {
        registry,
        poll_requests,
        poll_cycle,
        poll_overrun,
        poll_failed_reads,
        device_state,
        push_updates,
        push_overflow,
        device_path_switches,
        serialization_turns,
        serialization_owned,
        push_subscribed_tags,
        driver_events,
        mqtt_published,
        mqtt_inflight,
        mqtt_ack_seconds,
        mqtt_resent,
        saf_queue,
        engine_worker_threads,
        engine_runtime_threads,
        saf_dropped,
        driver_panics,
        north_lagged,
        outbox,
        north_dropped,
        saf_dropped_disk,
        saf_dropped_memory,
        stream_count,
        stream,
    }
});

/// The per-device counters behind `/metrics` and the system tags (spec section 8.3, D-095).
///
/// Each field is the device's own series of the Prometheus counter, resolved once: the series
/// is itself an atomic, so a system-tag recompute reads `get()` on a handful of atomics and
/// never gathers or walks the registry. Counters live as long as the process (a reload keeps
/// them), like `/metrics`.
pub struct DeviceCounts {
    pub ok: IntCounter,
    pub timeout: IntCounter,
    pub conn_error: IntCounter,
    pub bad_config: IntCounter,
    pub error: IntCounter,
    pub failed_reads: IntCounter,
    pub overruns: IntCounter,
    /// `push_updates_total{device}` and `push_overflow_total{device}`. They are made on the device's first
    /// pushed value, so a device that is only polled adds no series to `/metrics`.
    push: std::sync::OnceLock<(IntCounter, IntCounter)>,
    device: String,
}

impl DeviceCounts {
    /// The device's push counters: (values written, values dropped).
    pub fn push(&self) -> &(IntCounter, IntCounter) {
        self.push.get_or_init(|| {
            (
                METRICS.push_updates.with_label_values(&[&self.device]),
                METRICS.push_overflow.with_label_values(&[&self.device]),
            )
        })
    }

    fn new(device: &str) -> Self {
        let req = |result: &str| METRICS.poll_requests.with_label_values(&[device, result]);
        Self {
            push: std::sync::OnceLock::new(),
            device: device.to_string(),
            ok: req("ok"),
            timeout: req("timeout"),
            conn_error: req("conn_error"),
            bad_config: req("bad_config"),
            error: req("error"),
            failed_reads: METRICS.poll_failed_reads.with_label_values(&[device]),
            overruns: METRICS.poll_overrun.with_label_values(&[device]),
        }
    }

    /// One wire request with `result` (ok | timeout | conn_error | bad_config | error).
    pub fn request(&self, result: &str) {
        match result {
            "ok" => &self.ok,
            "timeout" => &self.timeout,
            "conn_error" => &self.conn_error,
            "bad_config" => &self.bad_config,
            _ => &self.error,
        }
        .inc();
    }

    /// The current totals, in the shape the system-tag state takes (bytes are not counted yet, #130).
    pub fn snapshot(&self) -> crate::system_tags::Counters {
        crate::system_tags::Counters {
            ok: self.ok.get(),
            timeout: self.timeout.get(),
            conn_error: self.conn_error.get(),
            bad_config: self.bad_config.get(),
            error: self.error.get(),
            failed_reads: self.failed_reads.get(),
            overruns: self.overruns.get(),
            rx_bytes: 0,
            tx_bytes: 0,
        }
    }
}

static COUNTS: LazyLock<RwLock<HashMap<String, Arc<DeviceCounts>>>> = LazyLock::new(Default::default);

/// The counters of one device (`Plant A/PLC1`), created on first use.
pub fn device_counts(device: &str) -> Arc<DeviceCounts> {
    if let Some(c) = rlock(&COUNTS).get(device) {
        return c.clone();
    }
    let mut map = wlock(&COUNTS);
    map.entry(device.to_string()).or_insert_with(|| Arc::new(DeviceCounts::new(device))).clone()
}

pub fn observe_cycle(device: &str, seconds: f64) {
    let h: Histogram = METRICS.poll_cycle.with_label_values(&[device]);
    h.observe(seconds);
}

/// Text exposition of every metric.
pub fn write(out: &mut dyn io::Write) -> io::Result<()> {
    METRICS.registry.write(out)
}

/// [`write`] as one text.
pub fn render() -> String {
    let mut text = Vec::new();
    write(&mut text).expect("text encoding cannot fail");
    String::from_utf8(text).expect("prometheus text is UTF-8")
}

#[cfg(test)]
mod tests {
    use prometheus::{
        Encoder, GaugeVec, HistogramOpts, HistogramVec, IntCounterVec, IntGauge, Opts, Registry, TextEncoder,
    };

    /// The text is what `prometheus` itself makes of the same metrics.
    #[test]
    fn the_metrics_are_written_as_a_registry_gathers_them() {
        let (ours, theirs) = (super::Families::default(), Registry::new());
        let counts = IntCounterVec::new(Opts::new("b_total", "Some\nhelp"), &["device", "result"]).unwrap();
        let empty = GaugeVec::new(Opts::new("empty", "It has no samples"), &["device"]).unwrap();
        let one = IntGauge::new("c", "One").unwrap();
        let times =
            HistogramVec::new(HistogramOpts::new("a_seconds", "Times").buckets(vec![0.1, 1.0]), &["device"]).unwrap();
        for device in ["P/2", "P/10", "\"q\"", "P/1", "é\n"] {
            for result in ["ok", "error", ""] {
                counts.with_label_values(&[device, result]).inc_by(device.len() as u64);
            }
            times.with_label_values(&[device]).observe(0.5);
        }
        one.set(-3);
        for registry in [&ours as &dyn Takes, &theirs] {
            registry.take(Box::new(one.clone()));
            registry.take(Box::new(times.clone()));
            registry.take(Box::new(empty.clone()));
            registry.take(Box::new(counts.clone()));
        }
        assert!(ours.register(Box::new(one)).is_err(), "it is there");
        let mut expected = Vec::new();
        TextEncoder::new().encode(&theirs.gather(), &mut expected).unwrap();
        let mut text = Vec::new();
        ours.write(&mut text).unwrap();
        assert_eq!(String::from_utf8(text).unwrap(), String::from_utf8(expected).unwrap());
    }

    trait Takes {
        fn take(&self, metric: Box<dyn super::Collector>);
    }
    impl Takes for super::Families {
        fn take(&self, metric: Box<dyn super::Collector>) {
            self.register(metric).unwrap();
        }
    }
    impl Takes for Registry {
        fn take(&self, metric: Box<dyn super::Collector>) {
            self.register(metric).unwrap();
        }
    }

    #[test]
    fn device_counts_are_the_metric_series() {
        let c = super::device_counts("S/Counted");
        c.request("ok");
        c.request("ok");
        c.request("timeout");
        c.request("weird");
        c.failed_reads.inc();
        let snap = c.snapshot();
        assert_eq!((snap.ok, snap.timeout, snap.error, snap.failed_reads), (2, 1, 1, 1));
        assert_eq!(super::METRICS.poll_requests.with_label_values(&["S/Counted", "ok"]).get(), 2);
        assert!(std::sync::Arc::ptr_eq(&c, &super::device_counts("S/Counted")));
        assert!(super::render().contains("poll_failed_reads_total{device=\"S/Counted\"} 1"));
    }

    #[test]
    fn names_match_python() {
        super::METRICS.poll_requests.with_label_values(&["S/D", "ok"]).inc();
        super::METRICS.mqtt_published.inc();
        super::METRICS.mqtt_inflight.with_label_values(&["mqtt"]).set(3);
        super::METRICS.mqtt_ack_seconds.with_label_values(&["mqtt"]).observe(0.004);
        super::METRICS.mqtt_resent.with_label_values(&["mqtt"]).inc_by(0);
        super::METRICS.driver_panics.with_label_values(&["S/D"]).inc();
        super::METRICS.north_lagged.with_label_values(&["mqtt"]).inc_by(0);
        let text = super::render();
        for name in [
            "poll_requests_total",
            "driver_panics_total",
            "north_lagged_total",
            "mqtt_published_total",
            "mqtt_inflight{agent=\"mqtt\"}",
            "mqtt_ack_seconds_bucket{agent=\"mqtt\"",
            "mqtt_resent_total{agent=\"mqtt\"}",
            "saf_queue_messages",
            "saf_dropped_total",
        ] {
            assert!(text.contains(name), "{name} missing in\n{text}");
        }
    }
}
