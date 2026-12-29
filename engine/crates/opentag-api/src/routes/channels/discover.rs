//! `/api/v1/channels/{channel}/discover`: look for devices in a range of addresses (D-755). `POST` starts a search and does not
//! wait for it, `GET` tells how far it is, `DELETE` ends it.
//!
//! The engine asks the network and says who answered ([`DiscoveryRun`]). What the project has to do with that is worked out here,
//! for each answer and from the project on disk: the name to add a device with, and whether the project has it already. Adding one
//! is the route of every new device.
//!
//! All three are for an admin, also the read, because the answer lists what is in the network of the plant. The path decides that
//! ([`paths`](crate::paths)).

use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use opentag_core::time::Digits;
use serde_json::{json, Value};

use opentag_core::config::driver_info;
use opentag_core::config::reader::{ConfigReader, ReadError};
use opentag_core::discover::{self, Range};

use crate::answer::{self, Answer, Problem};
use crate::extract::{not_recorded, Act};
use crate::fields::{required, Fields};
use crate::state::App;
use crate::view::{DiscoveredDevice, DiscoveryFailure, DiscoveryRequest, DiscoveryRun, DiscoveryState, EngineView};
use crate::work::{blocking, off_runtime};

impl From<DiscoveryFailure> for Problem {
    fn from(failure: DiscoveryFailure) -> Self {
        let why = match failure {
            DiscoveryFailure::Unsupported(why) => why,
            DiscoveryFailure::NotActive => {
                "this node is not the active one of its pair: look for devices on the active node".into()
            }
            DiscoveryFailure::Running(channel) => format!("a search is running for channel {channel:?}"),
            DiscoveryFailure::Stopping => "the engine is stopping".into(),
            DiscoveryFailure::Audit(why) => return not_recorded(&why),
        };
        Self::new(StatusCode::CONFLICT, why)
    }
}

/// Start a search: 202 with how it begins. Whatever refuses it comes first, then the entry of the audit log, then the first question
/// to the network. What cannot be recorded is not done, so a node that keeps no audit log does not look for devices.
pub(super) async fn start(State(app): State<App>, Path(channel): Path<String>, act: Act, body: Bytes) -> Answer {
    let who = act.actor.who.clone();
    let started = act.run("the start of the search", "discovery.start", channel, move |engine, channel, record| {
        let asked = Asked::of(&body)?;
        let reader = app.reader()?;
        reader.get_channel(channel)?;
        let project = Project::read(reader, channel)?;
        let request = asked.request(channel, who, engine)?;
        if app.audit.path().is_none() {
            let text = "this node keeps no audit log (api.audit_log is empty), so it does not look for devices";
            return Err(Problem::new(StatusCode::SERVICE_UNAVAILABLE, text));
        }
        let detail = json!({"driver": request.driver, "range": request.range.to_string(),
                            "addresses": request.range.addresses().len(),
                            "timeout_ms": request.timeout.as_millis() as u64});
        let run = engine.discovery_start(request, &mut || record(&detail))?;
        Ok(shown(channel, Some(&run), project))
    });
    let mut answer = started.await?;
    *answer.status_mut() = StatusCode::ACCEPTED;
    Ok(answer)
}

/// The search of the channel, running or ended.
pub(super) async fn state(State(app): State<App>, Path(channel): Path<String>) -> Answer {
    off_runtime(move || {
        let reader = app.reader()?;
        reader.get_channel(&channel)?;
        let project = Project::read(reader, &channel)?;
        answer::json(shown(&channel, app.view.discovery_state(&channel).as_ref(), project))
    })
    .await
}

/// End the search of the channel, also when the project has no such channel any more. The answer is the one of [`state`], also when
/// there was nothing to end. The search ends first and is recorded then: a full disk must not keep it going, so the answer has a
/// warning when the entry could not be written.
pub(super) async fn cancel(State(app): State<App>, Path(channel): Path<String>, act: Act) -> Answer {
    app.reader()?;
    let ended = act.engine().discovery_cancel(&channel, &act.actor.who).await;
    let answered = blocking("the end of the search", move || {
        let recorded = ended.as_ref().map_or(Ok(()), |run| {
            let (driver, range) = (&run.request.driver, run.request.range.to_string());
            act.record("discovery.cancel", &channel, json!({"driver": driver, "range": range, "asked": run.asked}))
        });
        let run = ended.or_else(|| act.engine().discovery_state(&channel));
        // a project that cannot be read is no reason to refuse: the search has ended
        let project = Project::read(app.reader()?, &channel).unwrap_or_default();
        let mut body = shown(&channel, run.as_ref(), project);
        if let Err(why) = recorded {
            body["warning"] = json!(format!("not written to the audit log: {why}"));
        }
        Ok::<_, Problem>(body)
    });
    answer::json(answered.await??)
}

// ---------------------------------------------------------------------------------------------- what is asked for

/// The body of a start, as it was sent.
struct Asked {
    driver: String,
    range: String,
    timeout_ms: Option<u64>,
}

impl Asked {
    fn of(body: &[u8]) -> Result<Self, Problem> {
        let mut fields = Fields::of(body)?;
        let (driver, range) = (fields.text("driver")?, fields.text("range")?);
        let timeout_ms = fields.take("timeout_ms", "a whole number of milliseconds", Value::as_u64)?;
        fields.end()?;
        Ok(Self { driver: required("driver", driver)?, range: required("range", range)?, timeout_ms })
    }

    /// What the engine is asked for, if each part of it can be done: 422 for what is wrong, 409 for a driver that cannot look for
    /// devices.
    fn request(self, channel: &str, who: String, engine: &dyn EngineView) -> Result<DiscoveryRequest, Problem> {
        let Self { driver, range, timeout_ms } = self;
        if driver_info(&driver).is_none() {
            return Err(Problem::invalid(&["body", "driver"], format!("unknown driver {driver:?}")));
        }
        let entries = engine.drivers();
        if !entries.iter().any(|entry| entry["name"] == driver.as_str() && entry["supports_discovery"] == true) {
            return Err(DiscoveryFailure::Unsupported(format!("{driver}: this driver cannot look for devices")).into());
        }
        let range = Range::parse(&range).map_err(|why| Problem::invalid(&["body", "range"], why))?;
        let timeout = discover::timeout(timeout_ms).map_err(|why| Problem::invalid(&["body", "timeout_ms"], why))?;
        Ok(DiscoveryRequest { channel: channel.into(), driver, range, timeout, who })
    }
}

// ------------------------------------------------------------------------------------------------ what is answered

/// What the project says about the devices that were found. The default is a project without devices.
#[derive(Default)]
struct Project {
    /// The names that are taken in the channel, in lower case.
    names: HashSet<String>,
    /// The id of the first device with a host. Blanks around a host do not count: a driver may take them off.
    hosts: HashMap<String, String>,
}

impl Project {
    fn read(reader: &ConfigReader, channel: &str) -> Result<Self, ReadError> {
        let mut project = Self::default();
        let text = |device: &Value, key: &str| device[key].as_str().unwrap_or_default().to_string();
        for device in reader.list_devices(Some(channel))?["devices"].as_array().into_iter().flatten() {
            project.names.insert(text(device, "name").to_lowercase());
        }
        for device in reader.list_devices(None)?["devices"].as_array().into_iter().flatten() {
            project.hosts.entry(text(device, "host").trim().into()).or_insert_with(|| text(device, "id"));
        }
        Ok(project)
    }
}

/// `None`: no search of this channel is known.
fn shown(channel: &str, run: Option<&DiscoveryRun>, project: Project) -> Value {
    let Some(run) = run else {
        return json!({"channel": channel, "state": "idle", "driver": null, "range": null, "started_at": null,
                      "elapsed_ms": 0, "addresses": 0, "asked": 0, "limit_reached": false, "error": null, "devices": []});
    };
    let (state, error) = match &run.state {
        DiscoveryState::Running => ("running", None),
        DiscoveryState::Done => ("done", None),
        DiscoveryState::Cancelled => ("cancelled", None),
        DiscoveryState::Failed(why) => ("failed", Some(why)),
    };
    let Project { names: mut taken, hosts } = project;
    let device = |device: &DiscoveredDevice| {
        let DiscoveredDevice { host, port, found } = device;
        let product = found.identity.get("product_name").and_then(Value::as_str).unwrap_or_default();
        json!({"host": host, "port": port, "driver": found.driver, "name": free_name(product, *host, &mut taken),
               "params": found.params, "hint": found.hint, "present": hosts.get(&host.to_string()),
               "identity": found.identity})
    };
    let devices: Vec<Value> = run.devices.iter().map(device).collect();
    let range = &run.request.range;
    json!({"channel": channel, "state": state, "driver": run.request.driver, "range": range.to_string(),
           "started_at": run.started_at.rfc3339(Digits::Secs),
           "elapsed_ms": run.elapsed.as_millis() as u64, "addresses": range.addresses().len(), "asked": run.asked,
           "limit_reached": range.limit_reached(), "error": error, "devices": devices})
}

/// A name for a new device that is not among `taken`, and is from now on: the first word of its product name and the last number of
/// its address, `1769-L33ER_12`. Whatever a device answers, the project can have it as a name: it has only letters, digits, `-` and
/// `_` of ASCII, and never begins with `_`, which is reserved.
fn free_name(product: &str, host: Ipv4Addr, taken: &mut HashSet<String>) -> String {
    let word = product.trim().split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or_default();
    let word: String = word.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).collect();
    let word = match word.trim_start_matches(['-', '_']) {
        "" => "device",
        word => word,
    };
    let first = format!("{word}_{}", host.octets()[3]);
    let mut name = first.clone();
    let mut number = 1;
    while !taken.insert(name.to_lowercase()) {
        number += 1;
        name = format!("{first}_{number}");
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The name for a device at 192.0.2.12 in a channel without devices.
    fn name(product: &str) -> String {
        free_name(product, Ipv4Addr::new(192, 0, 2, 12), &mut HashSet::new())
    }

    #[test]
    fn a_name_is_the_first_word_of_the_product_and_the_last_number_of_the_address() {
        for (product, expected) in [
            ("1769-L33ER/A LOGIX5333", "1769-L33ER_12"),
            ("PowerFlex 525", "PowerFlex_12"),
            ("  Stratix 5700 ", "Stratix_12"),
            ("Panel_7\tHMI", "Panel_7_12"),
            ("Größe-3", "Gre-3_12"),
            ("a.b\"c#d%e", "abcde_12"),
        ] {
            assert_eq!(name(product), expected, "{product:?}");
        }
    }

    #[test]
    fn a_product_name_without_a_usable_word_gives_the_name_device() {
        for product in ["", "   ", "...", "-_-", "_", "/A 5", "Насос 5", "\u{0}"] {
            assert_eq!(name(product), "device_12", "{product:?}");
        }
    }

    #[test]
    fn a_name_never_begins_with_an_underscore() {
        assert_eq!(name("_System"), "System_12");
        assert_eq!(name("-_x"), "x_12");
        assert_eq!(name(".._x"), "x_12", "nor after the other signs have gone");
    }

    #[test]
    fn a_name_that_is_taken_gets_a_number_whatever_its_case() {
        let mut taken = HashSet::from(["pump_12".to_string(), "pump_12_2".to_string()]);
        let mut next = |product| free_name(product, Ipv4Addr::new(192, 0, 2, 12), &mut taken);
        assert_eq!(next("PUMP 1"), "PUMP_12_3");
        assert_eq!(next("Pump 2"), "Pump_12_4");
        assert_eq!(next("Fan"), "Fan_12");
        assert_eq!(next("fan"), "fan_12_2");
    }
}
