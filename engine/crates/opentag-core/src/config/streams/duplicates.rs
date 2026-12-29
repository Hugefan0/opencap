//! A stream that sends where the MQTT output of the node sends already (D-812): every subscriber gets both messages. That is
//! somebody's choice, so it is a warning of the load, which every edit that switches such a stream on answers with too.
//!
//! What a topic becomes is known before the stream runs for a topic without holes, for one that is made of the names of the
//! channel and the device (as [`default_topic`](crate::config::default_topic) is), and for one that a script of the stream
//! has as a text. A topic made in another way is not judged.

use super::{ConnectionCfg, Selection, ShapeSpec, SinkSpec, StreamSpec};
use crate::config::{ids_text, slug, Channel, Device, PollerConfig};

/// One warning for each stream that runs and has a topic in common with the MQTT output. `channels` have their topics.
pub fn duplicate_topics(streams: &[StreamSpec], node: &PollerConfig, channels: &[Channel]) -> Vec<String> {
    if !node.streams.enabled {
        return Vec::new();
    }
    let warning = |stream: &StreamSpec| {
        let twice = sent_twice(stream, node, channels);
        (!twice.is_empty()).then(|| {
            format!(
                "stream {}: sends to topics the built-in MQTT output sends to as well, on the same broker, for {} device(s): {}. \
                 Subscribers get both messages. Set publish.enabled to false for these devices, or give the stream another topic",
                stream.id,
                twice.len(),
                ids_text(&twice)
            )
        })
    };
    streams.iter().filter(|stream| stream.enabled).filter_map(warning).collect()
}

/// The devices whose data topic gets the messages of this stream too.
fn sent_twice(stream: &StreamSpec, node: &PollerConfig, channels: &[Channel]) -> Vec<String> {
    let SinkSpec::Mqtt(sink) = &stream.sink else { return Vec::new() };
    let Some(ConnectionCfg::Mqtt(to)) = node.connections.get(&sink.connection) else { return Vec::new() };
    if !to.host.eq_ignore_ascii_case(&node.mqtt.host) || i64::from(to.port) != node.mqtt.port {
        return Vec::new();
    }
    let script = match &stream.shape {
        ShapeSpec::Script { source: Some(source), .. } => source.as_str(),
        _ => "",
    };
    let selection = Selection::new(&stream.select);
    let sends = |device: &Device| {
        let Some(topic) = device.publish.topic.as_deref() else { return false };
        !selection.in_device(&device.id).is_empty()
            && (rendered(&sink.topic, device).as_deref() == Some(topic)
                || script.contains(&serde_json::Value::from(topic).to_string()))
    };
    let devices = channels.iter().filter(|c| c.enabled).flat_map(|c| &c.devices);
    devices.filter(|d| d.enabled && d.publish.enabled && sends(d)).map(|d| d.id.clone()).collect()
}

/// The topic for a message of this device; `None` where it has a hole for something else.
fn rendered(topic: &str, device: &Device) -> Option<String> {
    let mut out = String::new();
    let mut rest = topic;
    while let Some((before, after)) = rest.split_once("{{") {
        let (hole, after) = after.split_once("}}")?;
        out.push_str(before);
        let words: Vec<&str> = hole.split('|').map(str::trim).collect();
        let name = match words[0] {
            "channel" | "channel.name" => &device.channel,
            "device" | "device.name" => &device.name,
            _ => return None,
        };
        match words[1..] {
            [] => out.push_str(name),
            ["topic_level"] => out.push_str(&slug(name)),
            // the slug of the templates writes other names in another way
            ["slug"] if name.bytes().all(|b| b.is_ascii_alphanumeric()) => out.push_str(&name.to_ascii_lowercase()),
            _ => return None,
        }
        rest = after;
    }
    out.push_str(rest);
    Some(out)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::{default_topic, DType, Tag};

    fn warnings(change: impl Fn(&mut serde_json::Value), node: impl Fn(&mut PollerConfig)) -> Vec<String> {
        let mut settings: PollerConfig = serde_json::from_value(json!({
            "mqtt": {"host": "192.0.2.30"}, "connections": {"same": {"type": "mqtt", "host": "192.0.2.30"},
            "other": {"type": "mqtt", "host": "192.0.2.31"}}}))
        .unwrap();
        node(&mut settings);
        let device = |name: &str| {
            let tags = vec![Tag::new("A", "1", DType::Int16)];
            let mut d = Device::new(&format!("Plant A/{name}"), "Plant A", name, "simulator", "sim", 0, tags);
            d.publish.topic = Some(default_topic(&d, "opentag"));
            d
        };
        let mut second = device("PLC 2");
        second.publish.topic = Some("plant/own".into());
        let mut stream = json!({"id": "s", "select": {"include": ["device:Plant A/*"]}, "trigger": {"kind": "on_change"},
            "shape": {"kind": "template", "template": "x"},
            "sink": {"type": "mqtt", "connection": "same", "topic": "opentag/{{channel | topic_level}}/{{device|topic_level}}/data"}});
        change(&mut stream);
        let stream: StreamSpec = serde_json::from_value(stream).unwrap();
        duplicate_topics(&[stream], &settings, &[Channel::new("Plant A", vec![device("PLC 1"), second])])
    }

    #[test]
    fn a_stream_that_repeats_the_built_in_output_is_a_warning() {
        let found = warnings(|_| {}, |_| {});
        assert_eq!(found.len(), 1);
        assert!(found[0].starts_with("stream s: ") && found[0].contains("1 device(s): Plant A/PLC 1."), "{found:?}");
        let slugs =
            |s: &mut serde_json::Value| s["sink"]["topic"] = json!("opentag/plant_a/{{device.name | slug}}/data");
        assert!(warnings(slugs, |_| {}).is_empty(), "PLC 1 is plc-1 there");
        // a literal topic, and one a script has as a text
        let literal = warnings(|s| s["sink"]["topic"] = json!("plant/own"), |_| {});
        assert!(literal[0].contains("1 device(s): Plant A/PLC 2."), "{literal:?}");
        let script = json!({"kind": "script", "source": "const T = \"plant/own\";\nexport default () => null;"});
        assert!(warnings(|s| s["shape"] = script.clone(), |_| {})[0].contains("2 device(s)"));
    }

    #[test]
    fn a_stream_that_sends_elsewhere_or_not_at_all_is_none() {
        let none = |change: &dyn Fn(&mut serde_json::Value)| assert!(warnings(change, |_| {}).is_empty());
        none(&|s| s["enabled"] = json!(false));
        none(&|s| s["sink"]["connection"] = json!("other"));
        none(&|s| s["sink"]["topic"] = json!("copy/{{channel | topic_level}}/{{device | topic_level}}/data"));
        none(&|s| s["sink"]["topic"] = json!("opentag/{{tag | topic_level}}/{{device | topic_level}}/data"));
        none(&|s| s["select"]["include"] = json!(["Plant B/**"]));
        assert!(warnings(|_| {}, |node| node.streams.enabled = false).is_empty());
        assert!(warnings(|_| {}, |node| node.mqtt.port = 1884).is_empty());
    }
}
