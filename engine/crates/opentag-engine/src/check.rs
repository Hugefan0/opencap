//! `check`: validate config, print the block plan and estimated cycle time per site.

mod accounts;
mod advice;
mod pair;

use std::collections::BTreeMap;
use std::path::Path;

use opentag_core::config::{load_config, Channel, ConfigError, Device, ScanMode};
use opentag_core::driver::DriverFactory;
use opentag_core::estimate::{estimate_channel, estimate_groups};
use opentag_core::net;
use opentag_core::pyfmt::{py_fixed, py_percent0};
use opentag_core::registry::{device_plan_json, DevicePlan, Registry};
use opentag_core::secrets;
use serde_json::{json, Value};

const MAX_WARNINGS_SHOWN: usize = 15;

/// What `check` says about the outboxes (SAF-03 location, SAF-12 sizing).
struct OutboxCheck {
    /// A location that cannot work: the check fails.
    errors: Vec<String>,
    warnings: Vec<String>,
    /// One JSON object per estimated agent.
    sizing: Vec<Value>,
    /// The sizing table, for the text output.
    lines: Vec<String>,
}

fn outbox_check(
    loaded: &opentag_core::config::LoadedConfig,
    channels: &[opentag_core::config::Channel],
) -> OutboxCheck {
    use opentag_core::config::outbox_layout::agent_files;
    use opentag_core::config::outbox_sizing::{estimate, human};
    let cfg = &loaded.poller;
    let mut r = OutboxCheck { errors: Vec::new(), warnings: Vec::new(), sizing: Vec::new(), lines: Vec::new() };
    let files = agent_files(cfg);
    for (agent, path) in &files {
        let rep = opentag_north::saf_check::check_location(agent, path);
        r.errors.extend(rep.errors);
        r.warnings.extend(rep.warnings);
    }
    let est = estimate(cfg, channels);
    if est.iter().all(|e| e.messages_per_s == 0.0) {
        return r;
    }
    r.lines.push(format!(
        "store and forward: sized for a {} h outage (node.yaml check.outage_hours); an estimate, on-change traffic at its worst case",
        cfg.check.outage_hours
    ));
    r.lines.push(format!(
        "  {:<10} {:>8} {:>9} {:>11} {:>11} {:>8}",
        "AGENT", "MSG/S", "BYTES/MSG", "NEEDED", "CAPACITY", "COVERS"
    ));
    for e in &est {
        let free = opentag_north::saf::disk_free(std::path::Path::new(&e.file))
            .map(|f| f.saturating_sub(cfg.saf.min_free_bytes.max(0) as u64));
        r.lines.push(format!(
            "  {:<10} {:>8} {:>9} {:>11} {:>11} {:>8}",
            e.agent,
            py_fixed(e.messages_per_s, 2),
            py_fixed(e.bytes_per_message, 0),
            format!("{}{}", if e.upper_bound { "<= " } else { "" }, human(e.needed_bytes)),
            human(e.capacity_bytes),
            e.covered_s.map_or("-".to_string(), |s| format!("{} h", py_fixed(s / 3600.0, 1)))
        ));
        r.warnings.extend(e.warnings(free));
        r.sizing.push(e.to_json(free));
    }
    r
}

/// The streams whose shape is a script `file` that cannot be used: missing, unreadable, outside the project, or not
/// compiling. Each entry is `stream <id>: <why>`.
fn script_file_problems(config_dir: &Path, loaded: &opentag_core::config::LoadedConfig) -> Vec<String> {
    use opentag_core::config::streams::ShapeSpec;
    let env =
        opentag_streams::script_state::ScriptEnv { project_dir: Some(config_dir.to_path_buf()), ..Default::default() };
    let limits = opentag_streams::shape::ShapeLimits::from_node(&loaded.poller.streams.script);
    loaded
        .streams
        .iter()
        .filter(|s| matches!(&s.shape, ShapeSpec::Script { file: Some(_), .. }))
        .filter_map(|s| {
            opentag_streams::shape::Shaper::build_in(&s.shape, &s.sink, limits, &env, &s.id)
                .err()
                .map(|e| format!("stream {}: {e}", s.id))
        })
        .collect()
}

fn fmt_rates(dp: &DevicePlan) -> String {
    if dp.device.scan_mode == ScanMode::Demand {
        return "demand".into();
    }
    let parts: Vec<String> = dp
        .groups
        .iter()
        .map(|g| if g.rate_ms % 1000 == 0 { format!("{}s", g.rate_ms / 1000) } else { format!("{}ms", g.rate_ms) })
        .collect();
    if parts.is_empty() {
        "-".into()
    } else {
        parts.join(",")
    }
}

fn trunc(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// The enabled devices whose `params.bind_address` this computer cannot use (D-781): `(device id, why)`.
fn bind_problems(channels: &[Channel]) -> Vec<(String, String)> {
    let problem = |d: &Device| match net::bind_address(&d.params) {
        Ok(bind) => bind.and_then(|bind| d.paths().iter().find_map(|at| net::bind_problem(bind, &at.host))),
        Err(why) => Some(why),
    };
    let enabled = channels.iter().filter(|c| c.enabled).flat_map(|c| &c.devices).filter(|d| d.enabled);
    enabled.filter_map(|d| problem(d).map(|why| (d.id.clone(), why))).collect()
}

/// Returns the process exit code: 0 = config valid, 1 = config invalid. Lines go to `out`,
/// errors to `err`.
pub fn run_check(
    config_dir: &Path,
    site: Option<&str>,
    verbose: bool,
    factory: &DriverFactory,
    out: &mut dyn FnMut(String),
    err: &mut dyn FnMut(String),
) -> i32 {
    let loaded = match load_config(config_dir) {
        Ok(l) => l,
        Err(ConfigError::NotFound(e)) => {
            err(format!("config error: {e}"));
            return 1;
        }
        Err(ConfigError::Invalid(e)) => {
            err(format!("config invalid:\n{e}"));
            return 1;
        }
    };
    let mut channels = loaded.channels.clone();
    if let Some(site) = site {
        channels.retain(|c| c.name == site);
        if channels.is_empty() {
            err(format!("no channel named {}", opentag_core::pyfmt::py_repr_str(site)));
            return 1;
        }
    }
    let rtt = loaded.poller.check.est_rtt_ms;
    let registry = Registry::build(&channels, factory);

    let header = format!(
        "{:<44} {:<13} {:>5} {:>4} {:<9} {:>4} {:>4} {:>8} {:>6}",
        "SITE / DEVICE", "DRIVER", "TAGS", "BAD", "RATES", "BLK", "REQ", "CYCLE", "LOAD"
    );
    out(header.clone());
    out("-".repeat(header.chars().count()));

    let mut overloaded: Vec<String> = Vec::new();
    for channel in &channels {
        let site = estimate_channel(channel, &registry, rtt);
        if !channel.enabled {
            out(format!("{}  (channel disabled)", channel.name));
            continue;
        }
        out(channel.name.clone());
        for device in &channel.devices {
            let dp = &registry.plans[&device.id];
            let label = format!("  {}{}", device.name, if device.enabled { "" } else { " (disabled)" });
            if let Some(e) = &dp.error {
                out(format!("{:<44} {:<13} {:>5}  -- no plan: {e}", label, device.driver, device.tags.len()));
                continue;
            }
            let load = dp.est_load(rtt);
            out(format!(
                "{:<44} {:<13} {:>5} {:>4} {:<9} {:>4} {:>4} {:>6}ms {:>6}",
                trunc(&label, 44),
                device.driver,
                dp.enabled_tags(),
                dp.invalid().len(),
                fmt_rates(dp),
                dp.blocks(),
                dp.wire_requests(),
                py_fixed(dp.est_cycle_ms(rtt), 0),
                py_percent0(load)
            ));
            if !device.hosts.is_empty() {
                let paths: Vec<String> = device.paths().iter().map(|p| p.to_string()).collect();
                out(format!("      paths, one at a time: {}", paths.join(", ")));
            }
            if device.inter_request_delay_ms > 0 {
                out(format!(
                    "      waits {} ms before each request (inter_request_delay_ms)",
                    device.inter_request_delay_ms
                ));
            }
            if let Some(most) = dp.client_load(rtt) {
                out(format!(
                    "      scan_mode client: {} tag(s) follow the OPC UA clients, at most every {} ms (load up to {})",
                    device.client_tags(),
                    opentag_core::worker::client_floor_ms(device),
                    py_percent0(most)
                ));
            }
            let (off, off_tags, rated) = opentag_core::config::groups::group_effects(device);
            if off + rated > 0 {
                // D-511, D-512: say what the group objects do, since a tag's own row does not show it
                let mut parts = Vec::new();
                if off > 0 {
                    parts.push(format!("{off} tag group(s) disabled, {off_tags} tag(s) not read"));
                }
                if rated > 0 {
                    parts.push(format!("{rated} tag group(s) set a scan rate"));
                }
                out(format!("      groups: {}", parts.join("; ")));
            }
            if dp.subscribed_tags() > 0 {
                // from the plan alone (D-460): what the device will be asked to report by itself
                let polled: usize = dp
                    .groups
                    .iter()
                    .flat_map(|g| &g.plan.blocks)
                    .filter(|b| !b.subscribed())
                    .map(|b| b.tags().len())
                    .sum();
                out(format!(
                    "      subscribed: {} tags delivered by subscription, {polled} polled",
                    dp.subscribed_tags()
                ));
            }
            let (arrays, values) = opentag_core::config::arrays::device_arrays(&device.driver, &device.tags);
            if arrays > 0 {
                // D-471: an array tag is one tag that holds many values
                out(format!("      arrays: {arrays} tags holding {values} values"));
            }
            if verbose {
                for g in &dp.groups {
                    for block in &g.plan.blocks {
                        let how = if block.subscribed() { " subscribed" } else { "" };
                        out(format!(
                            "      [{}ms{how}] {}  <- {}",
                            g.rate_ms,
                            block.describe(),
                            block.tags().join(", ")
                        ));
                    }
                }
                for (name, reason) in dp.invalid() {
                    out(format!("      bad_config {name}: {reason}"));
                }
            }
        }
        if channel.devices.len() > 1 {
            out(format!(
                "{:<44} {:<13} {:>5} {:>4} {:<9} {:>4} {:>4} {:>6}ms {:>6}",
                "  = site total",
                "",
                "",
                "",
                "",
                "",
                site.wire_requests,
                py_fixed(site.cycle_ms, 0),
                py_percent0(site.load)
            ));
        }
        if channel.inter_device_delay_ms > 0 {
            out(format!("  waits {} ms between two devices (inter_device_delay_ms)", channel.inter_device_delay_ms));
        }
        if site.load > 1.0 {
            overloaded.push(channel.name.clone());
        }
    }
    for (group, (names, sum)) in estimate_groups(&channels, &registry, rtt) {
        // D-768: they share one medium, so their cycles add up
        out(format!(
            "serialization group {group}: {}; {} requests, {} ms, {} (one request at a time over all of them)",
            names.join(", "),
            sum.wire_requests,
            py_fixed(sum.cycle_ms, 0),
            py_percent0(sum.load)
        ));
        if sum.load > 1.0 {
            overloaded.push(format!("group {group}"));
        }
    }

    let plans: Vec<&DevicePlan> = registry.plans.values().map(|p| p.as_ref()).collect();
    let mut by_driver: BTreeMap<&str, usize> = BTreeMap::new();
    let mut planned: BTreeMap<&str, usize> = BTreeMap::new();
    for dp in &plans {
        *by_driver.entry(dp.device.driver.as_str()).or_default() += 1;
        if dp.ok() {
            *planned.entry(dp.device.driver.as_str()).or_default() += 1;
        }
    }
    out(String::new());
    out(format!(
        "channels: {}   devices: {}   excluded at import: {}",
        channels.len(),
        plans.len(),
        loaded.excluded.len()
    ));
    out(format!("assumed round trip per request: {} ms (node.yaml check.est_rtt_ms)", py_fixed(rtt, 0)));
    for (driver, n) in &by_driver {
        out(format!(
            "  {:<13} devices {:>3}   with block plan {:>3}",
            driver,
            n,
            planned.get(driver).copied().unwrap_or(0)
        ));
    }
    out(format!(
        "blocks: {}   wire requests per full pass: {}   bad_config tags: {}",
        plans.iter().map(|dp| dp.blocks()).sum::<usize>(),
        plans.iter().map(|dp| dp.wire_requests()).sum::<usize>(),
        plans.iter().map(|dp| dp.invalid().len()).sum::<usize>()
    ));
    let subscribed: usize = plans.iter().map(|dp| dp.subscribed_tags()).sum();
    if subscribed > 0 {
        out(format!(
            "subscribed tags: {subscribed} (delivered between scans, not polled; a tag the device refuses is polled)"
        ));
    }
    if !overloaded.is_empty() {
        out(format!("OVERLOAD (estimated load > 100%, cycles will overrun): {}", overloaded.join(", ")));
    }
    for hint in advice::hints(&loaded.channels, site, &registry, rtt) {
        out(format!("HINT: {}", hint.text()));
    }
    let outboxes = outbox_check(&loaded, &channels);
    if !outboxes.lines.is_empty() {
        out(String::new());
        for l in &outboxes.lines {
            out(l.clone());
        }
    }
    for w in &outboxes.warnings {
        out(format!("WARNING: {w}"));
    }
    for e in &outboxes.errors {
        err(format!("outbox error: {e}"));
    }
    let unbound = bind_problems(&channels);
    for (id, why) in &unbound {
        err(format!("bind_address error: {id}: {why}"));
    }
    let scripts = script_file_problems(config_dir, &loaded);
    for e in &scripts {
        err(format!("script error: {e}"));
    }
    let accounts = accounts::check(config_dir, &loaded.poller.api, &secrets::value);
    if let Some(w) = &accounts.warning {
        out(format!("WARNING: {w}"));
    }
    if let Some(e) = &accounts.error {
        err(format!("accounts error: {e}"));
    }
    let pair = pair::check(&loaded.poller.redundancy);
    if let Some(w) = &pair.warning {
        out(format!("WARNING: {w}"));
    }
    if let Some(e) = &pair.error {
        err(format!("pair error: {e}"));
    }
    if !loaded.warnings.is_empty() {
        out(format!("\n{} config warning(s):", loaded.warnings.len()));
        for w in loaded.warnings.iter().take(MAX_WARNINGS_SHOWN) {
            out(format!("  - {w}"));
        }
        if loaded.warnings.len() > MAX_WARNINGS_SHOWN {
            out(format!("  … {} more", loaded.warnings.len() - MAX_WARNINGS_SHOWN));
        }
    }
    let failed = !unbound.is_empty()
        || !outboxes.errors.is_empty()
        || !scripts.is_empty()
        || accounts.error.is_some()
        || pair.error.is_some();
    i32::from(failed)
}

/// `GET /api/v1/project/validate`: the `check` numbers as JSON.
/// A config that does not load answers `{"ok": false, "error", "errors"}`.
pub fn check_report(config_dir: &Path, site: Option<&str>, verbose: bool, factory: &DriverFactory) -> Value {
    let loaded = match load_config(config_dir) {
        Ok(l) => l,
        Err(ConfigError::NotFound(e)) => return json!({"ok": false, "error": e, "errors": [e]}),
        Err(ConfigError::Invalid(e)) => {
            let errors: Vec<&str> = e.lines().filter(|l| !l.trim().is_empty()).collect();
            return json!({"ok": false, "error": "config invalid", "errors": errors});
        }
    };
    let mut channels = loaded.channels.clone();
    if let Some(site) = site {
        channels.retain(|c| c.name == site);
        if channels.is_empty() {
            let e = format!("no channel named {}", opentag_core::pyfmt::py_repr_str(site));
            return json!({"ok": false, "error": e, "errors": [e]});
        }
    }
    let rtt = loaded.poller.check.est_rtt_ms;
    let registry = Registry::build(&channels, factory);
    let round = |v: f64, d: i32| {
        let k = 10f64.powi(d);
        (v * k).round() / k
    };
    let mut errors: Vec<String> = Vec::new();
    let mut overloaded: Vec<String> = Vec::new();
    let mut out_channels = Vec::new();
    for ch in &channels {
        let est = estimate_channel(ch, &registry, rtt);
        let mut devices = Vec::new();
        for dev in &ch.devices {
            let dp = &registry.plans[&dev.id];
            if let Some(e) = &dp.error {
                errors.push(format!("{}: {e}", dev.id));
            }
            let mut j = device_plan_json(dp, rtt);
            let (off, off_tags, rated) = opentag_core::config::groups::group_effects(dev);
            if let (true, Some(o)) = (off + rated > 0, j.as_object_mut()) {
                o.insert("groups_disabled".into(), json!(off));
                o.insert("tags_in_disabled_groups".into(), json!(off_tags));
                o.insert("groups_with_scan_rate".into(), json!(rated));
            }
            if !dev.hosts.is_empty() {
                j["paths"] = json!(dev.paths().iter().map(|p| p.to_string()).collect::<Vec<_>>());
            }
            if !verbose {
                if let Some(o) = j.as_object_mut() {
                    o.remove("block_plan");
                    o.remove("invalid");
                }
            }
            devices.push(j);
        }
        let over = ch.enabled && est.load > 1.0;
        if over {
            overloaded.push(ch.name.clone());
        }
        out_channels.push(
            json!({"name": ch.name, "enabled": ch.enabled, "devices": devices, "wire_requests": est.wire_requests,
            "est_cycle_ms": round(est.cycle_ms, 1), "load": round(est.load, 4), "overloaded": over}),
        );
    }
    let mut groups = Vec::new();
    for (name, (channels, sum)) in estimate_groups(&channels, &registry, rtt) {
        let over = sum.load > 1.0;
        if over {
            overloaded.push(format!("group {name}"));
        }
        groups.push(json!({"name": name, "channels": channels, "wire_requests": sum.wire_requests,
            "est_cycle_ms": round(sum.cycle_ms, 1), "load": round(sum.load, 4), "overloaded": over}));
    }
    // one that is no address already stands above, as the reason the driver gave
    let unbound = bind_problems(&channels).into_iter().filter(|(id, _)| registry.plans[id].error.is_none());
    errors.extend(unbound.map(|(id, why)| format!("{id}: {why}")));
    let outboxes = outbox_check(&loaded, &channels);
    errors.extend(outboxes.errors.iter().map(|e| format!("outbox: {e}")));
    errors.extend(script_file_problems(config_dir, &loaded).into_iter().map(|e| format!("script: {e}")));
    errors.extend(pair::check(&loaded.poller.redundancy).error.map(|e| format!("pair: {e}")));
    let mut warnings = loaded.warnings.clone();
    warnings.extend(outboxes.warnings.iter().cloned());
    let hints: Vec<Value> =
        advice::hints(&loaded.channels, site, &registry, rtt).iter().map(advice::Hint::to_json).collect();
    let plans: Vec<&DevicePlan> = registry.plans.values().map(|p| p.as_ref()).collect();
    let mut by_driver: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for dp in &plans {
        let e = by_driver.entry(dp.device.driver.as_str()).or_default();
        e.0 += 1;
        if dp.ok() {
            e.1 += 1;
        }
    }
    let by_driver: serde_json::Map<String, Value> =
        by_driver.into_iter().map(|(d, (n, p))| (d.to_string(), json!({"devices": n, "planned": p}))).collect();
    let mut report = json!({
        "ok": errors.is_empty(), "errors": errors, "rtt_ms": rtt, "site": site, "channels": out_channels,
        "totals": {"channels": channels.len(), "devices": plans.len(), "excluded_at_import": loaded.excluded.len(),
            "blocks": plans.iter().map(|d| d.blocks()).sum::<usize>(),
            "wire_requests": plans.iter().map(|d| d.wire_requests()).sum::<usize>(),
            "subscribed_tags": plans.iter().map(|d| d.subscribed_tags()).sum::<usize>(),
            "bad_config": plans.iter().map(|d| d.invalid().len()).sum::<usize>(), "by_driver": by_driver},
        "overloaded": overloaded, "warnings": warnings, "outboxes": outboxes.sizing,
        "hints": hints,
    });
    if !groups.is_empty() {
        report["serialization_groups"] = json!(groups);
    }
    report
}

#[cfg(test)]
mod report_tests {
    use super::*;

    #[test]
    fn a_bind_address_that_is_not_on_this_computer_is_an_error() {
        let dir = std::env::temp_dir().join(format!("opentag-check-bind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let device = |name: &str, bind: &str| {
            format!(
                r#"{{"id":"A/{name}","channel":"A","name":"{name}","driver":"modbus_tcp","host":"192.0.2.7","port":502,
                "params":{{"bind_address":"{bind}"}},"tags":[{{"name":"T","address":"400001","dtype":"int16"}}]}}"#
            )
        };
        let devices = [device("Here", "127.0.0.1"), device("Away", "192.0.2.9"), device("Name", "eth0")].join(",");
        let project = format!(r#"{{"version":2,"channels":[{{"name":"A","devices":[{devices}]}}]}}"#);
        std::fs::write(dir.join("project.json"), project).unwrap();
        let factory = opentag_drivers::default_factory();
        let (mut out, mut errs) = (Vec::new(), Vec::new());
        let code = run_check(&dir, None, false, &factory, &mut |l| out.push(l), &mut |l| errs.push(l));
        assert_eq!(code, 1);
        assert_eq!(errs.len(), 2, "{errs:?}");
        assert!(errs[0].starts_with("bind_address error: A/Away: cannot bind to the local address 192.0.2.9"));
        assert!(errs[1].contains("'eth0' is not an IPv4 or IPv6 address"), "{errs:?}");
        let report = check_report(&dir, None, false, &factory);
        assert_eq!(report["ok"], json!(false), "{report}");
        let errors = report["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 2, "each device once: {errors:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_or_unknown_site_is_reported_as_not_ok() {
        let dir = std::env::temp_dir().join(format!("opentag-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let factory = opentag_drivers::default_factory();
        let r = check_report(&dir, None, false, &factory);
        assert_eq!(r["ok"], false, "{r}");
        std::fs::write(dir.join("node.yaml"), "instance: t\n").unwrap();
        std::fs::write(
            dir.join("project.json"),
            r#"{"version":2,"channels":[{"name":"A","devices":[{"id":"A/S","channel":"A","name":"S","driver":"simulator","host":"192.0.2.1","port":502,"tags":[{"name":"T","address":"1","dtype":"int16"}]}]}]}"#,
        )
        .unwrap();
        let ok = check_report(&dir, None, false, &factory);
        assert_eq!((ok["ok"].clone(), ok["totals"]["devices"].clone()), (json!(true), json!(1)), "{ok}");
        assert!(ok["channels"][0]["devices"][0].get("block_plan").is_none());
        let verbose = check_report(&dir, None, true, &factory);
        assert!(verbose["channels"][0]["devices"][0].get("block_plan").is_some());
        let bad = check_report(&dir, Some("Nope"), false, &factory);
        assert_eq!((bad["ok"].clone(), bad["error"].clone()), (json!(false), json!("no channel named 'Nope'")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn project(name: &str, poller: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("opentag-check-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("node.yaml"), poller).unwrap();
        std::fs::write(
            dir.join("project.json"),
            r#"{"version":2,"channels":[{"name":"A","devices":[{"id":"A/S","channel":"A","name":"S","driver":"simulator","host":"192.0.2.1","port":502,"tags":[{"name":"T","address":"1","dtype":"int16"}]}]}]}"#,
        )
        .unwrap();
        dir
    }

    /// D-511, D-512: a disabled group and a group rate are in the check, and the tag count is the tags that are read.
    #[test]
    fn disabled_groups_and_group_rates_are_said_and_their_tags_are_not_counted() {
        let dir = project("groups", "instance: t\n");
        std::fs::write(
            dir.join("project.json"),
            r#"{"version":2,"channels":[{"name":"A","devices":[{"id":"A/S","channel":"A","name":"S","driver":"simulator","host":"192.0.2.1","port":502,
                "tags":[{"name":"T","address":"1","dtype":"int16"},{"name":"Off.X","address":"2","dtype":"int16"},{"name":"Off.In.Y","address":"3","dtype":"int16"},{"name":"Slow.Z","address":"4","dtype":"int16"}],
                "groups":[{"path":"Off","enabled":false},{"path":"Slow","scan_ms":5000}]}]}]}"#,
        )
        .unwrap();
        let factory = opentag_drivers::default_factory();
        let (mut out, mut errs) = (Vec::new(), Vec::new());
        assert_eq!(run_check(&dir, None, false, &factory, &mut |l| out.push(l), &mut |l| errs.push(l)), 0, "{errs:?}");
        assert!(
            out.iter()
                .any(|l| l.trim()
                    == "groups: 1 tag group(s) disabled, 2 tag(s) not read; 1 tag group(s) set a scan rate"),
            "{out:?}"
        );
        let r = check_report(&dir, None, false, &factory);
        let d = &r["channels"][0]["devices"][0];
        assert_eq!(
            (d["groups_disabled"].clone(), d["tags_in_disabled_groups"].clone(), d["groups_with_scan_rate"].clone()),
            (json!(1), json!(2), json!(1))
        );
        assert_eq!(
            d["groups"].as_array().map(|g| g.iter().map(|x| x["rate_ms"].clone()).collect::<Vec<_>>()),
            Some(vec![json!(1000), json!(5000)]),
            "{d}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// D-766: the time a channel waits is in its cycle and its load.
    #[test]
    fn the_delays_between_requests_are_in_the_estimate() {
        let dir = project("delays", "instance: t\ncheck: {est_rtt_ms: 60}\n");
        let device = |name: &str, more: &str| {
            format!(
                r#"{{"id":"A/{name}","channel":"A","name":"{name}","driver":"modbus_tcp","host":"192.0.2.1","port":502{more},
                    "tags":[{{"name":"T","address":"400001","dtype":"int16"}}]}}"#
            )
        };
        let write = |gap: i64, more: &str| {
            let (one, two) = (device("S", more), device("T", ""));
            let text = format!(
                r#"{{"version":2,"channels":[{{"name":"A","inter_device_delay_ms":{gap},"devices":[{one},{two}]}}]}}"#
            );
            std::fs::write(dir.join("project.json"), text).unwrap();
        };
        let factory = opentag_drivers::default_factory();
        write(0, "");
        let r = check_report(&dir, None, false, &factory);
        let plain = r["channels"][0]["est_cycle_ms"].as_f64().unwrap();
        write(400, r#","inter_request_delay_ms":300"#);
        let r = check_report(&dir, None, false, &factory);
        let ch = &r["channels"][0];
        assert_eq!(ch["est_cycle_ms"].as_f64(), Some(plain + 300.0 + 2.0 * 400.0), "{ch}");
        assert_eq!(ch["devices"][0]["est_cycle_ms"].as_f64(), Some(plain / 2.0 + 300.0));
        assert_eq!(ch["overloaded"], true, "more than a second of work each second: {ch}");
        let (mut out, mut errs) = (Vec::new(), Vec::new());
        assert_eq!(run_check(&dir, None, false, &factory, &mut |l| out.push(l), &mut |l| errs.push(l)), 0);
        let text = out.join("\n");
        assert!(text.contains("waits 300 ms before each request"), "{text}");
        assert!(text.contains("waits 400 ms between two devices"), "{text}");
        assert!(text.contains("OVERLOAD"), "{text}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// D-768.
    #[test]
    fn the_cycle_of_a_group_is_the_sum_of_its_channels() {
        let dir = project("groups", "instance: t\ncheck: {est_rtt_ms: 600}\n");
        let channel = |name: &str, more: &str| {
            format!(
                r#"{{"name":"{name}"{more},"devices":[{{"id":"{name}/S","channel":"{name}","name":"S","driver":"modbus_tcp","host":"192.0.2.1",
                    "port":502,"tags":[{{"name":"T","address":"400001","dtype":"int16"}}]}}]}}"#
            )
        };
        let group = r#","serialization_group":"Radio 1""#;
        let off = r#","enabled":false,"serialization_group":"Radio 1""#;
        let all = [channel("A", group), channel("B", ""), channel("C", group), channel("D", off)].join(",");
        std::fs::write(dir.join("project.json"), format!(r#"{{"version":2,"channels":[{all}]}}"#)).unwrap();
        let factory = opentag_drivers::default_factory();
        let r = check_report(&dir, None, false, &factory);
        let one = r["channels"][0]["est_cycle_ms"].as_f64().unwrap();
        let group = &r["serialization_groups"][0];
        assert_eq!((&group["name"], &group["channels"]), (&json!("Radio 1"), &json!(["A", "C"])), "{r}");
        assert_eq!(group["est_cycle_ms"].as_f64(), Some(2.0 * one));
        assert_eq!(r["overloaded"], json!(["group Radio 1"]), "each alone has 600 ms of work a second");
        let (mut out, mut errs) = (Vec::new(), Vec::new());
        assert_eq!(run_check(&dir, None, false, &factory, &mut |l| out.push(l), &mut |l| errs.push(l)), 0);
        let text = out.join("\n");
        assert!(text.contains("serialization group Radio 1: A, C; 2 requests, 1200 ms"), "{text}");
        assert!(text.contains("cycles will overrun): group Radio 1"), "{text}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_addresses_of_a_device_with_alternates_are_listed() {
        let dir = project("paths", "instance: t\n");
        std::fs::write(
            dir.join("project.json"),
            r#"{"version":2,"channels":[{"name":"A","devices":[{"id":"A/S","channel":"A","name":"S","driver":"modbus_tcp","host":"192.0.2.1","port":502,
                "hosts":[{"host":"192.0.2.2","port":503}],"tags":[{"name":"T","address":"400001","dtype":"int16"}]}]}]}"#,
        )
        .unwrap();
        let factory = opentag_drivers::default_factory();
        let (mut out, mut errs) = (Vec::new(), Vec::new());
        assert_eq!(run_check(&dir, None, false, &factory, &mut |l| out.push(l), &mut |l| errs.push(l)), 0, "{errs:?}");
        assert!(out.iter().any(|l| l.trim() == "paths, one at a time: 192.0.2.1:502, 192.0.2.2:503"), "{out:?}");
        let r = check_report(&dir, None, false, &factory);
        assert_eq!(r["channels"][0]["devices"][0]["paths"], json!(["192.0.2.1:502", "192.0.2.2:503"]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_outbox_that_cannot_be_created_fails_the_check_and_says_which() {
        let dir = project("blocked", "instance: t\n");
        // `data` is a file: the outbox directory under it cannot exist
        let blocker = dir.join("data");
        std::fs::write(&blocker, b"x").unwrap();
        let yaml = format!("instance: t\nsaf: {{path: {}/saf.sqlite}}\n", blocker.display());
        std::fs::write(dir.join("node.yaml"), yaml).unwrap();
        let factory = opentag_drivers::default_factory();
        let r = check_report(&dir, None, false, &factory);
        assert_eq!(r["ok"], false, "{r}");
        assert!(r["errors"][0].as_str().unwrap().starts_with("outbox: the mqtt outbox directory "), "{r}");
        let (mut out, mut errs) = (Vec::new(), Vec::new());
        let code = run_check(&dir, None, false, &factory, &mut |l| out.push(l), &mut |l| errs.push(l));
        assert_eq!(code, 1);
        assert!(errs.iter().any(|l| l.starts_with("outbox error: the mqtt outbox directory ")), "{errs:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_outbox_too_small_for_the_outage_is_a_warning_with_the_numbers() {
        let dir = project("small", "instance: t\nsaf: {max_bytes: 100000}\ncheck: {outage_hours: 24}\n");
        let factory = opentag_drivers::default_factory();
        let r = check_report(&dir, None, false, &factory);
        assert_eq!(r["ok"], true, "{r}");
        let o = &r["outboxes"][0];
        assert_eq!(o["agent"], "mqtt");
        assert_eq!(o["capacity_bytes"], 100000.0);
        assert!(o["needed_bytes"].as_f64().unwrap() > 100000.0, "{o}");
        assert!(
            r["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap().starts_with("the mqtt outbox holds ")),
            "{r}"
        );
        let (mut out, mut errs) = (Vec::new(), Vec::new());
        assert_eq!(run_check(&dir, None, false, &factory, &mut |l| out.push(l), &mut |l| errs.push(l)), 0);
        assert!(out.iter().any(|l| l.starts_with("store and forward: sized for a 24 h outage")), "{out:?}");
        assert!(out.iter().any(|l| l.starts_with("WARNING: the mqtt outbox holds ")), "{out:?}");
        assert!(errs.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// D-471: `check` knows an array tag whether its shape is in the `array` field or in the address, and refuses a
    /// shape the driver cannot read before anything runs.
    #[test]
    fn array_tags_are_counted_and_a_bad_shape_fails_the_check() {
        let dir = std::env::temp_dir().join(format!("opentag-check-{}-arrays", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("node.yaml"), "instance: t\n").unwrap();
        let project = |extra: &str| {
            format!(
                r#"{{"version":2,"channels":[{{"name":"A","devices":[
                {{"id":"A/Mb","channel":"A","name":"Mb","driver":"modbus_tcp","host":"192.0.2.7","port":502,"tags":[
                  {{"name":"Row","address":"400001[4]","dtype":"int16"}},
                  {{"name":"Grid","address":"400010","dtype":"float32","array":[2,3]}},
                  {{"name":"One","address":"400030","dtype":"int16"}}]}},
                {{"id":"A/Sim","channel":"A","name":"Sim","driver":"simulator","host":"sim","port":0,"tags":[
                  {{"name":"Wave","address":"RAMP(1000, 0, 100, 1)","dtype":"int16","array":[5]}}]}},
                {{"id":"A/Agent","channel":"A","name":"Agent","driver":"snmp","host":"192.0.2.8","port":161,"tags":[
                  {{"name":"Up","address":"1.3.6.1.2.1.1.3.0","dtype":"uint32"{extra}}}]}}]}}]}}"#
            )
        };
        std::fs::write(dir.join("project.json"), project("")).unwrap();
        let factory = opentag_drivers::default_factory();
        let r = check_report(&dir, None, true, &factory);
        assert_eq!(r["ok"], true, "{r}");
        let devices = r["channels"][0]["devices"].as_array().unwrap();
        let counts: Vec<&Value> = devices.iter().map(|d| &d["array_tags"]).collect();
        assert_eq!(counts, [&json!(2), &json!(1), &json!(0)]);
        assert_eq!(devices[0]["bad_config"], 0, "the field and the suffix both plan: {r}");
        let (mut out, mut errs) = (Vec::new(), Vec::new());
        assert_eq!(run_check(&dir, None, true, &factory, &mut |l| out.push(l), &mut |l| errs.push(l)), 0);
        let text = out.join("\n");
        assert!(text.contains("      arrays: 2 tags holding 10 values"), "{text}");
        assert!(text.contains("      arrays: 1 tags holding 5 values"), "{text}");
        assert_eq!(out.iter().filter(|l| l.trim_start().starts_with("arrays: ")).count(), 2, "{text}");

        // a driver that reads single values only: the project does not load, and the error says which tag and why
        std::fs::write(dir.join("project.json"), project(r#","array":[4]"#)).unwrap();
        let r = check_report(&dir, None, false, &factory);
        assert_eq!(r["ok"], false, "{r}");
        let why = r["errors"].to_string();
        assert!(why.contains("tag 'Up': array [4]: the snmp driver reads single values only"), "{why}");
        let (mut out, mut errs) = (Vec::new(), Vec::new());
        assert_eq!(run_check(&dir, None, false, &factory, &mut |l| out.push(l), &mut |l| errs.push(l)), 1);
        assert!(errs.join("\n").contains("reads single values only"), "{errs:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// D-460: `check` says which tags a device will be asked to report by itself, from the plan alone (the
    /// address is a documentation range: nothing is connected).
    #[test]
    fn subscribed_tags_are_told_from_polled_ones_without_a_connection() {
        let dir = std::env::temp_dir().join(format!("opentag-check-{}-subscribed", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("node.yaml"), "instance: t\n").unwrap();
        let ua = |name: &str, params: &str| {
            format!(
                r#"{{"id":"A/{name}","channel":"A","name":"{name}","driver":"opcua_client","host":"192.0.2.7","port":4840,
                "params":{params},"tags":[{{"name":"T1","address":"ns=2;s=T1","dtype":"int16"}},
                {{"name":"T2","address":"ns=2;s=T2","dtype":"int16"}}]}}"#
            )
        };
        let project = format!(
            r#"{{"version":2,"channels":[{{"name":"A","devices":[{},{}]}}]}}"#,
            ua("Sub", r#"{"update_mode":"subscribe"}"#),
            ua("Poll", "{}")
        );
        std::fs::write(dir.join("project.json"), project).unwrap();
        let factory = opentag_drivers::default_factory();

        let r = check_report(&dir, None, true, &factory);
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["totals"]["subscribed_tags"], 2);
        let (sub, poll) = (&r["channels"][0]["devices"][0], &r["channels"][0]["devices"][1]);
        assert_eq!((&sub["subscribed_tags"], &sub["block_plan"][0]["delivery"]), (&json!(2), &json!("subscribed")));
        assert_eq!((&poll["subscribed_tags"], &poll["block_plan"][0]["delivery"]), (&json!(0), &json!("polled")));
        assert_eq!((&sub["wire_requests"], &poll["wire_requests"]), (&json!(0), &json!(1)));

        let (mut out, mut errs) = (Vec::new(), Vec::new());
        assert_eq!(run_check(&dir, None, true, &factory, &mut |l| out.push(l), &mut |l| errs.push(l)), 0);
        let text = out.join("\n");
        assert!(text.contains("      subscribed: 2 tags delivered by subscription, 0 polled"), "{text}");
        assert!(text.contains("      [1000ms subscribed] UA monitor 2 nodes  <- T1, T2"), "{text}");
        assert!(text.contains("      [1000ms] UA read 2 nodes  <- T1, T2"), "{text}");
        assert!(text.contains("subscribed tags: 2 (delivered between scans, not polled"), "{text}");
        assert_eq!(out.iter().filter(|l| l.trim_start().starts_with("subscribed: ")).count(), 1, "{text}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
