//! The MQTT messages of the alarms (`docs/spec/alarms.md` section 9): the envelope of the SubDevice JSON payload
//! (`SubDeviceId`, `FirmVersion`, `Env`, `isSecure`, `DateTime` in `payload.timezone`) around the alarms of one device.

use opentag_core::time::{Timestamp, Zone};
use serde_json::Value as Json;

use opentag_core::config::alarms::split_tag_path;
use opentag_core::config::{slug, Device, PayloadCfg};
use opentag_core::pyfmt::{write_json_opt_str, write_json_str};
use opentag_core::value::Value;
use opentag_core::FIRM_VERSION;
use opentag_north::payload::{clean_value, format_datetime, write_value};

use crate::record::{HistoryRow, Record};

/// `<prefix>/<slug(channel)>/<slug(device)>/alarms/<leaf>`; `device` is `Channel/Device`.
pub fn topic(device: &str, prefix: &str, leaf: &str) -> String {
    let (channel, name) = device.split_once('/').unwrap_or((device, ""));
    format!("{prefix}/{}/{}/alarms/{leaf}", slug(channel), slug(name))
}

/// What every message of one device carries.
pub struct Envelope<'a> {
    /// `None`: the device is no longer in the running configuration.
    pub device: Option<&'a Device>,
    pub cfg: &'a PayloadCfg,
    pub secure: bool,
}

impl Envelope<'_> {
    fn time(&self, ts: Timestamp) -> String {
        // the zone was checked when the node settings were loaded
        format_datetime(ts, &self.cfg.timezone).unwrap_or_else(|_| Zone::UTC.at(ts).date_time())
    }

    fn open(&self, out: &mut String) {
        let publish = self.device.map(|d| &d.publish);
        out.push_str("{\"SubDeviceId\":");
        write_json_opt_str(out, publish.and_then(|p| p.sub_device_id.as_deref()));
        out.push_str(",\"FirmVersion\":");
        write_json_str(out, FIRM_VERSION);
        out.push_str(",\"Env\":");
        write_json_str(out, publish.map_or("prod", |p| p.env.as_str()));
        out.push_str(",\"isSecure\":");
        out.push_str(if self.secure { "true" } else { "false" });
    }

    fn close(&self, mut out: String, at: Timestamp) -> Vec<u8> {
        out.push_str(",\"DateTime\":");
        write_json_str(&mut out, &self.time(at));
        out.push('}');
        out.into_bytes()
    }

    /// The fields of one condition, without the braces.
    fn alarm(&self, out: &mut String, r: &Record) {
        let stamp = |out: &mut String, t: Option<&str>| {
            let local = t.and_then(|t| Timestamp::parse(t).ok()).map(|t| self.time(t));
            write_json_opt_str(out, local.as_deref());
        };
        out.push_str("\"Id\":");
        write_json_str(out, &r.key);
        out.push_str(",\"Tag\":");
        write_json_str(out, split_tag_path(&r.tag).map_or(r.tag.as_str(), |(_, tag)| tag));
        out.push_str(",\"Condition\":");
        write_json_str(out, r.condition.as_str());
        out.push_str(",\"State\":");
        write_json_str(out, r.state.as_str());
        out.push_str(&format!(",\"Severity\":{}", r.severity));
        out.push_str(",\"Message\":");
        write_json_str(out, &r.message);
        out.push_str(",\"Value\":");
        match value(&r.value).and_then(|v| clean_value(Some(&v), self.cfg.float_decimals)) {
            Some(v) => write_value(out, &v),
            None => out.push_str("null"),
        }
        out.push_str(",\"Quality\":");
        write_json_str(out, &r.quality);
        out.push_str(&format!(",\"Occurrence\":{}", r.occurrence));
        out.push_str(",\"ActiveSince\":");
        stamp(out, r.active_since.as_deref());
        out.push_str(",\"ClearedAt\":");
        stamp(out, r.cleared_at.as_deref());
        out.push_str(",\"AckBy\":");
        write_json_opt_str(out, r.ack_by.as_deref());
        out.push_str(",\"AckTime\":");
        stamp(out, r.ack_at.as_deref());
    }

    /// The `"Alarms"` list of the state message, highest severity first. Without the envelope: the caller compares it
    /// to know whether anything changed.
    pub fn list(&self, records: &[&Record]) -> String {
        let mut sorted = records.to_vec();
        sorted.sort_by(|a, b| b.severity.cmp(&a.severity).then_with(|| a.key.cmp(&b.key)));
        let mut out = String::from("[");
        for (i, r) in sorted.iter().enumerate() {
            out.push_str(if i == 0 { "{" } else { ",{" });
            self.alarm(&mut out, r);
            out.push('}');
        }
        out.push(']');
        out
    }

    /// The retained state message; `list` is [`Envelope::list`].
    pub fn state(&self, list: &str, now: Timestamp) -> Vec<u8> {
        let mut out = String::new();
        self.open(&mut out);
        out.push_str(",\"Alarms\":");
        out.push_str(list);
        self.close(out, now)
    }

    /// One event message; its `DateTime` is the time of the change.
    pub fn event(&self, row: &HistoryRow, now: Timestamp) -> Vec<u8> {
        let mut out = String::new();
        self.open(&mut out);
        out.push_str(",\"Alarm\":{");
        self.alarm(&mut out, &row.record);
        out.push_str(",\"Event\":");
        write_json_str(&mut out, row.event.as_str());
        out.push_str(&format!(",\"Seq\":{}}}", row.seq));
        let at = Timestamp::parse(&row.record.last_change).unwrap_or(now);
        self.close(out, at)
    }
}

/// The stored value back as a tag value.
fn value(v: &Json) -> Option<Value> {
    Some(match v {
        Json::Null | Json::Object(_) => return None,
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => Value::Int(i),
            (None, Some(u)) => Value::UInt(u),
            _ => Value::Float(n.as_f64()?),
        },
        Json::String(s) => Value::Str(s.clone()),
        Json::Array(a) => Value::List(a.iter().map(value).collect::<Option<_>>()?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::{AlarmState, Event};
    use opentag_core::config::alarms::ConditionKind;
    use opentag_core::config::PublishCfg;

    fn record() -> Record {
        Record {
            key: "tank1-level:hi".into(),
            alarm: "tank1-level".into(),
            condition: ConditionKind::Hi,
            tag: "Plant A/PLC1/LEVEL".into(),
            state: AlarmState::Active,
            severity: 600,
            message: "Tank 1 level high".into(),
            value: serde_json::json!(86.400001),
            quality: "good".into(),
            occurrence: 3,
            active_since: Some("2026-12-03T10:15:00.123Z".into()),
            cleared_at: None,
            ack_by: None,
            ack_at: None,
            comment: None,
            last_change: "2026-12-03T10:15:00.123Z".into(),
        }
    }

    fn device() -> Device {
        let mut d = Device::new("Plant A/PLC1", "Plant A", "PLC1", "simulator", "192.0.2.1", 1, vec![]);
        d.publish = PublishCfg { sub_device_id: Some("SUB_PLC1".into()), ..Default::default() };
        d
    }

    #[test]
    fn the_messages_are_those_of_the_spec() {
        let cfg = PayloadCfg::default(); // Asia/Kolkata
        let d = device();
        let env = Envelope { device: Some(&d), cfg: &cfg, secure: false };
        let now = Timestamp::utc(2026, 12, 3, 10, 15, 0).unwrap();
        let r = record();
        let alarm = concat!(
            r#""Id":"tank1-level:hi","Tag":"LEVEL","Condition":"hi","State":"active","Severity":600,"#,
            r#""Message":"Tank 1 level high","Value":86.4,"Quality":"good","Occurrence":3,"#,
            r#""ActiveSince":"2026-12-03 15:45:00","ClearedAt":null,"AckBy":null,"AckTime":null"#
        );
        let head =
            format!(r#"{{"SubDeviceId":"SUB_PLC1","FirmVersion":"{FIRM_VERSION}","Env":"prod","isSecure":false"#);
        let state = String::from_utf8(env.state(&env.list(&[&r]), now)).unwrap();
        assert_eq!(state, format!(r#"{head},"Alarms":[{{{alarm}}}],"DateTime":"2026-12-03 15:45:00"}}"#));
        let row = HistoryRow { seq: 42, event: Event::Activated, who: None, record: r };
        let event = String::from_utf8(env.event(&row, now)).unwrap();
        assert_eq!(
            event,
            format!(r#"{head},"Alarm":{{{alarm},"Event":"activated","Seq":42}},"DateTime":"2026-12-03 15:45:00"}}"#)
        );
        serde_json::from_str::<Json>(&event).unwrap();
        assert_eq!(env.list(&[]), "[]");
    }

    #[test]
    fn a_device_that_is_gone_still_gets_a_message_and_topics_are_slugs() {
        let cfg = PayloadCfg::default();
        let env = Envelope { device: None, cfg: &cfg, secure: true };
        let body: Json = serde_json::from_slice(&env.state("[]", Timestamp::now())).unwrap();
        assert_eq!((body["SubDeviceId"].clone(), body["isSecure"].clone()), (Json::Null, Json::Bool(true)));
        assert_eq!(topic("Plant A/PLC 1", "opentag", "state"), "opentag/plant_a/plc_1/alarms/state");
    }
}
