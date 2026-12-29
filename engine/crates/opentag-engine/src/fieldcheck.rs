//! `opentag-engine field-check "<channel>/<device>"`: the first check of a driver against a real device, as a fixed
//! sequence of steps with a verdict each, and a report that can be posted in public (docs/commissioning/field-check.md,
//! D-450 to D-454).
//!
//! It is built from what `check`, `identity`, `read` and `browse` already use: the config loader, `plan_device`, the
//! driver factory, and a `ChannelWorker`'s `read_once` and `browse`. Values therefore come through the engine's own
//! read path (retries, scaling, quality), not through a second implementation of it.
//!
//! Read-only: this module calls `Driver::connect`, `identity` and `close`, and the worker's `read_once` and `browse`.
//! It never asks a driver for its write capability and never calls the worker's write method; a test on this
//! directory's source and a counting proxy on the wire both check it.

mod expect;
mod redact;
mod report;
mod stats;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _};
use indexmap::IndexMap;
use serde_json::{json, Map, Value as Json};

use opentag_core::config::{driver_info, read_config, Channel, Device, Tag};
use opentag_core::driver::{BrowseKind, BrowseRequest, DriverFactory};
use opentag_core::registry::{plan_device, DevicePlan};
use opentag_core::secrets;
use opentag_core::store::TagStore;
use opentag_core::time::{Digits, Timestamp};
use opentag_core::value::Quality;
use opentag_core::worker::{safety_timeout_s, BrowseError, ChannelWorker, WorkerOptions};

use expect::{compare, hints, modbus_neighbours, parse_expect_file, Cmp, Expectation};
use redact::Redactor;
use stats::{round1, TagState, Tally, Timing};

pub use report::render_markdown;

/// The steps, in the order they run and are reported.
pub const STEPS: [&str; 7] = ["config", "connect", "identity", "read", "expect", "reconnect", "browse"];
/// `--cycles` accepts 1 to this many.
pub const MAX_CYCLES: u32 = 100_000;
/// Without `--interval-ms` the cycles are paced at the device's fastest scan rate, at most this far apart.
const MAX_DEFAULT_INTERVAL_MS: u64 = 1000;
/// The read step stops when this many cycles in a row had no good tag: the device is gone.
const DEAD_CYCLES: u32 = 3;
/// Names listed in a step's details before "... and N more".
const LISTED: usize = 20;
/// Nodes asked for by the browse probe.
const BROWSE_PROBE_LIMIT: usize = 200;

pub struct Options {
    pub config_dir: PathBuf,
    pub device_id: String,
    pub expect: Option<PathBuf>,
    /// The text of an expected-values file, for a caller that has no file (the web UI); used when `expect` is `None`.
    pub expect_text: Option<String>,
    pub cycles: u32,
    pub interval_ms: Option<u64>,
    /// Off with `--no-redact`.
    pub redact: bool,
    pub redact_names: bool,
}

pub struct Outcome {
    /// The whole report (redacted unless `--no-redact`); `render_markdown` writes it for people.
    pub report: Json,
    /// At least one step failed: the process exits 1.
    pub failed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Pass,
    Warning,
    Fail,
    Skipped,
}

impl Verdict {
    fn as_str(self) -> &'static str {
        match self {
            Verdict::Pass => "pass",
            Verdict::Warning => "warning",
            Verdict::Fail => "fail",
            Verdict::Skipped => "skipped",
        }
    }
}

/// The steps so far; each one is printed when it is added.
struct Steps<'a> {
    say: &'a mut (dyn FnMut(String) + Send),
    done: Vec<Json>,
}

impl Steps<'_> {
    fn add(&mut self, id: &str, verdict: Verdict, summary: String, details: Vec<String>, data: Json) {
        let step =
            json!({"step": id, "verdict": verdict.as_str(), "summary": summary, "details": details, "data": data});
        for line in report::step_lines(&step) {
            (self.say)(line);
        }
        self.done.push(step);
    }

    fn skip(&mut self, id: &str, reason: &str) {
        self.add(id, Verdict::Skipped, reason.to_string(), Vec::new(), json!({}));
    }

    /// Every step that has not run is skipped for `reason`.
    fn skip_rest(&mut self, reason: &str) {
        for id in STEPS {
            if !self.done.iter().any(|s| s["step"] == id) {
                self.skip(id, reason);
            }
        }
    }

    fn failed(&self) -> Vec<&str> {
        self.done.iter().filter(|s| s["verdict"] == "fail").filter_map(|s| s["step"].as_str()).collect()
    }
}

/// One enabled tag of the device through the run.
struct Track {
    name: String,
    address: String,
    dtype: &'static str,
    rate_ms: i64,
    scaled: bool,
    /// The reason the driver's plan rejected the tag.
    rejected: Option<String>,
    tally: Tally,
    /// The row of the expected-values file for this tag, and how its reads compared.
    expected: Option<Compared>,
}

#[derive(Default)]
struct Compared {
    row: usize,
    compared: u32,
    matched: u32,
    last_match: Option<Json>,
    /// The first value that did not match, and why it could not be compared when that is the reason.
    first_miss: Option<(Json, Option<String>)>,
}

impl Compared {
    fn take(&mut self, value: &Json, exp: &Expectation) {
        self.compared += 1;
        match compare(value, &exp.expected, exp.tolerance.as_ref()) {
            Cmp::Match => {
                self.matched += 1;
                self.last_match = Some(value.clone());
            }
            Cmp::Mismatch if self.first_miss.is_none() => self.first_miss = Some((value.clone(), None)),
            Cmp::Incomparable(why) if self.first_miss.is_none() => self.first_miss = Some((value.clone(), Some(why))),
            _ => {}
        }
    }
}

fn ms_since(t0: Instant) -> f64 {
    t0.elapsed().as_secs_f64() * 1000.0
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `first` items and "... and N more".
fn listed(mut lines: Vec<String>) -> Vec<String> {
    if lines.len() > LISTED {
        let more = lines.len() - LISTED;
        lines.truncate(LISTED);
        lines.push(format!("... and {more} more (the JSON report lists every tag)"));
    }
    lines
}

fn engine_json(config_revision: Option<String>) -> Json {
    let info = crate::support::support_info(config_revision);
    let drivers: Vec<&str> =
        info["drivers"].as_array().into_iter().flatten().filter_map(|d| d["name"].as_str()).collect();
    json!({
        "version": info["version"], "engine": info["engine"], "os": info["os"], "arch": info["arch"],
        "rust": info["toolchain"]["rust"], "drivers": drivers, "writes_built": info["writes_built"],
        "config_revision": info["config_revision"],
    })
}

/// A worker for this one device, as `read` and `browse` build it: nothing is polled, `read_once` and `browse` open
/// the connection, `stop` closes it.
fn device_worker(
    channel: &Channel,
    device: &Device,
    plan: &Arc<DevicePlan>,
    factory: &DriverFactory,
) -> Arc<ChannelWorker> {
    let single = Channel { devices: vec![device.clone()], ..channel.clone() };
    let plans: IndexMap<String, Arc<DevicePlan>> = [(device.id.clone(), plan.clone())].into_iter().collect();
    ChannelWorker::new(&single, &plans, Arc::new(TagStore::new()), factory.clone(), WorkerOptions::default())
}

fn redaction_json(r: &Redactor) -> Json {
    let mut replaced = vec![
        "the device's host name or address, wherever it appears",
        "IP and MAC addresses in any message",
        "serial numbers, addresses and site-given names in the device identity",
        "params that hold a credential or name an environment variable, and params that look like an address, a URL or a path",
        "the value of every environment variable a param names, wherever it appears",
        "the path of the config directory",
    ];
    let mut kept = vec![
        "tag addresses and data types",
        "port, unit and slot numbers and every other numeric or one-word param",
        "vendor, model and firmware",
        "the values read for the tags in the expected-values file",
    ];
    if r.names_redacted() {
        replaced.push("channel, device and tag names (--redact-names)");
    } else {
        kept.insert(0, "channel, device and tag names (--redact-names replaces them)");
    }
    if r.enabled() {
        json!({"enabled": true, "names": r.names_redacted(), "replaced": replaced, "kept": kept})
    } else {
        json!({"enabled": false, "names": false, "replaced": [], "kept": ["everything: --no-redact was given"]})
    }
}

fn device_json(device: &Device, r: &mut Redactor) -> Json {
    let params = r.params(&device.params, &secrets::value);
    json!({
        "id": r.name(&device.id), "channel": r.name(&device.channel), "name": r.name(&device.name),
        "driver": device.driver, "host": r.host(&device.host), "port": device.port, "enabled": device.enabled,
        "scan_ms": device.scan_ms, "min_scan_ms": device.min_scan_ms, "timeout_ms": device.timeout_ms,
        "retries": device.retries, "params": params, "tags": device.tags.len(),
        "tags_enabled": device.tags.iter().filter(|t| t.enabled).count(),
    })
}

/// A short line from the identity: the make, model and firmware fields the drivers use, in that order.
fn identity_summary(identity: &Map<String, Json>) -> String {
    const KEYS: [&str; 11] = [
        "vendor",
        "model",
        "product_name",
        "module_type_name",
        "cpu_type",
        "processor_type",
        "order_code",
        "firmware",
        "version",
        "revision",
        "snmp_version",
    ];
    let parts: Vec<String> = KEYS
        .iter()
        .filter_map(|k| identity.get(*k).map(|v| (k, v)))
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| format!("{k} {}", v.as_str().map_or_else(|| v.to_string(), str::to_string)))
        .collect();
    if parts.is_empty() {
        plural(identity.len(), "field", "fields")
    } else {
        parts.join(", ")
    }
}

/// The tags to read at the neighbours of the mismatching Modbus tags (one reference below and above each), to tell
/// an address that is off by one from a wrong value. `(tag, row, which, address)` per probe.
fn modbus_probes(device: &Device, tracks: &[Track], rows: &[Json]) -> Vec<(Tag, usize, &'static str, String)> {
    let mut out = Vec::new();
    if !driver_info(&device.driver).is_some_and(|d| d.modicon_addresses) {
        return out;
    }
    for t in tracks {
        let Some(c) = t.expected.as_ref() else { continue };
        if rows[c.row]["result"] != "mismatch" || t.scaled {
            continue;
        }
        let Some(tag) = device.tags.iter().find(|x| x.name == t.name) else { continue };
        let (below, above) = modbus_neighbours(&t.address);
        for (which, address) in [("below", below), ("above", above)] {
            let Some(address) = address else { continue };
            let name = format!("__fieldcheck_{}_{which}", c.row);
            let probe =
                Tag { name, address: address.clone(), scan_ms: None, scale: None, description: None, ..tag.clone() };
            out.push((probe, c.row, which, address));
        }
    }
    out
}

/// Run the field check. `say` gets the progress lines (the header, then each step as it finishes, then the result).
/// `Err` is a check that could not start: an expected-values file that cannot be read or is not valid.
pub async fn run(
    opts: &Options,
    factory: &DriverFactory,
    say: &mut (dyn FnMut(String) + Send),
) -> anyhow::Result<Outcome> {
    if !(1..=MAX_CYCLES).contains(&opts.cycles) {
        bail!("--cycles must be 1 to {MAX_CYCLES}");
    }
    let expectations: Vec<Expectation> = match &opts.expect {
        None => match &opts.expect_text {
            None => Vec::new(),
            Some(text) => parse_expect_file(text).map_err(|e| anyhow!("expected values: {e}"))?,
        },
        Some(path) => {
            let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
            parse_expect_file(&text).map_err(|e| anyhow!("{}: {e}", path.display()))?
        }
    };
    let mut r = Redactor::new(opts.redact);
    r.add_config_dir(&opts.config_dir.display().to_string());
    if let Ok(abs) = std::fs::canonicalize(&opts.config_dir) {
        r.add_config_dir(&abs.display().to_string());
    }
    let generated_at = Timestamp::now().rfc3339(Digits::Secs);
    let options =
        json!({"cycles": opts.cycles, "interval_ms": opts.interval_ms, "expected_values": expectations.len()});
    let mut steps = Steps { say, done: Vec::new() };
    let finish = |steps: Steps<'_>, r: &Redactor, engine: Json, device: Json, parts: Json| -> Outcome {
        let failed: Vec<String> = steps.failed().iter().map(|s| s.to_string()).collect();
        let warned = steps.done.iter().any(|s| s["verdict"] == "warning");
        let result = if !failed.is_empty() {
            "fail"
        } else if warned {
            "warning"
        } else {
            "pass"
        };
        (steps.say)(report::result_line(result, &failed));
        let report = json!({
            "report": "opentag-field-check", "format": 1, "generated_at": generated_at, "result": result,
            "failed_steps": failed, "redaction": redaction_json(r), "engine": engine, "device": device,
            "identity": parts["identity"], "options": options, "steps": steps.done, "timing": parts["timing"],
            "expected": parts.get("expected").cloned().unwrap_or_else(|| json!([])),
            "tags": parts.get("tags").cloned().unwrap_or_else(|| json!([])),
        });
        Outcome { failed: result == "fail", report }
    };

    // --- config: does it load, is the device there, what does the driver plan --------------------------------
    let (revision, loaded) = match read_config(&opts.config_dir).await {
        Ok(read) => read,
        Err(e) => {
            let shown = if opts.redact_names { "(not loaded)".to_string() } else { opts.device_id.clone() };
            (steps.say)(report::header_line(&shown, None, &engine_json(None), &r));
            steps.add("config", Verdict::Fail, r.foreign(&format!("{e}")), Vec::new(), json!({}));
            steps.skip_rest("the configuration did not load");
            return Ok(finish(steps, &r, engine_json(None), Json::Null, json!({})));
        }
    };
    let engine = engine_json(Some(revision));
    let found = loaded
        .channels
        .iter()
        .find_map(|c| c.devices.iter().find(|d| d.id == opts.device_id).map(|d| (c.clone(), d.clone())));
    let Some((channel, device)) = found else {
        let shown = if opts.redact_names { "(unknown device)".to_string() } else { opts.device_id.clone() };
        (steps.say)(report::header_line(&shown, None, &engine, &r));
        let summary = format!("no device {shown:?} in the configuration (ids look like \"<channel>/<device>\")");
        steps.add("config", Verdict::Fail, summary, Vec::new(), json!({}));
        steps.skip_rest("the device is not in the configuration");
        return Ok(finish(steps, &r, engine, Json::Null, json!({})));
    };
    device.paths().iter().for_each(|p| r.add_host(&p.host));
    if opts.redact_names {
        r.add_name(&device.id, "channel-1/device-1");
        r.add_name(&device.channel, "channel-1");
        r.add_name(&device.name, "device-1");
        for (i, tag) in device.tags.iter().enumerate() {
            r.add_name(&tag.name, &format!("tag-{:04}", i + 1));
        }
    }
    let device_block = device_json(&device, &mut r);
    (steps.say)(report::header_line(&r.name(&device.id), Some(&device.driver), &engine, &r));

    let rtt = loaded.poller.check.est_rtt_ms;
    let plan = plan_device(&device, factory);
    if let Some(e) = &plan.error {
        steps.add("config", Verdict::Fail, format!("no read plan: {}", r.foreign(e)), Vec::new(), json!({}));
        steps.skip_rest("the device has no read plan");
        return Ok(finish(steps, &r, engine, device_block, json!({})));
    }
    let plan = Arc::new(plan);
    let invalid = plan.invalid();
    let mut tracks: Vec<Track> = device
        .tags
        .iter()
        .filter(|t| t.enabled)
        .map(|t| Track {
            name: t.name.clone(),
            address: t.address.clone(),
            dtype: t.dtype.as_str(),
            rate_ms: device.effective_rate_ms(t),
            scaled: t.scale.is_some(),
            rejected: invalid.get(&t.name).cloned(),
            tally: Tally::default(),
            expected: expectations
                .iter()
                .position(|e| e.tag == t.name)
                .map(|row| Compared { row, ..Default::default() }),
        })
        .collect();
    let planned = tracks.iter().filter(|t| t.rejected.is_none()).count();
    let wire_requests = plan.wire_requests();
    let est_cycle_ms = plan.est_cycle_ms(rtt);
    let est_load = plan.est_load(rtt);
    let rates: Vec<i64> = plan.groups.iter().map(|g| g.rate_ms).collect();
    let fastest_ms = rates.first().copied().unwrap_or(device.scan_ms.max(device.min_scan_ms));
    {
        let mut verdict = Verdict::Pass;
        let mut details: Vec<String> = Vec::new();
        let mut summary = format!(
            "{} in {}, {} per pass; check estimates {} ms per pass at {} ms per request (load {})",
            plural(planned, "tag", "tags"),
            plural(plan.blocks(), "block", "blocks"),
            plural(wire_requests, "wire request", "wire requests"),
            round1(est_cycle_ms),
            round1(rtt),
            opentag_core::pyfmt::py_percent0(est_load)
        );
        if !invalid.is_empty() {
            verdict = Verdict::Warning;
            summary += &format!("; {} rejected by the driver (bad_config)", plural(invalid.len(), "tag", "tags"));
            details.extend(listed(
                tracks
                    .iter()
                    .filter_map(|t| t.rejected.as_ref().map(|why| (t, why)))
                    .map(|(t, why)| {
                        format!(
                            "bad_config {} ({}, {}): {}",
                            r.name(&t.name),
                            t.address,
                            t.dtype,
                            r.foreign_keep_numbers(why)
                        )
                    })
                    .collect(),
            ));
        }
        if planned == 0 {
            verdict = Verdict::Warning;
            details.push("the device has no tag the driver can read: add one or two tags whose value you know".into());
        }
        if est_load > 1.0 {
            verdict = Verdict::Warning;
            details.push(
                "the estimated load is above 100 %: at the assumed round trip the configured rates cannot be met"
                    .into(),
            );
        }
        if !device.enabled || !channel.enabled {
            details.push(
                "the device (or its channel) is disabled in the configuration; field-check reads it all the same"
                    .into(),
            );
        }
        let disabled = device.tags.len() - tracks.len();
        if disabled > 0 {
            details.push(format!("{} disabled and not read", plural(disabled, "tag is", "tags are")));
        }
        // counted, not quoted: a warning of the loader can name other devices of the site
        let config_warnings = loaded.warnings.len();
        if config_warnings > 0 {
            details.push(format!(
                "the configuration loads with {}; `opentag-engine check` prints them",
                plural(config_warnings, "warning", "warnings")
            ));
        }
        let blocks: Vec<Json> = plan
            .groups
            .iter()
            .flat_map(|g| {
                g.plan.blocks.iter().map(|b| {
                    json!({"rate_ms": g.rate_ms, "describe": r.foreign_keep_numbers(&b.describe()),
                           "tags": b.tags().len(), "wire_requests": b.wire_requests()})
                })
            })
            .collect();
        let data = json!({
            "tags": planned, "bad_config": invalid.len(), "disabled_tags": disabled, "blocks": plan.blocks(),
            "wire_requests": wire_requests, "rates_ms": rates, "est_rtt_ms": rtt,
            "est_cycle_ms": round1(est_cycle_ms), "est_load": (est_load * 10_000.0).round() / 10_000.0,
            "block_plan": blocks, "config_warnings": config_warnings,
        });
        steps.add("config", verdict, summary, details, data);
    }

    // --- connect and identity: one driver, one attempt, as `opentag-engine identity` does ----------------------
    let safety = Duration::from_secs_f64(safety_timeout_s(device.timeout_ms));
    let mut identity_block = Json::Null;
    {
        let mut driver = match factory(&device) {
            Ok(d) => d,
            Err(e) => {
                steps.add(
                    "connect",
                    Verdict::Fail,
                    format!("cannot create the driver: {}", r.foreign(&e)),
                    Vec::new(),
                    json!({}),
                );
                steps.skip_rest("the connect step failed");
                return Ok(finish(steps, &r, engine, device_block, json!({"tags": tags_json(&tracks, &r)})));
            }
        };
        let budget = driver.connect_timeout().unwrap_or(safety);
        let t0 = Instant::now();
        let outcome = tokio::time::timeout(budget, driver.connect()).await;
        let connect_ms = round1(ms_since(t0));
        let error = match outcome {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(r.foreign(&e.describe())),
            Err(_) => Some(format!("no answer within {:.1} s", budget.as_secs_f64())),
        };
        if let Some(error) = error {
            let _ = tokio::time::timeout(safety, driver.close()).await;
            let details = vec![
                format!("after {connect_ms} ms"),
                "check the address and the port, a firewall in between, how many connections the device allows, and `timeout_ms`; the driver's checklist in docs/commissioning/field-check.md names what else can refuse a connection".into(),
            ];
            steps.add(
                "connect",
                Verdict::Fail,
                error.clone(),
                details,
                json!({"connect_ms": connect_ms, "error": error}),
            );
            steps.skip_rest("the connect step failed");
            return Ok(finish(steps, &r, engine, device_block, json!({"tags": tags_json(&tracks, &r)})));
        }
        steps.add(
            "connect",
            Verdict::Pass,
            format!("connected in {connect_ms} ms"),
            Vec::new(),
            json!({"connect_ms": connect_ms}),
        );

        let t0 = Instant::now();
        let identity = tokio::time::timeout(safety, driver.identity()).await;
        let identity_ms = round1(ms_since(t0));
        let _ = tokio::time::timeout(safety, driver.close()).await;
        match identity {
            Err(_) => steps.add(
                "identity",
                Verdict::Warning,
                format!("the identity request did not finish within {:.1} s", safety.as_secs_f64()),
                Vec::new(),
                json!({"identity_ms": identity_ms}),
            ),
            Ok(map) if map.is_empty() => steps.skip(
                "identity",
                "the driver reported no identity (the protocol has none, or the device did not answer the request)",
            ),
            Ok(map) => {
                let shown = r.identity(&map);
                steps.add(
                    "identity",
                    Verdict::Pass,
                    identity_summary(&shown),
                    Vec::new(),
                    json!({"identity_ms": identity_ms, "fields": shown.len()}),
                );
                identity_block = Json::Object(shown);
            }
        }
    }

    // --- read: N cycles through the worker's read-once path --------------------------------------------------
    let interval = Duration::from_millis(
        opts.interval_ms.unwrap_or_else(|| u64::try_from(fastest_ms).unwrap_or(0).min(MAX_DEFAULT_INTERVAL_MS)),
    );
    let mut cycle_ms: Vec<f64> = Vec::new();
    let mut device_errors: Vec<(String, u32, u32)> = Vec::new();
    let mut fatal: Option<String> = None;
    let mut stopped_early = false;
    {
        let worker = device_worker(&channel, &device, &plan, factory);
        let mut dead = 0u32;
        for cycle in 1..=opts.cycles {
            let t0 = Instant::now();
            let snapshot = match worker.read_once(&device.id).await {
                Ok(s) => s,
                Err(e) => {
                    fatal = Some(r.foreign(&e.to_string()));
                    break;
                }
            };
            cycle_ms.push(ms_since(t0));
            let mut good = 0usize;
            for t in tracks.iter_mut() {
                let Some(tv) = snapshot.get(&t.name) else {
                    t.tally.record("missing");
                    continue;
                };
                t.tally.record(tv.quality.as_str());
                if tv.quality != Quality::Good {
                    continue;
                }
                good += 1;
                if let (Some(c), Some(value)) = (t.expected.as_mut(), tv.value.as_ref()) {
                    c.take(&value.to_json(), &expectations[c.row]);
                }
            }
            if good < planned {
                if let Some(error) = worker.device_status(&device.id).and_then(|s| s.last_error) {
                    let error = r.foreign(&error);
                    match device_errors.iter_mut().find(|(e, _, _)| *e == error) {
                        Some(known) => known.1 += 1,
                        None => device_errors.push((error, 1, cycle)),
                    }
                }
            }
            dead = if good == 0 { dead + 1 } else { 0 };
            if cycle == opts.cycles {
                break;
            }
            if dead >= DEAD_CYCLES {
                stopped_early = true;
                break;
            }
            // pacing between cycles, as the scheduler spaces them; not a wait for anything
            tokio::time::sleep(interval.saturating_sub(t0.elapsed())).await;
        }
        worker.stop().await;
    }
    let cycles_run = cycle_ms.len();
    // the first cycle also opens the connection: with more than one cycle it is reported apart
    let timed: &[f64] = if cycles_run > 1 { &cycle_ms[1..] } else { &cycle_ms };
    let timing = Timing::of(timed);
    let state_of = |t: &Track| t.tally.state(t.rejected.is_some());
    let never: Vec<&Track> = tracks.iter().filter(|t| state_of(t) == TagState::NeverGood).collect();
    let flapping: Vec<&Track> = tracks.iter().filter(|t| state_of(t) == TagState::Flapping).collect();
    let all_good = tracks.iter().filter(|t| state_of(t) == TagState::Good).count();
    let mut timing_block = Json::Null;
    {
        let mut verdict = Verdict::Pass;
        let mut details: Vec<String> = Vec::new();
        let mut summary = format!(
            "{}: {all_good} of {} good in every cycle",
            plural(cycles_run, "cycle", "cycles"),
            plural(planned, "tag", "tags")
        );
        if let Some(e) = &fatal {
            verdict = Verdict::Fail;
            summary = format!("the device could not be read: {e}");
        } else if planned == 0 {
            verdict = Verdict::Fail;
            summary = "nothing was read: the device has no tag the driver can read".into();
        } else if !never.is_empty() || !flapping.is_empty() {
            verdict = Verdict::Fail;
            if !never.is_empty() {
                summary += &format!("; {} never good", never.len());
            }
            if !flapping.is_empty() {
                summary += &format!("; {} flapping", flapping.len());
            }
        }
        details.extend(listed(
            never
                .iter()
                .map(|t| {
                    format!(
                        "never good: {} ({}, {}): {}",
                        r.name(&t.name),
                        t.address,
                        t.dtype,
                        t.tally.other_qualities()
                    )
                })
                .collect(),
        ));
        details.extend(listed(
            flapping
                .iter()
                .map(|t| {
                    format!(
                        "flapping: {} ({}, {}): good in {} of {} cycles; {}",
                        r.name(&t.name),
                        t.address,
                        t.dtype,
                        t.tally.good,
                        t.tally.reads,
                        t.tally.other_qualities()
                    )
                })
                .collect(),
        ));
        for (error, count, first) in device_errors.iter().take(LISTED) {
            details.push(format!(
                "device error in {} (first in cycle {first}): {error}",
                plural(*count as usize, "cycle", "cycles")
            ));
        }
        if stopped_early {
            details.push(format!(
                "stopped after {cycles_run} of {} cycles: {DEAD_CYCLES} cycles in a row had no good tag",
                opts.cycles
            ));
        }
        if let Some(t) = &timing {
            let per_request = if wire_requests > 0 { t.avg_ms / wire_requests as f64 } else { 0.0 };
            let measured_load = plan.est_load(per_request);
            summary += &format!(
                "; cycle min {} / avg {} / p95 {} / max {} ms (check estimated {} ms; scan {} ms)",
                round1(t.min_ms),
                round1(t.avg_ms),
                round1(t.p95_ms),
                round1(t.max_ms),
                round1(est_cycle_ms),
                fastest_ms
            );
            if cycles_run > 1 {
                details.push(format!(
                    "the first cycle took {} ms and also opened the connection; the statistics are over the {} after it",
                    round1(cycle_ms[0]),
                    plural(t.cycles, "cycle", "cycles")
                ));
            } else {
                details.push("one cycle only: its time includes opening the connection".into());
            }
            if wire_requests > 0 {
                details.push(format!(
                    "measured {} ms per wire request ({wire_requests} per pass); `check` assumes {} ms (`check.est_rtt_ms` in node.yaml); load at the configured rates {} (check estimated {})",
                    round1(per_request),
                    round1(rtt),
                    opentag_core::pyfmt::py_percent0(measured_load),
                    opentag_core::pyfmt::py_percent0(est_load)
                ));
            }
            let mut slow = Vec::new();
            if measured_load > 1.0 {
                slow.push("the measured load is above 100 %: the configured rates cannot be met".to_string());
            }
            if t.max_ms > fastest_ms as f64 {
                slow.push(format!(
                    "a cycle took longer than the fastest scan rate ({fastest_ms} ms): cycles would overrun"
                ));
            }
            if !slow.is_empty() && verdict == Verdict::Pass {
                verdict = Verdict::Warning;
            }
            details.extend(slow);
            let mut block = t.to_json();
            let extra = json!({
                "first_cycle_ms": round1(cycle_ms[0]), "includes_connect": cycles_run == 1,
                "est_cycle_ms": round1(est_cycle_ms), "est_rtt_ms": rtt, "wire_requests": wire_requests,
                "per_request_ms": round1(per_request), "scan_ms": fastest_ms,
                "est_load": (est_load * 10_000.0).round() / 10_000.0,
                "measured_load": (measured_load * 10_000.0).round() / 10_000.0,
            });
            if let (Some(b), Some(e)) = (block.as_object_mut(), extra.as_object()) {
                b.extend(e.clone());
            }
            timing_block = block;
        }
        let data = json!({
            "cycles_asked": opts.cycles, "cycles_run": cycles_run, "interval_ms": interval.as_millis() as u64,
            "tags": planned, "good_in_every_cycle": all_good, "never_good": never.len(), "flapping": flapping.len(),
            "stopped_early": stopped_early, "timing": timing_block,
            "device_errors": device_errors.iter().map(|(e, n, first)| json!({"error": e, "cycles": n, "first_cycle": first})).collect::<Vec<_>>(),
        });
        steps.add("read", verdict, summary, details, data);
    }
    let any_good = tracks.iter().any(|t| t.tally.good > 0);

    // --- expect: what the operator knows against what was read -----------------------------------------------
    let mut expected_rows: Vec<Json> = Vec::new();
    if opts.expect.is_none() && opts.expect_text.is_none() {
        steps.skip("expect", "no expected-values file was given (--expect FILE)");
    } else if expectations.is_empty() {
        steps.skip("expect", "the expected-values file has no rows");
    } else {
        for (row, exp) in expectations.iter().enumerate() {
            let tolerance = exp.tolerance.as_ref().map(|t| t.text());
            // a name the device does not have has no alias: under --redact-names the row is named by its line
            let known = device.tags.iter().any(|t| t.name == exp.tag);
            let shown = if r.names_redacted() && !known {
                format!("(line {} of the expected-values file)", exp.line)
            } else {
                r.name(&exp.tag)
            };
            let base = |t: Option<&Track>| {
                json!({"tag": shown, "address": t.map(|t| t.address.clone()), "dtype": t.map(|t| t.dtype),
                       "expected": exp.expected, "tolerance": tolerance, "read": null, "compared": 0, "matched": 0,
                       "hints": []})
            };
            let track = tracks.iter().find(|t| t.expected.as_ref().is_some_and(|c| c.row == row));
            let mut out = base(track);
            let (result, reason): (&str, Option<String>) = match track {
                None if known => ("not_read", Some("the tag is disabled".into())),
                None => ("unknown_tag", Some("the device has no tag of this name".into())),
                Some(t) => {
                    let c = t.expected.as_ref().expect("a track found by its row");
                    out["compared"] = json!(c.compared);
                    out["matched"] = json!(c.matched);
                    if let Some(why) = &t.rejected {
                        ("not_read", Some(format!("bad_config: {}", r.foreign_keep_numbers(why))))
                    } else if c.compared == 0 {
                        let seen = t.tally.other_qualities();
                        (
                            "not_read",
                            Some(if seen.is_empty() {
                                "no cycle ran".to_string()
                            } else {
                                format!("never good ({seen})")
                            }),
                        )
                    } else if let Some((value, why)) = &c.first_miss {
                        out["read"] = value.clone();
                        out["hints"] = json!(hints(value, exp, t.dtype, &device.driver, t.scaled));
                        ("mismatch", why.clone())
                    } else {
                        out["read"] = c.last_match.clone().unwrap_or(Json::Null);
                        ("match", None)
                    }
                }
            };
            out["result"] = json!(result);
            out["reason"] = json!(reason);
            expected_rows.push(out);
        }
        // a Modbus value that does not match: read the references next to it, to tell an address that is off by one
        let probes = modbus_probes(&device, &tracks, &expected_rows);
        let mut probed: Vec<String> = Vec::new();
        if !probes.is_empty() && any_good {
            let probe_device = Device { tags: probes.iter().map(|p| p.0.clone()).collect(), ..device.clone() };
            let probe_plan = Arc::new(plan_device(&probe_device, factory));
            if probe_plan.ok() {
                let worker = device_worker(&channel, &probe_device, &probe_plan, factory);
                if let Ok(snapshot) = worker.read_once(&probe_device.id).await {
                    for (tag, row, which, address) in &probes {
                        probed.push(address.clone());
                        let Some(value) = snapshot
                            .get(&tag.name)
                            .filter(|tv| tv.quality == Quality::Good)
                            .and_then(|tv| tv.value.as_ref())
                        else {
                            continue;
                        };
                        let exp = &expectations[*row];
                        if compare(&value.to_json(), &exp.expected, exp.tolerance.as_ref()) == Cmp::Match {
                            let hint = format!(
                                "the reference one {which} ({address}) reads {}, which is the expected value: the address is off by one; check `zero_based` in the device's params",
                                value.to_json()
                            );
                            if let Some(list) = expected_rows[*row]["hints"].as_array_mut() {
                                list.push(json!(hint));
                            }
                        }
                    }
                }
                worker.stop().await;
            }
        }
        let matches = expected_rows.iter().filter(|x| x["result"] == "match").count();
        let mut details: Vec<String> = Vec::new();
        for x in expected_rows.iter().filter(|x| x["result"] != "match") {
            details.push(report::expected_line(x));
            for hint in x["hints"].as_array().into_iter().flatten().filter_map(Json::as_str) {
                details.push(format!("  hint: {hint}"));
            }
        }
        if !probed.is_empty() {
            details.push(format!(
                "to look for an address that is off by one, the references next to the mismatching Modbus tags were read once: {}",
                probed.join(", ")
            ));
        }
        if tracks.iter().any(|t| t.scaled && t.expected.is_some()) {
            details.push(
                "a tag with a `scale` is compared after scaling: the expected value is the engineering value".into(),
            );
        }
        let verdict = if matches == expected_rows.len() { Verdict::Pass } else { Verdict::Fail };
        let summary =
            format!("{matches} of {} match", plural(expected_rows.len(), "expected value", "expected values"));
        let data = json!({"rows": expected_rows.len(), "match": matches, "probed": probed});
        steps.add("expect", verdict, summary, details, data);
    }

    // --- reconnect, then the browse probe, on a new connection ---------------------------------------------------
    {
        let worker = device_worker(&channel, &device, &plan, factory);
        if !any_good {
            steps.skip("reconnect", "the read step had no good read");
        } else {
            let t0 = Instant::now();
            let result = worker.read_once(&device.id).await;
            let ms = round1(ms_since(t0));
            match result {
                Err(e) => {
                    let e = r.foreign(&e.to_string());
                    steps.add(
                        "reconnect",
                        Verdict::Fail,
                        format!("the device could not be read again: {e}"),
                        Vec::new(),
                        json!({"ms": ms}),
                    );
                }
                Ok(snapshot) => {
                    let good_now = |t: &Track| snapshot.get(&t.name).is_some_and(|tv| tv.quality == Quality::Good);
                    let good = tracks.iter().filter(|t| good_now(t)).count();
                    let lost: Vec<&Track> =
                        tracks.iter().filter(|t| state_of(t) == TagState::Good && !good_now(t)).collect();
                    let mut details = listed(
                        lost.iter()
                            .map(|t| {
                                let q = snapshot.get(&t.name).map_or("missing", |tv| tv.quality.as_str());
                                format!(
                                    "good before, {q} after the reconnect: {} ({}, {})",
                                    r.name(&t.name),
                                    t.address,
                                    t.dtype
                                )
                            })
                            .collect(),
                    );
                    // a value that matched before must match again
                    let mut changed = 0usize;
                    for t in &tracks {
                        let Some(c) = t.expected.as_ref().filter(|c| c.compared > 0 && c.matched == c.compared) else {
                            continue;
                        };
                        let Some(value) = snapshot
                            .get(&t.name)
                            .filter(|tv| tv.quality == Quality::Good)
                            .and_then(|tv| tv.value.as_ref())
                        else {
                            continue;
                        };
                        let exp = &expectations[c.row];
                        if compare(&value.to_json(), &exp.expected, exp.tolerance.as_ref()) != Cmp::Match {
                            changed += 1;
                            details.push(format!(
                                "matched before, differs after the reconnect: {}: expected {}, read {}",
                                r.name(&t.name),
                                exp.expected,
                                value.to_json()
                            ));
                        }
                    }
                    if !lost.is_empty() {
                        if let Some(error) = worker.device_status(&device.id).and_then(|s| s.last_error) {
                            details.push(format!("device error: {}", r.foreign(&error)));
                        }
                    }
                    let verdict = if lost.is_empty() && changed == 0 { Verdict::Pass } else { Verdict::Fail };
                    let summary = format!(
                        "closed the connection, connected and read again in {ms} ms: {good} of {} good",
                        plural(planned, "tag", "tags")
                    );
                    let data = json!({"ms": ms, "good": good, "tags": planned, "lost": lost.len(), "changed": changed});
                    steps.add("reconnect", verdict, summary, details, data);
                }
            }
        }
        let request = BrowseRequest { parent: None, depth: 1, limit: BROWSE_PROBE_LIMIT };
        let t0 = Instant::now();
        let browsed = worker.browse(&device.id, &request).await;
        let ms = round1(ms_since(t0));
        match browsed {
            Err(BrowseError::Unsupported(why)) => steps.skip("browse", &r.foreign(&why)),
            Err(e) => steps.add("browse", Verdict::Fail, r.foreign(&e.to_string()), Vec::new(), json!({"ms": ms})),
            Ok(found) => {
                let folders = found.nodes.iter().filter(|n| n.kind == BrowseKind::Folder).count();
                let tags = found.nodes.len() - folders;
                let readable = found.nodes.iter().filter(|n| n.selectable()).count();
                let summary = format!(
                    "the device listed {} at its root in {ms} ms ({folders} folders, {tags} tags, {readable} of them readable as tags){}",
                    plural(found.nodes.len(), "node", "nodes"),
                    if found.truncated { "; more exist than the probe asked for" } else { "" }
                );
                let details: Vec<String> =
                    found.notes.iter().take(LISTED).map(|n| format!("note: {}", r.foreign(n))).collect();
                let verdict = if found.nodes.is_empty() { Verdict::Warning } else { Verdict::Pass };
                let data = json!({"ms": ms, "nodes": found.nodes.len(), "folders": folders, "tags": tags,
                                  "readable": readable, "truncated": found.truncated});
                steps.add("browse", verdict, summary, details, data);
            }
        }
        worker.stop().await;
    }

    let parts = json!({"identity": identity_block, "timing": timing_block, "expected": expected_rows, "tags": tags_json(&tracks, &r)});
    Ok(finish(steps, &r, engine, device_block, parts))
}

/// The per-tag table: every enabled tag with its quality tally.
fn tags_json(tracks: &[Track], r: &Redactor) -> Json {
    Json::Array(
        tracks
            .iter()
            .map(|t| {
                json!({
                    "name": r.name(&t.name), "address": t.address, "dtype": t.dtype, "rate_ms": t.rate_ms,
                    "reads": t.tally.reads, "good": t.tally.good, "qualities": t.tally.counts,
                    "changes": t.tally.changes, "state": t.tally.state(t.rejected.is_some()).as_str(),
                    "reason": t.rejected.as_ref().map(|why| r.foreign_keep_numbers(why)),
                    "expected": t.expected.is_some(),
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    /// Read-only (CONTRIBUTING rule 1): nothing in the field check names the write capability of a driver or the
    /// write method of the worker. The wire is checked too, by `tests/field_check.rs` with a counting proxy.
    #[test]
    fn the_source_never_names_the_write_path() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = vec![dir.join("fieldcheck.rs")];
        files.extend(std::fs::read_dir(dir.join("fieldcheck")).unwrap().flatten().map(|e| e.path()));
        assert!(files.len() >= 5, "{files:?}");
        // built from pieces so that this test does not find itself
        let forbidden = [
            format!("as_{}", "writer"),
            format!(".{}(", "write"),
            format!("Write{}", "Frame"),
            format!("writes{}", "::"),
        ];
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            for word in &forbidden {
                assert!(!text.contains(word.as_str()), "{} names {word}", file.display());
            }
        }
    }
}
