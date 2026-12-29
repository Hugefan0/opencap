//! `copy_of`: a built-in output as an ordinary stream that can be edited (RFC 0006 §8, D-812 to D-816).
//!
//! [`plan`] is a pure function of the configuration. A stream has one trigger and one shape, a device of the MQTT output has
//! publishing settings of its own, so the devices that send in the same way are one [`Part`], and each part is one stream. What
//! the stream does not do as the original does is said in [`Part::differences`]; a device that cannot be copied is left out
//! by name. `tests/copy_golden.rs` compares the messages of both on the fixtures of the payloads.
//!
//! The shape is a script in plain JavaScript, because it is there to be read and changed: it makes the object of the message
//! and does not repeat the original's bytes.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use opentag_core::config::streams::{
    Align, ConnectionCfg, Deadband, DeliverySpec, FramePer, MqttConnection, MqttSink, Per, QualityFilter, SelectSpec,
    ShapeSpec, SinkSpec, StreamSpec, TriggerSpec,
};
use opentag_core::config::{
    default_topic, DType, Device, LoadedConfig, MqttCfg, PayloadCfg, PublishFormat, PublishMode,
};
use opentag_core::FIRM_VERSION;
use serde_json::{json, Value as Json};

use crate::shape::{check_target, TargetKind};

/// The MQTT output of the node, as `_status` calls it.
pub const DEFAULT: &str = "_default";
/// The Sparkplug B output.
pub const SPARKPLUG: &str = "_sparkplug";

/// The devices of one stream at most, and the bytes of the table of them in its script (a script has 64 KiB).
const MAX_DEVICES: usize = 500;
const MAX_TABLE: usize = 48 * 1024;
/// The periods a trigger takes.
const PERIOD_MS: std::ops::RangeInclusive<i64> = 50..=7 * 86_400_000;
/// From this many tags on a device's message can come near the limits of a script.
const MANY_TAGS: usize = 1000;

/// Why there is no copy. `field` is what of the request it is about.
#[derive(Debug, Clone, PartialEq)]
pub struct Refused {
    pub field: &'static str,
    pub why: String,
}

fn refused<T>(field: &'static str, why: impl Into<String>) -> Result<T, Refused> {
    Err(Refused { field, why: why.into() })
}

/// Something the copy does not do as the original does. `code` is for programs, `text` for people.
#[derive(Debug, Clone, PartialEq)]
pub struct Difference {
    pub code: &'static str,
    pub text: String,
}

/// Devices that send in the same way, as one stream.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    /// Their ids, in the order of the project.
    pub devices: Vec<String>,
    /// The stream: disabled, with an id nobody has.
    pub stream: StreamSpec,
    pub differences: Vec<Difference>,
}

/// The connection the copy sends over: one the node has, or a new one with the address and the login of the original.
#[derive(Debug, Clone, PartialEq)]
pub struct Over {
    pub name: String,
    pub new: Option<ConnectionCfg>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub over: Over,
    pub parts: Vec<Part>,
    /// The devices that are in no part, and why.
    pub left_out: Vec<(String, String)>,
}

impl Plan {
    /// The part the request means: the one with this device, or the only one.
    pub fn part(&self, device: Option<&str>) -> Result<&Part, Refused> {
        if let Some(id) = device {
            if let Some((_, why)) = self.left_out.iter().find(|(left, _)| left == id) {
                return refused("device", format!("{id}: {why}"));
            }
            let part = self.parts.iter().find(|part| part.devices.iter().any(|d| d == id));
            return part.ok_or_else(|| Refused {
                field: "device",
                why: format!("{id:?} is no device of the built-in MQTT output"),
            });
        }
        match &self.parts[..] {
            [part] => Ok(part),
            [] => refused(
                "copy_of",
                match self.left_out.first() {
                    Some((id, why)) => format!("none of its devices can be copied; {id}: {why}"),
                    None => "the built-in MQTT output sends no device, so there is nothing to copy".into(),
                },
            ),
            parts => {
                let first: Vec<String> = parts.iter().map(|p| format!("{:?}", p.devices[0])).collect();
                refused(
                    "device",
                    format!(
                        "the devices send in {} different ways, and a stream has one: name a device in \"device\" to copy \
                         those that send as it does (one of each: {})",
                        parts.len(),
                        first.join(", ")
                    ),
                )
            }
        }
    }
}

/// Is there a built-in output of this name that a stream can copy?
pub fn check_source(id: &str) -> Result<(), Refused> {
    match id {
        DEFAULT => Ok(()),
        SPARKPLUG => refused(
            "copy_of",
            "Sparkplug B cannot be copied into a stream: births, deaths, sequence numbers, aliases and the answers to its \
             host application belong to one session of the whole node, and a stream has none of them. Its settings are in \
             `sparkplug` of node.yaml",
        ),
        other => refused(
            "copy_of",
            format!("{other:?} is not a built-in output; {DEFAULT:?} is the one that can be copied (a stream is copied by posting what GET answers under another id)"),
        ),
    }
}

/// The streams that do what the MQTT output does with the configuration `loaded`. `connection`: the one to send over.
pub fn plan(loaded: &LoadedConfig, connection: Option<&str>) -> Result<Plan, Refused> {
    let node = &loaded.poller;
    if node.payload.float_decimals < 0 {
        return refused("copy_of", "payload.float_decimals is negative, which the script of a stream cannot do");
    }
    let over = over(loaded, connection)?;
    let mut left_out = Vec::new();
    let mut groups: Vec<(Way, Vec<&Device>)> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut table = Vec::new();
    for device in loaded.channels.iter().filter(|c| c.enabled).flat_map(|c| &c.devices).filter(|d| d.enabled) {
        if let Some(why) = cannot_copy(device, &node.mqtt) {
            left_out.push((device.id.clone(), why));
            continue;
        }
        let way = Way::of(device);
        let bytes = device_line(device, &node.mqtt).len();
        let key = format!("{way:?}");
        match at.get(&key).copied().filter(|i| groups[*i].1.len() < MAX_DEVICES && table[*i] + bytes <= MAX_TABLE) {
            Some(i) => {
                groups[i].1.push(device);
                table[i] += bytes;
            }
            None => {
                at.insert(key, groups.len());
                groups.push((way, vec![device]));
                table.push(bytes);
            }
        }
    }
    let mut taken: HashSet<String> = loaded.streams.iter().map(|s| s.id.clone()).collect();
    let of = groups.len();
    let part = |(i, (way, devices)): (usize, (Way, Vec<&Device>))| {
        let id = (1..).map(|n| if n == 1 { "mqtt-copy".to_string() } else { format!("mqtt-copy-{n}") });
        let id = id.into_iter().find(|id| !taken.contains(id)).expect("there is always another number");
        taken.insert(id.clone());
        let name = "Copy of the built-in MQTT output";
        let name = if of > 1 { format!("{name} ({} of {of})", i + 1) } else { name.to_string() };
        Part {
            devices: devices.iter().map(|d| d.id.clone()).collect(),
            stream: stream(loaded, &over, id, name, &way, &devices),
            differences: differences(loaded, &over, &way, &devices),
        }
    };
    let parts = groups.into_iter().enumerate().map(part).collect();
    Ok(Plan { over, parts, left_out })
}

// ------------------------------------------------------------------------------------------------- the connection

fn over(loaded: &LoadedConfig, asked: Option<&str>) -> Result<Over, Refused> {
    let node = &loaded.poller;
    let to = &node.mqtt;
    if let Some(name) = asked {
        return match node.connections.get(name) {
            Some(ConnectionCfg::Mqtt(_)) => Ok(Over { name: name.into(), new: None }),
            Some(other) => {
                refused("connection", format!("{name:?} is a {} connection, the copy needs an mqtt one", other.kind()))
            }
            None => refused("connection", format!("no connection named {name:?} in node.yaml")),
        };
    }
    let username = to.username.clone().filter(|u| !u.is_empty());
    let same = |c: &MqttConnection| {
        c.host.eq_ignore_ascii_case(&to.host)
            && i64::from(c.port) == to.port
            && c.tls == to.tls
            && c.username.as_ref().filter(|u| !u.is_empty()) == username.as_ref()
    };
    let known = node.connections.iter().find(|(_, c)| matches!(c, ConnectionCfg::Mqtt(c) if same(c)));
    if let Some((name, _)) = known {
        return Ok(Over { name: name.clone(), new: None });
    }
    if to.tls && to.ca_file.is_some() {
        return refused(
            "connection",
            "the built-in output checks its broker with the certificate authority of mqtt.ca_file, and an MQTT connection of \
             the streams knows only the public ones: no connection was made. Name one that reaches the broker in \"connection\"",
        );
    }
    let Ok(port) = u16::try_from(to.port) else {
        return refused("connection", format!("mqtt.port {} is not a port", to.port));
    };
    let own_id = to.client_id.clone().unwrap_or_else(|| node.instance.clone());
    let names = (1..).map(|n| if n == 1 { "mqtt".to_string() } else { format!("mqtt-{n}") });
    let free = |name: &String| !node.connections.contains_key(name) && format!("{}-{name}", node.instance) != own_id;
    let name = names.into_iter().find(free).expect("there is always another number");
    // the name of the variable goes along, never what is in it
    let password_env = username.is_some().then(|| to.password_env.clone()).flatten();
    let new = MqttConnection { host: to.host.clone(), port, tls: to.tls, username, password_env, client_id: None };
    Ok(Over { name, new: Some(ConnectionCfg::Mqtt(new)) })
}

// ---------------------------------------------------------------------------------------------------- the devices

/// What a stream has one of, and a device of the MQTT output its own.
#[derive(Debug, Clone, PartialEq)]
struct Way {
    format: PublishFormat,
    system: bool,
    when: When,
}

#[derive(Debug, Clone, PartialEq)]
enum When {
    Every(i64),
    Change { deadband: f64, heartbeat_ms: i64 },
}

impl Way {
    fn of(device: &Device) -> Self {
        let p = &device.publish;
        // the publisher does not go below the floor either
        let period = |ms: i64| ms.max(*PERIOD_MS.start());
        Self {
            format: p.format,
            // the IoT Gateway message has no system tags whatever the setting says
            system: p.include_system_tags && p.format == PublishFormat::SubdeviceJson,
            when: match p.mode {
                PublishMode::Interval => When::Every(period(p.interval_ms)),
                PublishMode::OnChange => When::Change { deadband: p.deadband, heartbeat_ms: period(p.heartbeat_ms) },
            },
        }
    }

    fn iotgw(&self) -> bool {
        self.format == PublishFormat::IotgwJson
    }
}

/// Why a stream cannot send this device as the MQTT output does.
fn cannot_copy(device: &Device, mqtt: &MqttCfg) -> Option<String> {
    let p = &device.publish;
    if !p.enabled {
        return Some("the built-in output does not send it (publish.enabled is false)".into());
    }
    if device.id.contains(['*', '?']) {
        return Some("its name has a '*' or '?', which would select other devices too".into());
    }
    if let Err(why) = check_target(TargetKind::Topic, &topic_of(device, mqtt)) {
        return Some(format!("a stream cannot send to its topic {:?}: {why}", topic_of(device, mqtt)));
    }
    let too_long = |what: &str, ms: i64| {
        (ms > *PERIOD_MS.end()).then(|| format!("publish.{what} is {ms} ms, and a stream waits 7 days at most"))
    };
    match p.mode {
        PublishMode::Interval => too_long("interval_ms", p.interval_ms),
        PublishMode::OnChange if !p.deadband.is_finite() || p.deadband < 0.0 => {
            Some(format!("publish.deadband is {}, and a stream takes 0 or more", p.deadband))
        }
        PublishMode::OnChange => too_long("heartbeat_ms", p.heartbeat_ms),
    }
}

fn topic_of(device: &Device, mqtt: &MqttCfg) -> String {
    device.publish.topic.clone().unwrap_or_else(|| default_topic(device, &mqtt.topic_prefix))
}

/// The topic somebody gave the device, `None` for the one that is made of its names.
fn own_topic(device: &Device, mqtt: &MqttCfg) -> Option<String> {
    let topic = topic_of(device, mqtt);
    (topic != default_topic(device, &mqtt.topic_prefix)).then_some(topic)
}

// ---------------------------------------------------------------------------------------------------- the stream

fn stream(loaded: &LoadedConfig, over: &Over, id: String, name: String, way: &Way, devices: &[&Device]) -> StreamSpec {
    let node = &loaded.poller;
    // one device with a topic of its own: it can stand where a stream has its topic
    let only = match devices {
        [one] => own_topic(one, &node.mqtt).filter(|topic| !topic.contains("{{") && !topic.contains("}}")),
        _ => None,
    };
    let in_table = only.is_none();
    let topic = only.unwrap_or_else(|| {
        format!("{}/{{{{channel | topic_level}}}}/{{{{device | topic_level}}}}/data", node.mqtt.topic_prefix)
    });
    StreamSpec {
        id,
        name: Some(name),
        enabled: false,
        select: SelectSpec {
            include: devices.iter().map(|d| format!("device:{}", d.id)).collect(),
            exclude: Vec::new(),
            system: way.system,
            quality: QualityFilter::Any,
        },
        trigger: match way.when {
            When::Every(every_ms) => {
                TriggerSpec::Interval { every_ms, align: Align::None, offset_ms: 0, per: FramePer::Device }
            }
            When::Change { deadband, heartbeat_ms } => TriggerSpec::OnChange {
                deadband: (deadband > 0.0).then_some(Deadband::Absolute(deadband)),
                per: Per::Device,
                heartbeat_ms: Some(heartbeat_ms),
            },
        },
        shape: ShapeSpec::Script {
            file: None,
            source: Some(script(&node.payload, &node.mqtt, tls_of(loaded, over), way, devices, in_table)),
            persist: false,
        },
        sink: SinkSpec::Mqtt(MqttSink {
            connection: over.name.clone(),
            topic,
            qos: u8::try_from(node.mqtt.qos).unwrap_or(1),
            retain: false,
        }),
        delivery: DeliverySpec { max_bytes: queue_bytes(node.saf.max_bytes), ..DeliverySpec::default() },
    }
}

/// The size of the original's queue, as far as a stream can have it.
fn queue_bytes(bytes: i64) -> i64 {
    bytes.clamp(1 << 20, 1 << 40)
}

fn tls_of(loaded: &LoadedConfig, over: &Over) -> bool {
    match over.new.as_ref().or_else(|| loaded.poller.connections.get(&over.name)) {
        Some(ConnectionCfg::Mqtt(c)) => c.tls,
        _ => false,
    }
}

/// A line of the table of the script.
fn device_line(device: &Device, mqtt: &MqttCfg) -> String {
    let p = &device.publish;
    let mut line = format!("  {}: {{ id: {}, env: {}", json!(device.id), json!(p.sub_device_id), json!(p.env));
    if let Some(topic) = own_topic(device, mqtt) {
        let _ = write!(line, ", topic: {}", json!(topic));
    }
    line + " },\n"
}

fn script(payload: &PayloadCfg, mqtt: &MqttCfg, tls: bool, way: &Way, devices: &[&Device], in_table: bool) -> String {
    let has_topics = in_table && devices.iter().any(|d| own_topic(d, mqtt).is_some());
    let topics: String = devices
        .iter()
        .filter_map(|d| Some(format!("  {}: {},\n", json!(d.id), json!(own_topic(d, mqtt)?))))
        .filter(|_| has_topics)
        .collect();
    let rounding = format!(
        "// Floats are rounded to this many decimals (payload.float_decimals).\nconst DECIMALS = {};\n",
        payload.float_decimals.min(100)
    );
    const CLEAN: &str = r#"
// A value as it is sent: floats rounded, null for one that cannot be sent.
function clean(v) {
  if (Array.isArray(v)) {
    const items = v.map(clean);
    return items.includes(null) ? null : items;
  }
  return typeof v === "number" && !Number.isInteger(v) ? Number(v.toFixed(DECIMALS)) : v;
}
"#;
    if way.iotgw() {
        let mut out = String::from(
            "// A copy of the built-in MQTT output (IoT Gateway JSON). It is yours to change: the original does not follow, and the\n\
             // copy does not follow the original. Each call makes the message of one device (the trigger is per device).\n\n",
        );
        out.push_str(&rounding);
        if has_topics {
            let _ = write!(
                out,
                "\n// The devices with a topic of their own. The others send to the topic of the stream.\nconst TOPICS = {{\n{topics}}};\n"
            );
        }
        out.push_str(CLEAN);
        out.push_str(
            r#"
export default function (frame, ctx) {
  // a device that has never been read sends nothing
  if (frame.samples.every((s) => s.value === null && s.quality !== "good")) return null;
  const timestamp = ctx.now.getTime();
  const values = frame.samples.map((s) => {
    const v = clean(s.value);
    const read = s.value !== null || s.quality === "good";
    return { id: s.channel + "." + s.device + "." + s.tag, v, q: s.quality === "good" && v !== null, t: read ? Date.parse(s.ts) : timestamp };
  });
"#,
        );
        out.push_str(if has_topics {
            "  const { channel, device } = frame.samples[0];\n  return { payload: { timestamp, values }, topic: TOPICS[channel + \"/\" + device] };\n}\n"
        } else {
            "  return { payload: { timestamp, values } };\n}\n"
        });
        return out;
    }
    let mut out = String::from(
        "// A copy of the built-in MQTT output (SubDevice JSON). It is yours to change: the original does not follow, and the\n\
         // copy does not follow the original. Each call makes the message of one device (the trigger is per device).\n\n",
    );
    let _ = writeln!(
        out,
        "// What each device sends about itself.{}",
        if has_topics { " One with a topic sends there, the others to the topic of the stream." } else { "" }
    );
    out.push_str("const DEVICES = {\n");
    for device in devices {
        if has_topics {
            out.push_str(&device_line(device, mqtt));
        } else {
            let p = &device.publish;
            let _ =
                writeln!(out, "  {}: {{ id: {}, env: {} }},", json!(device.id), json!(p.sub_device_id), json!(p.env));
        }
    }
    out.push_str("};\n");
    out.push_str(&rounding);
    let _ = write!(
        out,
        "// The time zone of DateTime (payload.timezone).\nconst ZONE = {};\nconst FIRM_VERSION = {};\n// Is the connection to the broker encrypted?\nconst IS_SECURE = {tls};\n",
        json!(payload.timezone),
        json!(FIRM_VERSION),
    );
    out.push_str(CLEAN);
    out.push_str("\nexport default function (frame, ctx) {\n");
    out.push_str(if way.system {
        r#"  // _System.* and _Statistics.* go last, as they are, and say nothing about the quality of the message
  const isSystem = (s) => s.tag.startsWith("_System.") || s.tag.startsWith("_Statistics.");
  const samples = frame.samples.filter((s) => !isSystem(s));
"#
    } else {
        "  const samples = frame.samples;\n"
    });
    out.push_str(
        r#"  // a device that has never been read sends nothing
  if (samples.every((s) => s.value === null && s.quality !== "good")) return null;
  const { channel, device } = samples[0];
  const about = DEVICES[channel + "/" + device] || { id: null, env: "prod" };
  const data = Object.create(null);
  const bad = [];
  let newest = "";
  for (const s of samples) {
    const v = s.quality === "good" ? clean(s.value) : null;
    if (v === null) {
      bad.push(s.tag);
      continue;
    }
    data[s.tag] = v;
    if (s.ts > newest) newest = s.ts;
  }
"#,
    );
    if way.system {
        out.push_str("  for (const s of frame.samples.filter(isSystem)) data[s.tag] = s.value;\n");
    }
    out.push_str(
        r#"  const payload = {
    SubDeviceId: about.id,
    FirmVersion: FIRM_VERSION,
    Env: about.env,
    isSecure: IS_SECURE,
    DataValid: bad.length === 0,
    Data: data,
    DateTime: ctx.time.local(newest || frame.at, ZONE).slice(0, 19).replace("T", " "),
  };
"#,
    );
    if payload.bad_tags_field {
        out.push_str("  if (bad.length) payload.BadTags = bad.sort();\n");
    }
    out.push_str(if has_topics {
        "  return { payload, topic: about.topic };\n}\n"
    } else {
        "  return { payload };\n}\n"
    });
    out
}

// ----------------------------------------------------------------------------------------------- the differences

fn differences(loaded: &LoadedConfig, over: &Over, way: &Way, devices: &[&Device]) -> Vec<Difference> {
    let node = &loaded.poller;
    let mut out = Vec::new();
    let mut say = |code: &'static str, text: String| out.push(Difference { code, text });
    let tags = || devices.iter().flat_map(|d| d.tags.iter().filter(|t| t.enabled));
    let sent_as = |of: &[DType]| tags().any(|t| of.contains(&t.scale_dtype().unwrap_or(t.dtype)));

    // the message
    if sent_as(&[DType::Float32, DType::Float64]) {
        say(
            "number_text",
            "A float is written as JavaScript writes it: 5 where the original has 5.0, 10000000000000000 where it has 1e+16. \
             The numbers are the same."
                .into(),
        );
        say(
            "rounding_ties",
            format!(
                "A float exactly half way between two numbers of {} decimals is rounded away from zero; the original rounds it \
                 to the even digit (with 2 decimals 0.125 becomes 0.13 and not 0.12).",
                node.payload.float_decimals
            ),
        );
    }
    if sent_as(&[DType::Int64, DType::Uint64]) {
        say(
            "large_integers",
            "A 64-bit integer above 9007199254740992 (2^53) loses its last digits in the script; the original sends all of them."
                .into(),
        );
    }
    let is_number = |name: &str| name == "0" || (!name.starts_with('0') && name.bytes().all(|b| b.is_ascii_digit()));
    if !way.iotgw() && tags().any(|t| is_number(&t.name)) {
        say("number_names", "Tags whose name is a number come first in Data, by their number.".into());
    }
    let has = |range: std::ops::RangeInclusive<char>| tags().any(|t| t.name.chars().any(|c| range.contains(&c)));
    if !way.iotgw() && node.payload.bad_tags_field && has('\u{e000}'..='\u{ffff}') && has('\u{10000}'..=char::MAX) {
        say(
            "bad_tags_order",
            "Names with rare characters (such as emoji) can come in another order in BadTags.".into(),
        );
    }
    if sent_as(&[DType::Float32, DType::Float64]) {
        let time = if way.iotgw() { " Its t is the time of the message, not that of the value." } else { "" };
        say(
            "not_a_number",
            format!(
                "A bad tag whose last value was not a number (NaN or infinite) counts as never read, and a device with only \
                 such tags sends nothing.{time}"
            ),
        );
    }
    if way.system {
        say("system_order", "The _System and _Statistics tags in Data are sorted by name.".into());
    }
    say(
        "fixed_settings",
        if way.iotgw() {
            "The number of decimals and the topics are written into the stream as they are now. Later changes of the devices' \
             and the node's settings do not reach the copy."
        } else {
            "SubDeviceId, Env, FirmVersion, isSecure, the decimals, the time zone and the topics are written into the stream \
             as they are now. Later changes of the devices' and the node's settings, and a new version, do not reach the copy."
        }
        .into(),
    );

    // which devices
    say(
        "devices",
        format!(
            "The copy sends the {} device(s) that are listed. A device that is added later is not in it.",
            devices.len()
        ),
    );
    if !loaded.derived.is_empty() {
        say(
            "derived_tags",
            "The devices of the derived tags, which the original sends too, are not in the copy.".into(),
        );
    }
    say(
        "status",
        "Only the data messages are copied. The status message of each device and the online/offline message of the node stay \
         with the original, which goes on sending them when the data message of a device is switched off."
            .into(),
    );

    // when
    if let When::Change { .. } = way.when {
        say(
            "more_changes",
            format!(
                "The copy looks at values before they are rounded: it also sends for a change that {} decimals do not show, and \
                 when one kind of bad quality becomes another. Changes within 50 ms go out as one message.",
                node.payload.float_decimals
            ),
        );
        say(
            "first_message",
            "After a start or a reload the copy sends a device when one of its tags is read or changes, at the latest with the \
             heartbeat; the original sends every device at once."
                .into(),
        );
        say(
            "overload",
            "When the node cannot keep up with the changes, the copy sends one extra message for every device.".into(),
        );
    }

    // how it gets there
    let mut own = format!(
        "The copy has its own login to the broker (connection {:?}, with a client id of its own) and its own queue of {} MiB for \
         an outage. What waits in the queue of the original stays there, and the order between the two is not kept.",
        over.name,
        queue_bytes(node.saf.max_bytes) >> 20
    );
    let usual = MqttCfg::default();
    if (node.mqtt.keepalive_s, node.mqtt.max_inflight) != (usual.keepalive_s, usual.max_inflight) {
        let _ = write!(
            own,
            " A stream has no mqtt.keepalive_s and mqtt.max_inflight: it uses {} s and {}.",
            usual.keepalive_s, usual.max_inflight
        );
    }
    say("delivery", own);
    let most = devices.iter().map(|d| d.tags.iter().filter(|t| t.enabled).count()).max().unwrap_or(0);
    if most >= MANY_TAGS {
        let limits = &node.streams.script;
        say(
            "script_limits",
            format!(
                "A device here has {most} tags. A script may take {} ms and make {} KiB for one message (streams.script in \
                 node.yaml); a message over a limit is not sent, and is counted as an error of the stream.",
                limits.wall_ms,
                limits.output_max_bytes / 1024
            ),
        );
    }
    out
}

/// The plan as the API answers it.
pub fn to_json(plan: &Plan) -> Json {
    let parts: Vec<Json> = plan.parts.iter().map(part_json).collect();
    json!({"copy_of": DEFAULT, "connection": over_json(&plan.over), "parts": parts, "left_out": left_out_json(plan)})
}

/// A part: its devices, its stream, what is different.
pub fn part_json(part: &Part) -> Json {
    json!({"devices": part.devices, "stream": part.stream, "differences": differences_json(part)})
}

pub fn differences_json(part: &Part) -> Json {
    part.differences.iter().map(|d| json!({"code": d.code, "text": d.text})).collect()
}

/// The connection; of its settings only the address, as everywhere.
pub fn over_json(over: &Over) -> Json {
    json!({"name": over.name, "new": over.new.is_some(), "address": over.new.as_ref().map(ConnectionCfg::address)})
}

pub fn left_out_json(plan: &Plan) -> Json {
    plan.left_out.iter().map(|(device, why)| json!({"device": device, "why": why})).collect()
}
