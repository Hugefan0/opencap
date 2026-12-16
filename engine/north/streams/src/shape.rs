//! What shaping returns (RFC 0006 §5.6) and the level 1 shaper: a frame in, zero or one message out.
//!
//! A message is the payload plus the sink fields (`topic`, `key`, `headers`, `content_type`, `file`, `table`), which
//! are templated like the payload. The levels 2 (`jq`) and 3 (script) return the same type, so a stream can move up a
//! level without touching its trigger, sink or delivery.

use opencap_core::config::streams::ContentType;
use serde_json::Value as Json;

use crate::template::{RenderError, Rendered, Template, TemplateError, DEFAULT_OUTPUT_MAX};

/// One output of a stream, before the outbox.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Message {
    pub payload: Vec<u8>,
    pub topic: Option<String>,
    pub key: Option<String>,
    /// A Kafka sink's record key (and so its partition): the shape's own `key`, else the sink's `key` template, else
    /// the device path of the frame. `None` for every other sink, and for a frame that has no device.
    pub record_key: Option<String>,
    pub headers: Vec<(String, String)>,
    pub content_type: Option<String>,
    pub file: Option<String>,
    pub table: Option<String>,
}

/// The result of shaping one frame.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Shaped {
    /// Empty: nothing to send (counted as `skipped`).
    pub messages: Vec<Message>,
    /// `precision_loss` and the like.
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ShapeError {
    Compile(String),
    Render(String),
}

impl std::fmt::Display for ShapeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShapeError::Compile(m) | ShapeError::Render(m) => f.write_str(m),
        }
    }
}

pub(crate) fn compile(what: &str, src: &str, ct: ContentType) -> Result<Template, ShapeError> {
    Template::compile(src, ct).map_err(|TemplateError { line, col, message }| {
        ShapeError::Compile(format!("{what}: line {line}, column {col}: {message}"))
    })
}

pub(crate) fn render(what: &str, t: &Template, frame: &Json, max: usize) -> Result<Rendered, ShapeError> {
    t.render(frame, max).map_err(|RenderError { line, col, message }| {
        ShapeError::Render(format!("{what}: line {line}, column {col}: {message}"))
    })
}

/// What the sink's target template names, which decides what a rendered target may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TargetKind {
    /// An MQTT publish topic.
    #[default]
    Topic,
    /// The path of an HTTP request, below the connection's `base_url`.
    HttpPath,
    /// A relative file path below the connection's directory.
    FilePath,
    /// A Kafka topic name.
    KafkaTopic,
    /// A NATS subject to publish to.
    NatsSubject,
    /// A Kafka record key: any text of at most 1024 bytes; an empty one means "no key".
    KafkaKey,
}

impl TargetKind {
    pub fn of(sink: &opencap_core::config::streams::SinkSpec) -> TargetKind {
        use opencap_core::config::streams::SinkSpec as S;
        match sink {
            S::Mqtt { .. } | S::Sql { .. } => TargetKind::Topic,
            S::Http { .. } => TargetKind::HttpPath,
            S::File { .. } => TargetKind::FilePath,
            S::Kafka { .. } => TargetKind::KafkaTopic,
            S::Nats { .. } => TargetKind::NatsSubject,
        }
    }

    fn what(self) -> &'static str {
        match self {
            TargetKind::Topic | TargetKind::KafkaTopic => "sink.topic",
            TargetKind::HttpPath | TargetKind::FilePath => "sink.path",
            TargetKind::NatsSubject => "sink.subject",
            TargetKind::KafkaKey => "sink.key",
        }
    }
}

/// The sink's target template (an MQTT topic, an HTTP path, a file path) of a stream, compiled once at load.
#[derive(Debug, Clone)]
pub struct Target {
    tpl: Template,
    kind: TargetKind,
}

impl Target {
    pub fn new(kind: TargetKind, src: &str) -> Result<Target, ShapeError> {
        Ok(Target { tpl: compile(kind.what(), src, ContentType::Text)?, kind })
    }

    /// The rendered target for this frame, checked for what the sink can take, and the warnings of the render.
    pub fn render(&self, frame: &Json) -> Result<(String, Vec<String>), ShapeError> {
        let what = self.kind.what();
        let r = render(what, &self.tpl, frame, 4096)?;
        check_target(self.kind, &r.text).map_err(|m| ShapeError::Render(format!("{what}: {m} (got {:?})", r.text)))?;
        Ok((r.text, r.warnings))
    }
}

/// What a shaper may spend on one frame (RFC 0006 §9.2): the node's `streams.script` limits that apply to every level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShapeLimits {
    /// Wall time of one call, in milliseconds.
    pub wall_ms: u64,
    /// Bytes of all the messages one frame makes.
    pub output_max_bytes: usize,
    /// Messages one frame makes.
    pub max_messages: usize,
}

impl Default for ShapeLimits {
    fn default() -> Self {
        ShapeLimits { wall_ms: 50, output_max_bytes: DEFAULT_OUTPUT_MAX, max_messages: 1000 }
    }
}

impl ShapeLimits {
    pub fn from_node(s: &opencap_core::config::streams::ScriptLimits) -> ShapeLimits {
        ShapeLimits {
            wall_ms: u64::try_from(s.wall_ms).unwrap_or(50).max(1),
            output_max_bytes: usize::try_from(s.output_max_bytes).unwrap_or(DEFAULT_OUTPUT_MAX),
            max_messages: 1000,
        }
    }
}

/// A Kafka sink's record key when the stream names none: the device of the frame (its first sample), so that the
/// messages of one device share a partition and stay in order. A frame without a device (an event frame) has no key.
pub const DEFAULT_KAFKA_KEY: &str = "{{#if device}}{{channel}}/{{device}}{{/if}}";

/// The shaper of one stream, whatever its level: a frame in, messages out.
#[derive(Debug)]
pub struct Shaper {
    level: Level,
    /// A Kafka sink: how the record key is made when the shape does not name one.
    key: Option<Target>,
}

#[derive(Debug)]
enum Level {
    Template(TemplateShaper),
    Jq(crate::jq::JqShaper),
    Script(crate::script::ScriptShaper),
}

impl Shaper {
    /// Compile the stream's shape for its sink. The presets are not built here.
    pub fn build(
        shape: &opencap_core::config::streams::ShapeSpec,
        sink: &opencap_core::config::streams::SinkSpec,
        limits: ShapeLimits,
    ) -> Result<Shaper, ShapeError> {
        use opencap_core::config::streams::{ShapeSpec, SinkSpec};
        let kind = TargetKind::of(sink);
        let level = match shape {
            ShapeSpec::Template { content_type, template } => {
                TemplateShaper::for_target(kind, *content_type, template, Some(sink.target()))
                    .map(|t| Level::Template(t.with_output_max(limits.output_max_bytes)))?
            }
            ShapeSpec::Jq { program } => {
                crate::jq::JqShaper::new(program, kind, Some(sink.target()), limits).map(Level::Jq)?
            }
            ShapeSpec::Script { source: Some(src), .. } => {
                crate::script::ScriptShaper::new(src, kind, Some(sink.target()), limits).map(Level::Script)?
            }
            ShapeSpec::Script { file: Some(_), .. } => {
                return Err(ShapeError::Compile(
                    "a script file is not supported yet: put the script in `source` (the editor does)".into(),
                ))
            }
            ShapeSpec::Script { .. } => return Err(ShapeError::Compile("a script has either file or source".into())),
            ShapeSpec::Preset { name } => {
                return Err(ShapeError::Compile(format!("preset {name:?} is built in; a project cannot declare one")))
            }
        };
        let key = match sink {
            SinkSpec::Kafka { key, .. } => {
                Some(Target::new(TargetKind::KafkaKey, key.as_deref().unwrap_or(DEFAULT_KAFKA_KEY))?)
            }
            _ => None,
        };
        Ok(Shaper { level, key })
    }

    /// Is this the level 2 (jq) shaper?
    pub fn is_jq(&self) -> bool {
        matches!(self.level, Level::Jq(_))
    }

    pub fn shape(&self, frame: &Json) -> Result<Shaped, ShapeError> {
        let mut out = match &self.level {
            Level::Template(t) => t.shape(frame)?,
            Level::Jq(j) => j.shape(frame)?,
            Level::Script(sc) => sc.shape(frame)?,
        };
        if let Some(rule) = &self.key {
            // rendered once for the frame, and only when a message needs it: a shape's own `key` wins
            let rendered = if out.messages.iter().any(|m| m.key.is_none()) {
                let (text, warnings) = rule.render(frame)?;
                out.warnings.extend(warnings);
                out.warnings.sort();
                out.warnings.dedup();
                Some(text).filter(|t| !t.is_empty())
            } else {
                None
            };
            for m in &mut out.messages {
                m.record_key = m.key.clone().or_else(|| rendered.clone());
            }
        }
        Ok(out)
    }
}

/// A level 1 shaper: the payload template, and the sink's topic template (`mqtt.topic`), compiled once at load.
#[derive(Debug, Clone)]
pub struct TemplateShaper {
    payload: Template,
    topic: Option<Template>,
    kind: TargetKind,
    content_type: ContentType,
    output_max: usize,
}

impl TemplateShaper {
    pub fn new(content_type: ContentType, template: &str, topic: Option<&str>) -> Result<TemplateShaper, ShapeError> {
        TemplateShaper::for_target(TargetKind::Topic, content_type, template, topic)
    }

    /// As [`TemplateShaper::new`] for a sink that names its target by `kind`.
    pub fn for_target(
        kind: TargetKind,
        content_type: ContentType,
        template: &str,
        target: Option<&str>,
    ) -> Result<TemplateShaper, ShapeError> {
        Ok(TemplateShaper {
            payload: compile("template", template, content_type)?,
            // a target is text whatever the payload is, and a hole in it must be a plain name: no escaping
            topic: target.map(|t| compile(kind.what(), t, ContentType::Text)).transpose()?,
            kind,
            content_type,
            output_max: DEFAULT_OUTPUT_MAX,
        })
    }

    pub fn with_output_max(mut self, bytes: usize) -> Self {
        self.output_max = bytes;
        self
    }

    /// Shape one frame (its JSON, see `Frame::to_json`). A payload that renders to nothing but white space is
    /// "nothing to send". A topic with a character a publish topic cannot have (`+`, `#`, NUL, an empty level) is an
    /// error: the frame is dropped and counted, never sent to a topic nobody chose.
    pub fn shape(&self, frame: &Json) -> Result<Shaped, ShapeError> {
        let body = render("template", &self.payload, frame, self.output_max)?;
        let mut warnings = body.warnings;
        if body.text.trim().is_empty() {
            return Ok(Shaped { messages: Vec::new(), warnings });
        }
        let topic = match &self.topic {
            None => None,
            Some(t) => {
                let what = self.kind.what();
                let r = render(what, t, frame, 4096)?;
                warnings.extend(r.warnings);
                check_target(self.kind, &r.text)
                    .map_err(|m| ShapeError::Render(format!("{what}: {m} (got {:?})", r.text)))?;
                Some(r.text)
            }
        };
        warnings.sort();
        warnings.dedup();
        let content_type = Some(
            match self.content_type {
                ContentType::Json => "application/json",
                ContentType::Csv => "text/csv",
                ContentType::Text => "text/plain",
            }
            .to_string(),
        );
        Ok(Shaped {
            messages: vec![Message { payload: body.text.into_bytes(), topic, content_type, ..Default::default() }],
            warnings,
        })
    }
}

/// A rendered target: what its sink can take, so that a tag name cannot send a message somewhere nobody chose.
pub fn check_target(kind: TargetKind, t: &str) -> Result<(), &'static str> {
    match kind {
        TargetKind::Topic => check_topic(t),
        TargetKind::HttpPath => {
            if t.is_empty()
                || t.len() > 2048
                || t.chars().any(|c| c.is_control() || c.is_whitespace() || c == '\\' || c == '#')
            {
                Err("the path is empty, too long, or has a space, a control character, '\\' or '#'")
            } else if t.contains("://") || t.starts_with("//") || t.split(['/', '?']).any(|seg| seg == "..") {
                Err("the path has a scheme, starts with '//' or has a '..' part")
            } else {
                Ok(())
            }
        }
        TargetKind::FilePath => {
            if t.is_empty() || t.len() > 512 || t.chars().any(|c| c.is_control() || c == '\\' || c == ':') {
                Err("the file path is empty, too long, or has a control character, '\\' or ':'")
            } else if t.starts_with('/') || t.split('/').any(|seg| seg.is_empty() || seg == ".." || seg == ".") {
                Err("the file path is absolute, has an empty part or a '.' or '..' part")
            } else {
                Ok(())
            }
        }
        TargetKind::KafkaTopic => {
            if opencap_core::config::streams::kafka_topic_ok(t) {
                Ok(())
            } else {
                Err("the topic is not a Kafka topic name (1 to 249 characters of a-z A-Z 0-9 . _ -, not . or ..)")
            }
        }
        TargetKind::NatsSubject => {
            if opencap_core::config::streams::nats_subject_ok(t) {
                Ok(())
            } else {
                Err("the subject is empty, has an empty token, a wildcard, a space or a control character, starts with '$' or is longer than 255 bytes")
            }
        }
        TargetKind::KafkaKey => {
            if t.len() > 1024 || t.contains('\0') {
                Err("the key is longer than 1024 bytes or has a NUL")
            } else {
                Ok(())
            }
        }
    }
}

/// A rendered MQTT publish topic: no wildcard, no NUL, no `$` first, no empty level.
fn check_topic(t: &str) -> Result<(), &'static str> {
    if t.is_empty() || t.contains(['+', '#', '\0']) {
        Err("the topic is empty or has '+', '#' or NUL")
    } else if t.starts_with('$') || t.starts_with('/') || t.ends_with('/') || t.contains("//") {
        Err("the topic starts with '$' or '/', ends with '/' or has an empty level")
    } else if t.len() > 1024 {
        Err("the topic is longer than 1024 bytes")
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame(tag: &str) -> Json {
        json!({"trigger": "on_change", "at": "2026-12-01T10:00:00.250Z", "resync": false, "stream": "s1",
               "samples": [{"channel": "Plant A", "device": "PLC 1", "tag": tag, "path": "p", "dtype": "float32",
                            "value": 12.5, "quality": "good", "ts": "2026-12-01T10:00:00.200Z"}], "changed": ["p"]})
    }

    #[test]
    fn one_message_with_a_templated_topic() {
        let s = TemplateShaper::new(
            ContentType::Json,
            "{\"v\":{{value}}}",
            Some("plant-a/{{device | slug}}/{{tag | slug}}"),
        )
        .unwrap();
        let out = s.shape(&frame("FLOW_1")).unwrap();
        assert_eq!(out.messages.len(), 1);
        let m = &out.messages[0];
        assert_eq!(
            (m.topic.as_deref(), m.content_type.as_deref()),
            (Some("plant-a/plc-1/flow_1"), Some("application/json"))
        );
        assert_eq!(String::from_utf8(m.payload.clone()).unwrap(), "{\"v\":12.5}");
    }

    fn shaper(shape: serde_json::Value, sink: serde_json::Value) -> Shaper {
        let shape: opencap_core::config::streams::ShapeSpec = serde_json::from_value(shape).unwrap();
        let sink: opencap_core::config::streams::SinkSpec = serde_json::from_value(sink).unwrap();
        Shaper::build(&shape, &sink, ShapeLimits::default()).unwrap()
    }

    fn template(t: &str) -> serde_json::Value {
        json!({"kind": "template", "content_type": "json", "template": t})
    }

    fn kafka(extra: serde_json::Value) -> serde_json::Value {
        let mut v = json!({"type": "kafka", "connection": "bus", "topic": "plant-{{device | slug}}"});
        for (k, x) in extra.as_object().into_iter().flatten() {
            v[k] = x.clone();
        }
        v
    }

    #[test]
    fn a_kafka_message_has_its_topic_and_by_default_the_device_path_as_its_key() {
        let out = shaper(template("{\"v\":{{value}}}"), kafka(json!({}))).shape(&frame("FLOW_1")).unwrap();
        let m = &out.messages[0];
        assert_eq!((m.topic.as_deref(), m.record_key.as_deref()), (Some("plant-plc-1"), Some("Plant A/PLC 1")));
        assert!(m.key.is_none(), "the key of a message is a different thing: it is the shape's own");
        // the key of the stream: any template, here the tag path and a literal part
        let k = shaper(template("{}"), kafka(json!({"key": "{{path}}|{{tag | upper}}"})));
        assert_eq!(k.shape(&frame("flow")).unwrap().messages[0].record_key.as_deref(), Some("p|FLOW"));
        // a frame with no device (an event frame) has no key, and the message still goes out
        let mut ev = frame("x");
        ev["samples"][0]["channel"] = json!("");
        ev["samples"][0]["device"] = json!("");
        let out = shaper(template("{}"), json!({"type": "kafka", "connection": "bus", "topic": "events"}))
            .shape(&ev)
            .unwrap();
        assert_eq!((out.messages.len(), out.messages[0].record_key.clone()), (1, None));
        // another sink has no record key
        let out = shaper(template("{}"), json!({"type": "mqtt", "connection": "c", "topic": "a/b"}))
            .shape(&frame("t"))
            .unwrap();
        assert_eq!(out.messages[0].record_key, None);
    }

    #[test]
    fn a_topic_or_key_a_tag_name_could_poison_is_a_shape_error_not_a_produce() {
        let s = shaper(template("{}"), json!({"type": "kafka", "connection": "bus", "topic": "t-{{tag}}"}));
        for bad in ["a/b", "a b", "a+b", "ü"] {
            let e = s.shape(&frame(bad)).unwrap_err();
            assert!(matches!(&e, ShapeError::Render(m) if m.contains("sink.topic")), "{bad:?}: {e}");
        }
        assert!(s.shape(&frame("ok.1_x-y")).is_ok());
        let bare = shaper(template("{}"), json!({"type": "kafka", "connection": "bus", "topic": "{{tag}}"}));
        for bad in ["", ".", ".."] {
            assert!(bare.shape(&frame(bad)).is_err(), "{bad:?}: not a topic name");
        }
        let long =
            shaper(template("{}"), json!({"type": "kafka", "connection": "bus", "topic": "t", "key": "{{tag}}"}));
        assert!(long.shape(&frame(&"k".repeat(1100))).is_err(), "a key over 1024 bytes");
        let e = TemplateShaper::for_target(TargetKind::KafkaTopic, ContentType::Text, "x", Some("a{{")).unwrap_err();
        assert!(matches!(&e, ShapeError::Compile(m) if m.starts_with("sink.topic: line 1")), "{e}");
        let bad_key = Shaper::build(
            &serde_json::from_value(template("{}")).unwrap(),
            &serde_json::from_value(json!({"type": "kafka", "connection": "bus", "topic": "t", "key": "{{#each"}))
                .unwrap(),
            ShapeLimits::default(),
        )
        .unwrap_err();
        assert!(matches!(&bad_key, ShapeError::Compile(m) if m.starts_with("sink.key:")), "{bad_key}");
    }

    #[test]
    fn a_nats_subject_is_checked_when_it_is_rendered() {
        let s = shaper(template("{}"), json!({"type": "nats", "connection": "bus", "subject": "plant.{{tag}}.data"}));
        let ok = s.shape(&frame("flow_1")).unwrap();
        assert_eq!(ok.messages[0].topic.as_deref(), Some("plant.flow_1.data"));
        // a tag called `*` or `>`, one with a dot-dot or a space, cannot publish to a subject nobody chose
        for bad in ["*", ">", "a b", "", "a..b", "x.>"] {
            let e = s.shape(&frame(bad)).unwrap_err();
            assert!(matches!(&e, ShapeError::Render(m) if m.contains("sink.subject")), "{bad:?}: {e}");
        }
        let s = shaper(template("{}"), json!({"type": "nats", "connection": "bus", "subject": "{{tag}}"}));
        assert!(s.shape(&frame("$JS.API.STREAM.DELETE.X")).is_err(), "no `$` first: the server's own subjects");
        assert!(s.shape(&frame("$SYS.REQ.SERVER.PING")).is_err());
    }

    #[test]
    fn a_scripts_own_key_is_the_record_key_and_a_jq_message_gets_the_sinks() {
        let jq = shaper(
            json!({"kind": "jq", "program": ".samples | map({tag, v: .value})"}),
            kafka(json!({"key": "{{channel}}"})),
        );
        let out = jq.shape(&frame("FLOW_1")).unwrap();
        assert_eq!(out.messages[0].record_key.as_deref(), Some("Plant A"));
        let script = shaper(
            json!({"kind": "script", "source": "export default (f) => [{payload: 'a', key: 'mine'}, {payload: 'b'}]"}),
            kafka(json!({"key": "{{channel}}"})),
        );
        let out = script.shape(&frame("t")).unwrap();
        assert_eq!(
            out.messages.iter().map(|m| m.record_key.clone()).collect::<Vec<_>>(),
            [Some("mine".to_string()), Some("Plant A".to_string())],
            "the message that names a key keeps it, the other gets the stream's"
        );
    }

    #[test]
    fn nothing_to_send_is_zero_messages() {
        let s = TemplateShaper::new(ContentType::Text, "{{#if quality == \"bad\"}}x{{/if}}  \n", None).unwrap();
        assert!(s.shape(&frame("t")).unwrap().messages.is_empty());
    }

    #[test]
    fn a_topic_a_tag_name_could_poison_is_an_error_not_a_publish() {
        // no slug: the tag name goes in as it is
        let s = TemplateShaper::new(ContentType::Text, "x", Some("plant/{{tag}}")).unwrap();
        for bad in ["a/+", "#", "a//b"] {
            let e = s.shape(&frame(bad)).unwrap_err();
            assert!(matches!(&e, ShapeError::Render(m) if m.contains("sink.topic")), "{bad}: {e}");
        }
        assert!(s.shape(&frame("ok")).is_ok());
        let s = TemplateShaper::new(ContentType::Text, "x", Some("{{tag}}")).unwrap();
        assert!(s.shape(&frame("$SYS/x")).is_err(), "no $ first");
        assert!(s.shape(&frame("")).is_err(), "no empty topic");
    }

    #[test]
    fn compile_errors_say_where() {
        let e = TemplateShaper::new(ContentType::Json, "ok\n{{value | nosuch}}", None).unwrap_err();
        assert!(matches!(&e, ShapeError::Compile(m) if m.starts_with("template: line 2")), "{e}");
        let e = TemplateShaper::new(ContentType::Json, "ok", Some("a/{{")).unwrap_err();
        assert!(matches!(&e, ShapeError::Compile(m) if m.starts_with("sink.topic: line 1")), "{e}");
    }

    #[test]
    fn the_output_limit_drops_the_frame() {
        let s = TemplateShaper::new(ContentType::Text, "{{#each samples}}0123456789{{/each}}", None)
            .unwrap()
            .with_output_max(5);
        assert!(matches!(s.shape(&frame("t")), Err(ShapeError::Render(m)) if m.contains("larger than the limit")));
    }

    /// Speed, recorded in D-216: `cargo test -p opencap-streams --release -- --ignored --nocapture template_speed`.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn template_speed() {
        let samples: Vec<Json> = (0..100)
            .map(|i| json!({"channel": "Plant A", "device": "PLC1", "tag": format!("TAG_{i}"), "path": format!("Plant A/PLC1/TAG_{i}"),
                            "dtype": "float32", "value": 12.3456 + i as f64, "quality": "good", "ts": "2026-12-01T10:00:00.200Z"}))
            .collect();
        let frame = json!({"trigger": "interval", "at": "2026-12-01T10:00:00.250Z", "resync": false, "stream": "s1", "samples": samples, "changed": []});
        let s = TemplateShaper::new(
            ContentType::Json,
            "{\"site\":\"{{channel}}\",\"ts\":\"{{at | iso}}\",\"data\":{ {{#each samples}}\"{{tag | slug}}\":{{value | round 2 | json}}{{#unless @last}},{{/unless}}{{/each}} }}",
            Some("plant-a/{{device | slug}}/data"),
        )
        .unwrap();
        let n = 2000;
        let t = std::time::Instant::now();
        for _ in 0..n {
            std::hint::black_box(s.shape(&frame).unwrap());
        }
        let per = t.elapsed().as_secs_f64() * 1e6 / n as f64;
        println!("template: 100 samples -> {per:.1} us per frame ({:.0} frames/s on one core)", 1e6 / per);
    }
}
