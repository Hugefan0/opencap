//! Level 3 shaping (RFC 0006 §9): a JavaScript function per stream, run by the sandboxed QuickJS host of the derived
//! tags (`derived::js`). One file with one `export default function (frame, ctx)`; it returns a message, several, a
//! payload alone, or `null`. It cannot write, reach the network or the file system, or see the clock (`Date` is the
//! frame's time); a call over a limit (wall time, ticks, heap, output) is dropped and counted and the stream goes on, and
//! a script that fails ten calls in a row is suspended for a minute.
//!
//! `ctx.tags` sees the samples of the frame, not the whole tag store, in this release.

use std::sync::{Arc, OnceLock};

use chrono::{DateTime, Utc};
use serde_json::Value as Json;
use tracing::{debug, error, info, warn};

use crate::derived::js::{JsError, JsLimits, PayloadKind, ScriptHost, ScriptId, ScriptSpec, ShapeMsg, Source};
use crate::shape::{check_target, Message, ShapeError, ShapeLimits, Shaped, Target, TargetKind};

/// One host (one OS thread) for the stream scripts of the node, made with the limits of the first stream that has one.
static HOST: OnceLock<Arc<ScriptHost>> = OnceLock::new();

fn host(limits: ShapeLimits) -> Arc<ScriptHost> {
    HOST.get_or_init(|| {
        let js = JsLimits {
            wall: std::time::Duration::from_millis(limits.wall_ms),
            output_max: limits.output_max_bytes,
            max_scripts: 1000,
            ..JsLimits::default()
        };
        Arc::new(ScriptHost::new(js))
    })
    .clone()
}

pub struct ScriptShaper {
    host: Arc<ScriptHost>,
    id: ScriptId,
    kind: TargetKind,
    /// The sink's own target (topic, path), rendered for a message that names none.
    default_target: Option<Target>,
    limits: ShapeLimits,
}

impl std::fmt::Debug for ScriptShaper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptShaper").field("id", &self.id).finish_non_exhaustive()
    }
}

impl Drop for ScriptShaper {
    fn drop(&mut self) {
        self.host.forget(self.id);
    }
}

impl ScriptShaper {
    /// Compile `source`. The error says where, with the line and column of the script's own text.
    pub fn new(
        source: &str,
        kind: TargetKind,
        target: Option<&str>,
        limits: ShapeLimits,
    ) -> Result<ScriptShaper, ShapeError> {
        let host = host(limits);
        // a seed that depends on the text: the same script draws the same numbers after a reload
        let seed = source.bytes().fold(2166136261u32, |h, b| (h ^ u32::from(b)).wrapping_mul(16777619));
        let id = host
            .compile(ScriptSpec { inputs: Vec::new(), source: Source::Shape(source.to_string()), seed })
            .map_err(|m| ShapeError::Compile(format!("script: {m}")))?;
        let default_target = target.map(|t| Target::new(kind, t)).transpose()?;
        Ok(ScriptShaper { host, id, kind, default_target, limits })
    }

    pub fn shape(&self, frame: &Json) -> Result<Shaped, ShapeError> {
        let now_ms = frame["at"]
            .as_str()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map_or_else(|| Utc::now().timestamp_millis(), |t| t.with_timezone(&Utc).timestamp_millis());
        let out = self.host.shape_blocking(self.id, now_ms, frame.to_string()).map_err(|e| match e {
            JsError::Failed(m) => ShapeError::Render(format!("script: {m}")),
            JsError::Limit(m) => ShapeError::Render(format!("script limit: {m}")),
            JsError::Suspended => ShapeError::Render("script: suspended after repeated failures (a minute)".into()),
        })?;
        let stream = frame["stream"].as_str().unwrap_or_default();
        for (level, text) in &out.logs {
            match level.as_str() {
                "debug" => debug!(stream, script = %text, "stream.script_log"),
                "warn" => warn!(stream, script = %text, "stream.script_log"),
                "error" => error!(stream, script = %text, "stream.script_log"),
                _ => info!(stream, script = %text, "stream.script_log"),
            }
        }
        if out.messages.len() > self.limits.max_messages {
            return Err(ShapeError::Render(format!(
                "script: {} messages, the limit is {}",
                out.messages.len(),
                self.limits.max_messages
            )));
        }
        let mut warnings = Vec::new();
        let default = match &self.default_target {
            Some(t) if out.messages.iter().any(|m| self.own_target(m).is_none()) => {
                let (text, w) = t.render(frame)?;
                warnings.extend(w);
                Some(text)
            }
            _ => None,
        };
        let mut total = 0usize;
        let mut messages = Vec::with_capacity(out.messages.len());
        for m in out.messages {
            let target = match self.own_target(&m) {
                Some(t) => {
                    check_target(self.kind, t).map_err(|why| {
                        ShapeError::Render(format!("script: the message's topic or file: {why} (got {t:?})"))
                    })?;
                    Some(t.to_string())
                }
                None => default.clone(),
            };
            total += m.payload.len();
            if total > self.limits.output_max_bytes {
                return Err(ShapeError::Render(format!(
                    "script: the messages are larger than the limit of {} bytes",
                    self.limits.output_max_bytes
                )));
            }
            let content_type = m.content_type.clone().or_else(|| {
                Some(
                    match m.kind {
                        PayloadKind::Json => "application/json",
                        PayloadKind::Text => "text/plain",
                        PayloadKind::Bytes => "application/octet-stream",
                    }
                    .to_string(),
                )
            });
            messages.push(Message {
                payload: m.payload,
                topic: target,
                key: m.key,
                record_key: None,
                headers: m.headers,
                content_type,
                file: m.file,
                table: m.table,
            });
        }
        warnings.sort();
        warnings.dedup();
        Ok(Shaped { messages, warnings })
    }

    /// The target a message names itself: its `file` for a file sink, its `topic` otherwise.
    fn own_target<'a>(&self, m: &'a ShapeMsg) -> Option<&'a str> {
        match self.kind {
            TargetKind::FilePath => m.file.as_deref().or(m.topic.as_deref()),
            _ => m.topic.as_deref(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame() -> Json {
        json!({"trigger": "on_change", "at": "2026-12-01T10:00:00.250Z", "resync": false, "stream": "s1",
            "changed": ["Plant A/PLC1/FLOW"],
            "samples": [
              {"channel": "Plant A", "device": "PLC1", "tag": "FLOW", "path": "Plant A/PLC1/FLOW", "dtype": "float32",
               "value": 12.5, "quality": "good", "ts": "2026-12-01T10:00:00.200Z", "unit": "degC"},
              {"channel": "Plant A", "device": "PLC1", "tag": "RUN", "path": "Plant A/PLC1/RUN", "dtype": "bool",
               "value": true, "quality": "good", "ts": "2026-12-01T10:00:00.100Z"}]})
    }

    fn shaper(src: &str) -> ScriptShaper {
        ScriptShaper::new(src, TargetKind::Topic, Some("plant/{{device | slug}}/data"), ShapeLimits::default()).unwrap()
    }

    fn payloads(s: &Shaped) -> Vec<String> {
        s.messages.iter().map(|m| String::from_utf8_lossy(&m.payload).into_owned()).collect()
    }

    #[test]
    fn a_script_returns_a_payload_alone_a_message_several_or_nothing() {
        let f = frame();
        let s = shaper(
            "export default function (frame, ctx) { return {v: frame.samples[0].value, n: frame.samples.length}; }",
        );
        let out = s.shape(&f).unwrap();
        assert_eq!(payloads(&out), [r#"{"v":12.5,"n":2}"#]);
        assert_eq!(out.messages[0].content_type.as_deref(), Some("application/json"));
        assert_eq!(out.messages[0].topic.as_deref(), Some("plant/plc1/data"), "the sink's own topic is the default");

        let s = shaper("export default (frame) => frame.samples.map((x) => ({payload: x.tag + '=' + x.value, topic: 't/' + x.tag, key: x.path, headers: {a: 'b'}}))");
        let out = s.shape(&f).unwrap();
        assert_eq!(payloads(&out), ["FLOW=12.5", "RUN=true"]);
        assert_eq!(out.messages[1].topic.as_deref(), Some("t/RUN"));
        assert_eq!(out.messages[1].key.as_deref(), Some("Plant A/PLC1/RUN"));
        assert_eq!(out.messages[1].headers, [("a".to_string(), "b".to_string())]);
        assert_eq!(out.messages[0].content_type.as_deref(), Some("text/plain"));

        assert!(shaper("export default function () { return null; }").shape(&f).unwrap().messages.is_empty());
        assert!(shaper("export default function () {}").shape(&f).unwrap().messages.is_empty());
        let out =
            shaper("export default function (fr, ctx) { ctx.emit({payload: 'a'}); ctx.emit([{payload: 'b'}, 'c']); }")
                .shape(&f)
                .unwrap();
        assert_eq!(payloads(&out), ["a", "b", "c"], "emit and return are the same");
        let out = shaper("export default () => new Uint8Array([1, 2, 255])").shape(&f).unwrap();
        assert_eq!(out.messages[0].payload, [1, 2, 255]);
        assert_eq!(out.messages[0].content_type.as_deref(), Some("application/octet-stream"));
    }

    #[test]
    fn state_lives_across_calls_and_the_time_is_the_frames() {
        let s = shaper(
            "export default function (frame, ctx) { ctx.state.n = (ctx.state.n || 0) + 1; return {n: ctx.state.n, now: ctx.now.toISOString(), d: Date.now()}; }",
        );
        let f = frame();
        assert_eq!(payloads(&s.shape(&f).unwrap()), [r#"{"n":1,"now":"2026-12-01T10:00:00.250Z","d":1796119200250}"#]);
        assert!(payloads(&s.shape(&f).unwrap())[0].starts_with(r#"{"n":2,"#));
        // another script has its own state
        let other = shaper("export default (frame, ctx) => ({n: ctx.state.n || 0})");
        assert_eq!(payloads(&other.shape(&f).unwrap()), [r#"{"n":0}"#]);
    }

    #[test]
    fn the_helpers_of_ctx_work() {
        let s = shaper(
            r#"export default function (frame, ctx) {
                 const b = ctx.text.utf8Encode("héllo €");
                 return {
                   hex: ctx.text.hex(b), back: ctx.text.utf8Decode(b),
                   b64: ctx.text.base64(ctx.text.utf8Encode("Man")), un: ctx.text.utf8Decode(ctx.text.fromBase64("TWFu")),
                   f: ctx.units.convert(100, "degC", "degF"),
                   get: ctx.tags.get("Plant A/PLC1/RUN").value, find: ctx.tags.find("Plant A/**/F*").length,
                   stream: ctx.stream.id,
                 };
               }"#,
        );
        let out = payloads(&s.shape(&frame()).unwrap());
        let v: Json = serde_json::from_str(&out[0]).unwrap();
        assert_eq!(v["hex"], "68c3a96c6c6f20e282ac");
        assert_eq!(v["back"], "héllo €");
        assert_eq!((v["b64"].as_str(), v["un"].as_str()), (Some("TWFu"), Some("Man")));
        assert_eq!(v["f"], 212.0);
        assert_eq!((v["get"].clone(), v["find"].clone(), v["stream"].clone()), (json!(true), json!(1), json!("s1")));
    }

    #[test]
    fn a_script_cannot_reach_what_the_host_does_not_give_it() {
        let f = frame();
        for (what, code) in [
            ("eval", "eval('1+1')"),
            ("Function", "new Function('return 1')()"),
            ("fetch", "fetch('http://example.com')"),
            ("require", "require('fs')"),
            ("process", "process.env"),
            ("setTimeout", "setTimeout(() => 1, 1)"),
            ("a constructor chain", "(() => {}).constructor('return 1')()"),
        ] {
            let s = shaper(&format!("export default function () {{ return String({code}); }}"));
            let e = s.shape(&f).unwrap_err().to_string();
            assert!(e.starts_with("script"), "{what}: {e}");
        }
    }

    #[test]
    fn limits_stop_a_runaway_script_and_the_next_call_runs() {
        let s = shaper(
            "export default function (frame, ctx) { if (frame.samples.length > 1) { while (true) {} } return 'ok'; }",
        );
        let mut small = frame();
        small["samples"] = json!([small["samples"][0].clone()]);
        assert_eq!(payloads(&s.shape(&small).unwrap()), ["ok"]);
        let started = std::time::Instant::now();
        let e = s.shape(&frame()).unwrap_err().to_string();
        assert!(e.contains("script limit"), "{e}");
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
        assert_eq!(payloads(&s.shape(&small).unwrap()), ["ok"], "the host rebuilt the script after the limit");
        // memory
        let big = shaper("export default function () { const a = []; for (;;) a.push(new Array(100000).fill(1)); }");
        assert!(big.shape(&small).unwrap_err().to_string().contains("script limit"));
        // output
        let loud = shaper("export default () => 'x'.repeat(5 * 1024 * 1024)");
        assert!(loud.shape(&small).is_err());
        let many = shaper("export default () => Array.from({length: 2000}, (_, i) => String(i))");
        assert!(many.shape(&small).is_err());
    }

    #[test]
    fn a_topic_the_script_makes_is_checked_like_the_sinks_own() {
        let f = frame();
        for bad in ["a/+/b", "a/#", "/a", "a//b", ""] {
            let s = shaper(&format!("export default () => ({{payload: 'x', topic: {bad:?}}})"));
            assert!(s.shape(&f).is_err(), "{bad:?} should be refused");
        }
        let s = ScriptShaper::new(
            "export default () => ({payload: 'x', file: '../etc/passwd'})",
            TargetKind::FilePath,
            Some("{{device | slug}}.log"),
            ShapeLimits::default(),
        )
        .unwrap();
        assert!(s.shape(&f).is_err(), "a file name that leaves the directory is refused");
        let s = ScriptShaper::new(
            "export default () => ({payload: 'x', file: 'a/b.log'})",
            TargetKind::FilePath,
            Some("{{device | slug}}.log"),
            ShapeLimits::default(),
        )
        .unwrap();
        assert_eq!(s.shape(&f).unwrap().messages[0].topic.as_deref(), Some("a/b.log"));
    }

    #[test]
    fn a_script_that_does_not_compile_says_where() {
        let e = |src: &str| {
            ScriptShaper::new(src, TargetKind::Topic, None, ShapeLimits::default()).unwrap_err().to_string()
        };
        assert!(
            e("export default function (frame) {\n  return frame.samples[;\n}").contains("line 2"),
            "syntax error line"
        );
        assert!(e("function f() {}").contains("export default"));
        assert!(e("import x from 'y';\nexport default () => 1").contains("line 1"));
        assert!(e("export default () => 1;\nexport default () => 2;").contains("one `export default`"));
        assert!(e("export const a = 1;\nexport default () => 1").contains("line 1"));
    }

    #[test]
    fn a_script_that_fails_over_and_over_is_suspended() {
        let s = shaper("export default function () { throw new Error('boom'); }");
        let f = frame();
        for _ in 0..10 {
            assert!(s.shape(&f).unwrap_err().to_string().contains("boom"));
        }
        assert!(s.shape(&f).unwrap_err().to_string().contains("suspended"));
    }
}
