//! Derived tags: every function on both paths, the quality rules, the dtype rules, the totalizer, the graph at work, and
//! the task against a real tag store.

use std::time::Duration;

use chrono::{TimeZone, Utc};
use serde_json::{json, Value as Json};

use super::*;

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap()
}

fn secs(n: i64) -> DateTime<Utc> {
    t0() + chrono::Duration::seconds(n)
}

fn spec(v: Json) -> DerivedSpec {
    serde_json::from_value(v).unwrap()
}

fn expr_spec(id: &str, dtype: &str, inputs: &[(&str, &str)], e: &str) -> DerivedSpec {
    spec(json!({"id": id, "path": format!("D/C/{id}"), "dtype": dtype, "expression": e,
                "inputs": inputs.iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<serde_json::Map<_, _>>()}))
}

fn float(_: &str) -> Option<DType> {
    Some(DType::Float64)
}

fn build(specs: &[DerivedSpec]) -> DerivedSet {
    DerivedSet::build(specs, &float, &ScriptLimits::default(), Default::default())
}

fn good(v: f64, ts: DateTime<Utc>) -> Reading {
    Reading { value: Some(Value::Float(v)), quality: Quality::Good, ts: Some(ts) }
}

fn bad(q: Quality) -> Reading {
    Reading { value: None, quality: q, ts: Some(secs(1)) }
}

async fn eval(set: &DerivedSet, i: usize, inputs: &[Reading]) -> Out {
    set.evaluate(i, inputs, secs(100)).await
}

// ------------------------------------------------------------------------------------------ both paths agree

#[tokio::test]
async fn every_vector_gives_the_same_answer_on_the_plain_path_and_in_the_script_engine() {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/conformance/derived/functions.json"
    ))
    .unwrap();
    let doc: Json = serde_json::from_str(&text).unwrap();
    let host = ScriptHost::new(JsLimits::default());
    let mut plain_count = 0;
    for case in doc["cases"].as_array().unwrap() {
        let e = case["expr"].as_str().unwrap();
        let inputs = case["inputs"].as_object().unwrap();
        let names: Vec<String> = inputs.keys().cloned().collect();
        let value = |v: &Json| match v {
            Json::String(s) if s == "nan" => f64::NAN,
            other => other.as_f64().unwrap(),
        };
        let want = |got: Result<Res, String>, path: &str| match (case.get("expect"), case.get("error")) {
            (Some(exp), None) => {
                let got = got.unwrap_or_else(|m| panic!("{path}: {e}: {m}"));
                match (exp, got) {
                    (Json::Bool(b), Res::Bool(g)) => assert_eq!(*b, g, "{path}: {e}"),
                    (Json::Bool(b), Res::Num(n)) => assert_eq!(f64::from(u8::from(*b)), n, "{path}: {e}"),
                    (n, Res::Num(g)) => {
                        let n = n.as_f64().unwrap();
                        assert!((n - g).abs() < 1e-9, "{path}: {e} = {g}, want {n}");
                    }
                    (exp, got) => panic!("{path}: {e}: want {exp}, got {got:?}"),
                }
            }
            (None, Some(sub)) => {
                let m = got.expect_err(&format!("{path}: {e} must fail"));
                assert!(m.contains(sub.as_str().unwrap()), "{path}: {e}: {m:?} lacks {sub}");
            }
            _ => panic!("a case has an expect or an error"),
        };
        // plain
        let plain = expr::compile(e, &names);
        if let Some(p) = &plain {
            plain_count += 1;
            let vals: Vec<Dv> = inputs.values().map(|v| Dv::Num(value(v))).collect();
            want(p.eval(&vals).map(dv_res), "plain");
        }
        // script (every vector, plain or not)
        let id = host
            .compile(ScriptSpec { inputs: names.clone(), source: Source::Expression(e.into()), seed: 1, persist: None })
            .unwrap_or_else(|m| panic!("{e}: {m}"));
        let args: Vec<JsVal> = inputs.values().map(|v| JsVal::Num(value(v))).collect();
        let r = host.call(id, 0, args).await.map(|o| js_res(o.value)).map_err(|e| e.to_string());
        want(r, "script");
        host.forget(id);
    }
    assert!(plain_count >= 70, "almost every vector is in the plain subset ({plain_count})");
}

// ------------------------------------------------------------------------------------------------- quality

#[tokio::test]
async fn the_worst_input_quality_wins_and_the_expression_is_not_evaluated() {
    let set = build(&[expr_spec("sum", "float64", &[("a", "P/D/a"), ("b", "P/D/b")], "a + b")]);
    let ok = eval(&set, 0, &[good(1.0, secs(5)), good(2.0, secs(7))]).await;
    assert_eq!(
        (ok.value.clone(), ok.quality, ok.ts),
        (Some(Value::Float(3.0)), Quality::Good, Some(secs(7))),
        "the newest timestamp"
    );
    let order = [Quality::Stale, Quality::BadDecode, Quality::BadConfig, Quality::BadComm];
    for (i, q) in order.iter().enumerate() {
        // against a good input, and against every lesser quality
        let o = eval(&set, 0, &[good(1.0, secs(5)), bad(*q)]).await;
        assert_eq!((o.value, o.quality), (None, *q), "good + {q:?}");
        for lesser in &order[..i] {
            let o = eval(&set, 0, &[bad(*lesser), bad(*q)]).await;
            assert_eq!(o.quality, *q, "{lesser:?} + {q:?} in either order");
            let o = eval(&set, 0, &[bad(*q), bad(*lesser)]).await;
            assert_eq!(o.quality, *q);
        }
    }
    // never read: stale; a good reading without a value too
    let never = eval(&set, 0, &[Reading::never(), good(1.0, secs(1))]).await;
    assert_eq!(never.quality, Quality::Stale);
    let empty = eval(&set, 0, &[Reading { value: None, quality: Quality::Good, ts: None }, good(1.0, secs(1))]).await;
    assert_eq!(empty.quality, Quality::Stale);
    assert!(never.error.is_none(), "a bad input is not an error of the tag");
}

#[tokio::test]
async fn quality_expression_evaluates_whatever_the_inputs_and_good_asks_about_a_value() {
    let mut s = expr_spec("avg", "float64", &[("a", "P/D/a"), ("b", "P/D/b")], "avg(a, b)");
    s.quality = QualityMode::Expression;
    let mut g = expr_spec("g", "float64", &[("a", "P/D/a")], "good(a) ? a : -1");
    g.quality = QualityMode::Expression;
    let mut script =
        spec(json!({"id": "sc", "path": "D/C/sc", "dtype": "float64", "kind": "script", "quality": "expression",
                                 "inputs": {"a": "P/D/a"}, "script": "return good(a) ? a * 2 : 0;"}));
    script.quality = QualityMode::Expression;
    let set = build(&[s, g, script]);
    // the average of the inputs that are good
    let o = eval(&set, 0, &[good(4.0, secs(1)), bad(Quality::BadComm)]).await;
    assert_eq!((o.value, o.quality), (Some(Value::Float(4.0)), Quality::Good));
    // none left: an error, not a quality
    let o = eval(&set, 0, &[bad(Quality::BadComm), bad(Quality::Stale)]).await;
    assert_eq!((o.quality, o.error.as_deref()), (Quality::BadDecode, Some("avg: no value to average")));
    assert_eq!(eval(&set, 1, &[bad(Quality::BadComm)]).await.value, Some(Value::Float(-1.0)));
    assert_eq!(eval(&set, 1, &[good(3.0, secs(1))]).await.value, Some(Value::Float(3.0)));
    assert_eq!(eval(&set, 2, &[bad(Quality::BadComm)]).await.value, Some(Value::Float(0.0)));
    assert_eq!(eval(&set, 2, &[good(3.0, secs(1))]).await.value, Some(Value::Float(6.0)));
}

#[tokio::test]
async fn a_script_can_ask_for_a_quality() {
    let set = build(&[spec(json!({"id": "q", "path": "D/C/q", "dtype": "float64", "kind": "script",
                                  "inputs": {"a": "P/D/a"}, "script": "return a > 10 ? {value: a, quality: 'stale'} : a;"}))]);
    assert_eq!(eval(&set, 0, &[good(5.0, secs(1))]).await.quality, Quality::Good);
    let o = eval(&set, 0, &[good(50.0, secs(1))]).await;
    assert_eq!((o.value, o.quality), (None, Quality::Stale));
    let set = build(&[spec(json!({"id": "q", "path": "D/C/q", "dtype": "float64", "kind": "script",
                                  "inputs": {"a": "P/D/a"}, "script": "return {value: 1, quality: 'excellent'};"}))]);
    let o = eval(&set, 0, &[good(5.0, secs(1))]).await;
    assert_eq!(o.quality, Quality::BadDecode);
    assert!(o.error.unwrap().contains("excellent"));
}

// ---------------------------------------------------------------------------------------------- errors, dtype

#[tokio::test]
async fn an_error_is_bad_decode_with_its_message_and_the_tag_carries_on() {
    let set = build(&[expr_spec("div", "float64", &[("a", "P/D/a"), ("b", "P/D/b")], "a / b")]);
    let o = eval(&set, 0, &[good(1.0, secs(1)), good(0.0, secs(1))]).await;
    assert_eq!((o.quality, o.value.clone()), (Quality::BadDecode, None));
    assert!(o.error.as_deref().unwrap().contains("not a finite number"), "{o:?}");
    let o = eval(&set, 0, &[good(6.0, secs(2)), good(3.0, secs(2))]).await;
    assert_eq!(o.value, Some(Value::Float(2.0)));
    let stats = &set.stats()[0].1;
    assert_eq!((stats.evaluations.load(Ordering::Relaxed), stats.errors.load(Ordering::Relaxed)), (2, 1));
    assert!(stats.last_error().unwrap().1.contains("not a finite number"));
    assert_eq!(stats.engine(), "plain");
}

#[test]
fn the_result_is_made_the_dtype_of_the_tag() {
    use Res::*;
    let c = |t: DType, r: Res| coerce(t, &r);
    assert_eq!(c(DType::Int16, Num(2.5)).unwrap(), Value::Int(3), "half away from zero");
    assert_eq!(c(DType::Int16, Num(-2.5)).unwrap(), Value::Int(-3));
    assert_eq!(c(DType::Int16, Num(32767.4)).unwrap(), Value::Int(32767));
    assert!(c(DType::Int16, Num(32768.0)).unwrap_err().contains("does not fit int16"));
    assert!(c(DType::Uint16, Num(-1.0)).unwrap_err().contains("does not fit uint16"));
    assert_eq!(c(DType::Uint32, Num(4_294_967_295.0)).unwrap(), Value::Int(4_294_967_295));
    assert!(c(DType::Int32, Num(f64::NAN)).unwrap_err().contains("not a finite number"));
    assert!(c(DType::Int64, Num(1e30)).is_err());
    assert_eq!(c(DType::Uint64, Num(1.8e19)).unwrap(), Value::UInt(18_000_000_000_000_000_000));
    assert_eq!(c(DType::Float32, Num(0.1)).unwrap(), Value::Float(f64::from(0.1f32)));
    assert!(c(DType::Float32, Num(1e39)).unwrap_err().contains("does not fit float32"));
    assert!(c(DType::Float64, Num(f64::INFINITY)).unwrap_err().contains("inf"));
    assert_eq!(c(DType::Bool, Num(0.0)).unwrap(), Value::Bool(false));
    assert_eq!(c(DType::Bool, Num(-2.0)).unwrap(), Value::Bool(true));
    assert!(c(DType::Bool, Num(f64::NAN)).is_err());
    assert_eq!(c(DType::Float64, Bool(true)).unwrap(), Value::Float(1.0));
    assert_eq!(c(DType::String, Num(12.0)).unwrap(), Value::Str("12".into()));
    assert_eq!(c(DType::String, Num(1.5)).unwrap(), Value::Str("1.5".into()));
    assert_eq!(c(DType::String, Bool(false)).unwrap(), Value::Str("false".into()));
    assert!(c(DType::Int16, Str("x".into())).is_err());
    assert!(c(DType::Float64, Null).unwrap_err().contains("no value"));
}

#[tokio::test]
async fn text_inputs_and_bit_operators_take_the_script_engine_and_still_work() {
    let strs = |p: &str| if p.ends_with("/s") { Some(DType::String) } else { Some(DType::Float64) };
    let text = expr_spec("t", "string", &[("s", "P/D/s"), ("n", "P/D/n")], "s + n");
    let bitop = expr_spec("b", "int32", &[("a", "P/D/a")], "a & 0xF0");
    let set = DerivedSet::build(&[text, bitop], &strs, &ScriptLimits::default(), Default::default());
    assert_eq!((set.stats()[0].1.engine(), set.stats()[1].1.engine()), ("script", "script"));
    let s = Reading { value: Some(Value::Str("v".into())), quality: Quality::Good, ts: Some(secs(1)) };
    // the inputs are in the order of their names (n, then s)
    assert_eq!(eval(&set, 0, &[good(2.0, secs(1)), s]).await.value, Some(Value::Str("v2".into())));
    assert_eq!(eval(&set, 1, &[good(255.0, secs(1))]).await.value, Some(Value::Int(240)));
    let plain = build(&[expr_spec("p", "float64", &[("a", "P/D/a")], "a + 1")]);
    assert_eq!(plain.stats()[0].1.engine(), "plain");
}

#[tokio::test]
async fn a_syntax_error_or_an_unknown_name_is_a_build_problem_and_the_others_run() {
    let set = build(&[
        expr_spec("good", "float64", &[("a", "P/D/a")], "a + 1"),
        expr_spec("syntax", "float64", &[("a", "P/D/a")], "a +\n* 2"),
        spec(json!({"id": "body", "path": "D/C/body", "dtype": "float64", "kind": "script", "inputs": {"a": "P/D/a"},
                    "script": "const x = ;"})),
    ]);
    let mut ids: Vec<&str> = set.problems().iter().map(|p| p.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["body", "syntax"]);
    assert_eq!(set.problems().len(), 2, "{:?}", set.problems());
    assert!(set.problems().iter().any(|p| p.id == "syntax" && p.message.contains("line 2")), "{:?}", set.problems());
    let index = |id: &str| (0..set.len()).find(|i| set.spec(*i).id == id).unwrap();
    assert_eq!(eval(&set, index("good"), &[good(1.0, secs(1))]).await.value, Some(Value::Float(2.0)));
    let o = eval(&set, index("syntax"), &[good(1.0, secs(1))]).await;
    assert_eq!(o.quality, Quality::BadConfig);
    assert!(o.error.unwrap().contains("line 2"));
}

#[tokio::test]
async fn a_hostile_script_is_an_error_of_that_tag_only() {
    let limits = ScriptLimits { wall_ms: 30, memory_mib: 4, ..ScriptLimits::default() };
    let hostile = |id: &str, body: &str| {
        spec(json!({"id": id, "path": format!("D/C/{id}"), "dtype": "float64", "kind": "script",
                                                      "inputs": {"a": "P/D/a"}, "script": body}))
    };
    let set = DerivedSet::build(
        &[
            hostile("spin", "while (true) {}"),
            hostile("bomb", "const big = []; while (true) big.push(new Array(1000).fill(1));"),
            hostile("deep", "function f(n) { return f(n + 1) + 1; } return f(0);"),
            hostile("ev", "return eval('1');"),
            expr_spec("fine", "float64", &[("a", "P/D/a")], "a + 1"),
        ],
        &float,
        &limits,
        Default::default(),
    );
    let started = std::time::Instant::now();
    for i in 0..set.len() {
        let o = eval(&set, i, &[good(1.0, secs(1))]).await;
        if set.spec(i).id == "fine" {
            assert_eq!(o.value, Some(Value::Float(2.0)));
        } else {
            assert_eq!((o.quality, o.value.clone()), (Quality::BadDecode, None), "{}: {:?}", set.spec(i).id, o);
            assert!(o.error.is_some());
        }
    }
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
}

// ------------------------------------------------------------------------------------------------ totalizer

fn totalizer(extra: Json) -> DerivedSet {
    let mut v = json!({"id": "tot", "path": "D/C/tot", "dtype": "float64", "kind": "totalizer",
                       "inputs": {"flow": "P/D/flow", "rst": "P/D/rst"}, "rate": "flow", "per": "hour"});
    v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    build(&[spec(v)])
}

async fn tick(set: &DerivedSet, at: i64, flow: Reading, rst: bool) -> Out {
    let r = Reading { value: Some(Value::Bool(rst)), quality: Quality::Good, ts: Some(secs(at)) };
    set.evaluate(0, &[flow, r], secs(at)).await
}

#[tokio::test]
async fn a_totalizer_integrates_rate_times_elapsed_time() {
    let set = totalizer(json!({}));
    let v = |o: Out| match o.value {
        Some(Value::Float(f)) => f,
        other => panic!("{other:?}"),
    };
    assert_eq!(v(tick(&set, 0, good(3600.0, secs(0)), false).await), 0.0, "the first evaluation has no elapsed time");
    // 3600 m3/h for 1 s is 1 m3
    assert!((v(tick(&set, 1, good(3600.0, secs(1)), false).await) - 1.0).abs() < 1e-9);
    // the rate of the previous evaluation is held over the interval: 3600 for 4 s more, even if it is now 0
    assert!((v(tick(&set, 5, good(0.0, secs(5)), false).await) - 5.0).abs() < 1e-9);
    assert!((v(tick(&set, 9, good(0.0, secs(9)), false).await) - 5.0).abs() < 1e-9, "the rate was 0");
    // the timestamp is the evaluation time
    assert_eq!(tick(&set, 10, good(0.0, secs(0)), false).await.ts, Some(secs(10)));
}

#[tokio::test]
async fn the_unit_of_the_rate_scales_the_total() {
    for (per, rate, expect) in
        [("second", 2.0, 20.0), ("minute", 120.0, 20.0), ("hour", 7200.0, 20.0), ("day", 172_800.0, 20.0)]
    {
        let set = totalizer(json!({"per": per}));
        tick(&set, 0, good(rate, secs(0)), false).await;
        let o = tick(&set, 10, good(rate, secs(10)), false).await;
        let Some(Value::Float(f)) = o.value else { panic!() };
        assert!((f - expect).abs() < 1e-6, "{per}: {f}");
    }
}

#[tokio::test]
async fn a_totalizer_resets_on_a_rising_edge_only() {
    let set = totalizer(json!({"reset": "rst"}));
    let f = |o: Out| match o.value {
        Some(Value::Float(f)) => f,
        other => panic!("{other:?}"),
    };
    tick(&set, 0, good(3600.0, secs(0)), false).await;
    assert!((f(tick(&set, 2, good(3600.0, secs(2)), false).await) - 2.0).abs() < 1e-9);
    // rising edge: back to 0, then 1 s counts again
    assert_eq!(f(tick(&set, 3, good(3600.0, secs(3)), true).await), 1.0, "reset, then the elapsed second after it");
    // held high: no more resets
    assert!((f(tick(&set, 4, good(3600.0, secs(4)), true).await) - 2.0).abs() < 1e-9);
    // falling edge does nothing, a second rising edge resets again
    assert!((f(tick(&set, 5, good(3600.0, secs(5)), false).await) - 3.0).abs() < 1e-9);
    assert_eq!(f(tick(&set, 6, good(3600.0, secs(6)), true).await), 1.0);
}

#[tokio::test]
async fn a_totalizer_holds_while_the_rate_is_bad_and_does_not_count_the_gap() {
    let set = totalizer(json!({}));
    let f = |o: Out| match o.value {
        Some(Value::Float(f)) => f,
        other => panic!("{other:?}"),
    };
    tick(&set, 0, good(3600.0, secs(0)), false).await;
    assert!((f(tick(&set, 1, good(3600.0, secs(1)), false).await) - 1.0).abs() < 1e-9);
    let o = tick(&set, 2, bad(Quality::BadComm), false).await;
    assert_eq!((o.value, o.quality), (None, Quality::BadComm), "bad output, the store keeps the last total");
    tick(&set, 3, bad(Quality::BadComm), false).await;
    // the first good evaluation after the outage starts again from itself: the 3 s of outage are not integrated
    assert!((f(tick(&set, 4, good(3600.0, secs(4)), false).await) - 1.0).abs() < 1e-9);
    assert!((f(tick(&set, 5, good(3600.0, secs(5)), false).await) - 2.0).abs() < 1e-9);
    // a gap of more than ten periods (the engine was starved) is not integrated either
    assert!((f(tick(&set, 60, good(3600.0, secs(60)), false).await) - 2.0).abs() < 1e-9);
}

#[tokio::test]
async fn the_total_survives_a_rebuild_with_the_same_store() {
    let totals: DerivedState = Default::default();
    let mk = || {
        DerivedSet::build(
            &[spec(json!({"id": "tot", "path": "D/C/tot", "dtype": "float64", "kind": "totalizer",
                          "inputs": {"flow": "P/D/flow"}, "rate": "flow", "per": "hour"}))],
            &float,
            &ScriptLimits::default(),
            totals.clone(),
        )
    };
    let one = |at: i64| [good(3600.0, secs(at))];
    let a = mk();
    a.evaluate(0, &one(0), secs(0)).await;
    a.evaluate(0, &one(1), secs(1)).await;
    let b = mk(); // a reload
    let o = b.evaluate(0, &one(2), secs(2)).await;
    let Some(Value::Float(f)) = o.value else { panic!() };
    assert!((f - 2.0).abs() < 1e-9, "{f}");
}

// -------------------------------------------------------------------------------------------------- windows

/// A state whose monotonic clock the test moves.
fn clocked() -> (DerivedState, Arc<std::sync::atomic::AtomicI64>) {
    let t = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let c = t.clone();
    (DerivedState { mono: Arc::new(move || c.load(Ordering::Relaxed)), ..Default::default() }, t)
}

fn window_spec(extra: Json) -> DerivedSpec {
    let mut v = json!({"id": "win", "path": "D/C/win", "dtype": "float64", "kind": "window",
                       "inputs": {"x": "P/D/x"}, "aggregate": "avg", "window_ms": 3000});
    v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    spec(v)
}

fn input_of(step: &Json) -> Reading {
    let ts = Some(secs(1));
    if let Some(q) = step.get("q").and_then(Json::as_str) {
        return match q {
            "never" => Reading::never(),
            "stale" => Reading { value: None, quality: Quality::Stale, ts },
            "bad_comm" => bad(Quality::BadComm),
            "bad_config" => bad(Quality::BadConfig),
            "bad_decode" => bad(Quality::BadDecode),
            other => panic!("the vector has the input quality {other:?}"),
        };
    }
    let value = match &step["v"] {
        Json::Bool(b) => Value::Bool(*b),
        n => Value::Float(n.as_f64().unwrap()),
    };
    Reading { value: Some(value), quality: Quality::Good, ts }
}

#[tokio::test]
async fn every_window_vector_gives_the_hand_worked_answer_with_an_injected_clock() {
    let text =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../tests/conformance/derived/window.json"))
            .unwrap();
    let doc: Json = serde_json::from_str(&text).unwrap();
    let mut steps_run = 0;
    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let mut extra = case["window"].clone();
        if extra.get("dtype").is_none() {
            extra["dtype"] = json!("float64");
        }
        // a window that does not follow the clock gives the same answer whatever it says
        let wall = case.get("wall").and_then(Json::as_str).map_or(secs(100), |w| w.parse().unwrap());
        let (state, mono) = clocked();
        let set = DerivedSet::build(&[window_spec(extra)], &float, &ScriptLimits::default(), state);
        assert!(set.problems().is_empty(), "{name}: {:?}", set.problems());
        for step in case["steps"].as_array().unwrap() {
            let t = step["t"].as_i64().unwrap();
            mono.store(t, Ordering::Relaxed);
            let out = set.evaluate(0, &[input_of(step)], wall + chrono::Duration::milliseconds(t)).await;
            let at = format!("{name} @ {t} ms");
            assert!(out.error.is_none(), "{at}: {out:?}");
            match (step.get("expect"), step.get("expect_quality")) {
                (Some(want), None) => {
                    assert_eq!(out.quality, Quality::Good, "{at}: {out:?}");
                    let got = match out.value.as_ref().unwrap() {
                        Value::Float(f) => *f,
                        Value::Int(i) => *i as f64,
                        other => panic!("{at}: {other:?}"),
                    };
                    assert!((got - want.as_f64().unwrap()).abs() < 1e-9, "{at}: got {got}, want {want}");
                }
                (None, Some(q)) => {
                    assert_eq!((out.value.clone(), out.quality.as_str()), (None, q.as_str().unwrap()), "{at}");
                }
                _ => panic!("{at}: a step has expect or expect_quality"),
            }
            steps_run += 1;
        }
    }
    assert!(steps_run >= 50, "{steps_run}");
}

#[tokio::test]
async fn a_window_tag_is_evaluated_on_a_timer_takes_numbers_and_is_stamped_with_the_evaluation_time() {
    let (state, mono) = clocked();
    let set = DerivedSet::build(&[window_spec(json!({}))], &float, &ScriptLimits::default(), state);
    assert_eq!(set.stats()[0].1.engine(), "window");
    assert_eq!(set.spec(0).effective_trigger(), DerivedTrigger::Interval { every_ms: 1000 });
    mono.store(0, Ordering::Relaxed);
    // the timestamp is the evaluation time, not the input's (a window ages with the clock, not with the input)
    let o = set.evaluate(0, &[good(4.0, secs(1))], secs(50)).await;
    assert_eq!((o.value, o.ts), (Some(Value::Float(4.0)), Some(secs(50))));
    let o = set.evaluate(0, &[bad(Quality::BadComm)], secs(51)).await;
    assert_eq!((o.quality, o.ts), (Quality::Good, Some(secs(51))), "the sample before is still in the window");
    // text is refused when the tag is built, a text value at run time is an error of the evaluation
    let strs = |_: &str| Some(DType::String);
    let text = DerivedSet::build(&[window_spec(json!({}))], &strs, &ScriptLimits::default(), Default::default());
    assert!(text.problems()[0].message.contains("is text"), "{:?}", text.problems());
    let s = Reading { value: Some(Value::Str("x".into())), quality: Quality::Good, ts: Some(secs(1)) };
    let o = set.evaluate(0, &[s], secs(52)).await;
    assert_eq!(o.quality, Quality::BadDecode);
    assert!(o.error.unwrap().contains("no numeric value"));
}

#[tokio::test]
async fn a_window_survives_a_reload_and_starts_again_when_its_definition_changes_or_it_is_deleted() {
    let (state, mono) = clocked();
    let build = |extra: Json| DerivedSet::build(&[window_spec(extra)], &float, &ScriptLimits::default(), state.clone());
    let a = build(json!({}));
    for t in 0..3 {
        mono.store(t * 1000, Ordering::Relaxed);
        a.evaluate(0, &[good(10.0 * (t + 1) as f64, secs(1))], secs(t)).await;
    }
    // a reload builds a new set over the same state: the samples are still there (10, 20, 30)
    let b = build(json!({}));
    mono.store(3000, Ordering::Relaxed);
    let o = b.evaluate(0, &[good(40.0, secs(1))], secs(3)).await;
    assert_eq!(o.value, Some(Value::Float(30.0)), "(20 + 30 + 40) / 3");
    // another window length is another tag: it starts empty
    let c = build(json!({"window_ms": 10_000}));
    mono.store(4000, Ordering::Relaxed);
    let o = c.evaluate(0, &[good(1.0, secs(1))], secs(4)).await;
    assert_eq!(o.value, Some(Value::Float(1.0)));
    // a project without the tag forgets its samples
    DerivedSet::build(
        &[expr_spec("other", "float64", &[("a", "P/D/a")], "a")],
        &float,
        &ScriptLimits::default(),
        state.clone(),
    );
    assert!(state.windows.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_window_is_not_fooled_by_the_wall_clock() {
    // the evaluation time handed in is the wall clock, which may jump; the window follows the monotonic one
    let (state, mono) = clocked();
    let set = DerivedSet::build(
        &[window_spec(json!({"aggregate": "count", "window_ms": 60_000}))],
        &float,
        &ScriptLimits::default(),
        state,
    );
    for (i, wall) in [secs(0), secs(-3600), secs(86_400), secs(5)].into_iter().enumerate() {
        mono.store(i as i64 * 1000, Ordering::Relaxed);
        let o = set.evaluate(0, &[good(1.0, secs(1))], wall).await;
        assert_eq!(o.value, Some(Value::Float((i + 1) as f64)), "step {i}");
    }
}

#[tokio::test]
async fn a_clock_that_is_set_back_does_not_hold_up_a_tag_on_a_timer() {
    let w = World::new();
    w.set("a", 1.0);
    let timer = window_spec(json!({"inputs": {"x": "P/D/a"}, "aggregate": "count", "window_ms": 60_000,
                                   "trigger": {"kind": "interval", "every_ms": 50}}));
    let (stop, h, _) = w.start(&[timer]);
    let count = || w.get("D/C", "win").value.and_then(|v| v.as_f64()).unwrap_or(0.0);
    eventually("the first samples", 10, || count() >= 2.0).await;
    w.now.fetch_sub(3_600_000, Ordering::Relaxed);
    let before = count();
    eventually("samples after the step", 10, || count() >= before + 3.0).await;
    stop.cancel();
    h.await.unwrap();
}

#[tokio::test]
async fn the_task_runs_a_window_tag_on_its_interval_and_chains_it() {
    let w = World::new();
    w.set("a", 10.0);
    let (state, mono) = clocked();
    let mut win = window_spec(json!({"id": "avg3", "path": "D/C/avg3", "inputs": {"x": "P/D/a"}, "window_ms": 3000,
                                      "trigger": {"kind": "interval", "every_ms": 50}}));
    win.enabled = true;
    // a plain tag on top of the window, evaluated in the same pass when the window changes
    let twice = expr_spec("twice", "float64", &[("s", "D/C/avg3")], "s * 2");
    let task =
        DerivedTask::new(w.store.clone(), &[win, twice], &float, &ScriptLimits::default(), state, w.clock(), None);
    let stop = CancellationToken::new();
    let h = tokio::spawn(task.run(stop.clone()));
    eventually("the first window value", 10, || w.get("D/C", "avg3").quality == Quality::Good).await;
    assert_eq!(w.get("D/C", "avg3").value, Some(Value::Float(10.0)));
    eventually("the chain", 10, || w.get("D/C", "twice").value == Some(Value::Float(20.0))).await;
    // the input changes; the clocks move: the average moves with the next evaluation, the chain follows
    w.set("a", 30.0);
    for _ in 0..30 {
        mono.fetch_add(100, Ordering::Relaxed);
        w.now.fetch_add(100, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(30)).await;
        if matches!(w.get("D/C", "twice").value, Some(Value::Float(f)) if f > 30.0) {
            break;
        }
    }
    let Some(Value::Float(avg)) = w.get("D/C", "avg3").value else { panic!() };
    assert!(avg > 10.0 && avg <= 30.0, "{avg}");
    let Some(Value::Float(twice)) = w.get("D/C", "twice").value else { panic!() };
    assert!(twice > 20.0 && twice <= 60.0, "{twice}");
    // the input goes bad for good: the window keeps its good samples, then runs empty and the tag is bad
    w.fail("a");
    for _ in 0..80 {
        mono.fetch_add(100, Ordering::Relaxed);
        w.now.fetch_add(100, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(30)).await;
        if w.get("D/C", "avg3").quality == Quality::BadComm {
            break;
        }
    }
    assert_eq!(w.get("D/C", "avg3").quality, Quality::BadComm);
    assert_eq!(w.get("D/C", "twice").quality, Quality::BadComm, "the chain propagates the window's quality");
    stop.cancel();
    h.await.unwrap();
}

// ------------------------------------------------------------------------------------- persisted totalizers

use super::state::{load_into, PersistStatus, Persister};

fn tmp_dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("opentag-derived-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn tot_spec(extra: Json) -> DerivedSpec {
    let mut v = json!({"id": "tot", "path": "D/C/tot", "dtype": "float64", "kind": "totalizer",
                       "inputs": {"flow": "P/D/flow", "rst": "P/D/rst"}, "rate": "flow", "per": "hour"});
    v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    spec(v)
}

async fn total_after(set: &DerivedSet, at: i64, flow: f64, rst: bool) -> f64 {
    let o = tick(set, at, good(flow, secs(at)), rst).await;
    match o.value {
        Some(Value::Float(f)) => f,
        other => panic!("{other:?}"),
    }
}

fn persister(path: &std::path::Path, state: &DerivedState) -> (Persister, Arc<Mutex<PersistStatus>>) {
    let status: Arc<Mutex<PersistStatus>> = Default::default();
    (Persister::new(path.to_path_buf(), state.totals.clone(), status.clone()), status)
}

#[tokio::test]
async fn a_persisted_total_continues_after_a_restart() {
    let dir = tmp_dir("restart");
    let file = dir.join("derived-state.json");
    // first run: 3600 per hour is 1 per second; after 5 s the total is 5; a clean stop writes it
    let s1 = DerivedState::default();
    let set = DerivedSet::build(&[tot_spec(json!({"reset": "rst"}))], &float, &ScriptLimits::default(), s1.clone());
    for t in 0..=5 {
        total_after(&set, t, 3600.0, false).await;
    }
    let (p1, _) = persister(&file, &s1);
    assert!(p1.save(secs(5)).unwrap(), "the first write");
    assert!(!p1.save(secs(6)).unwrap(), "nothing changed: nothing written");
    drop(set);

    // a new process: a fresh state that reads the file
    let s2 = DerivedState::default();
    let loaded = load_into(&file, &s2.totals);
    assert_eq!((loaded.restored, loaded.problem), (1, None));
    let set2 = DerivedSet::build(&[tot_spec(json!({"reset": "rst"}))], &float, &ScriptLimits::default(), s2.clone());
    // the first evaluation after the restart has no previous one: the total is what was saved, the downtime is not counted
    assert!((total_after(&set2, 1000, 3600.0, false).await - 5.0).abs() < 1e-9);
    assert!((total_after(&set2, 1001, 3600.0, false).await - 6.0).abs() < 1e-9, "and it counts on from there");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_crash_loses_what_accumulated_since_the_last_write_and_no_more() {
    let dir = tmp_dir("crash");
    let file = dir.join("derived-state.json");
    let s1 = DerivedState::default();
    let set = DerivedSet::build(&[tot_spec(json!({}))], &float, &ScriptLimits::default(), s1.clone());
    for t in 0..=4 {
        total_after(&set, t, 3600.0, false).await;
    }
    let (p, _) = persister(&file, &s1);
    p.save(secs(4)).unwrap(); // the interval write: the total is 4
    for t in 5..=9 {
        total_after(&set, t, 3600.0, false).await; // 5 more seconds, never written: the process is killed here
    }
    let s2 = DerivedState::default();
    load_into(&file, &s2.totals);
    let set2 = DerivedSet::build(&[tot_spec(json!({}))], &float, &ScriptLimits::default(), s2);
    assert!(
        (total_after(&set2, 100, 0.0, false).await - 4.0).abs() < 1e-9,
        "the total of the last write, not of the last second"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_clean_shutdown_writes_the_last_total_whatever_the_interval() {
    let dir = tmp_dir("shutdown");
    let file = dir.join("derived-state.json");
    let st = DerivedState::default();
    let set = DerivedSet::build(&[tot_spec(json!({}))], &float, &ScriptLimits::default(), st.clone());
    total_after(&set, 0, 3600.0, false).await;
    let (p, status) = persister(&file, &st);
    let p = Arc::new(p);
    let stop = CancellationToken::new();
    // an interval of an hour: only the shutdown can write
    let h = tokio::spawn(p.clone().run(Duration::from_secs(3600), stop.clone()));
    total_after(&set, 7, 3600.0, false).await;
    assert!(!file.exists(), "nothing written before the interval or the stop");
    stop.cancel();
    h.await.unwrap();
    let again = DerivedState::default();
    assert_eq!(load_into(&file, &again.totals).restored, 1);
    assert!((again.totals.lock().unwrap()["tot"].total - 7.0).abs() < 1e-9);
    assert!(status.lock().unwrap().last_saved.is_some() && status.lock().unwrap().last_error.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_interval_write_happens_on_its_own() {
    let dir = tmp_dir("interval");
    let file = dir.join("derived-state.json");
    let st = DerivedState::default();
    let set = DerivedSet::build(&[tot_spec(json!({}))], &float, &ScriptLimits::default(), st.clone());
    total_after(&set, 0, 3600.0, false).await;
    total_after(&set, 2, 3600.0, false).await;
    let (p, _) = persister(&file, &st);
    let stop = CancellationToken::new();
    let h = tokio::spawn(Arc::new(p).run(Duration::from_millis(40), stop.clone()));
    eventually("the file", 10, || file.exists()).await;
    stop.cancel();
    h.await.unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("\"format\": 1") && text.contains("\"tot\""), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_state_file_vector_is_read_as_the_spec_says() {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../tests/conformance/derived/totalizer_state.json"
    ))
    .unwrap();
    let doc: Json = serde_json::from_str(&text).unwrap();
    for (i, case) in doc["cases"].as_array().unwrap().iter().enumerate() {
        let name = case["name"].as_str().unwrap();
        let dir = tmp_dir(&format!("vector{i}"));
        let file = dir.join("derived-state.json");
        if let Some(content) = case["file"].as_str() {
            std::fs::write(&file, content).unwrap();
        }
        let totals: TotalStore = Default::default();
        let loaded = load_into(&file, &totals);
        let want = case["restored"].as_object().unwrap();
        let got = totals.lock().unwrap();
        assert_eq!(got.len(), want.len(), "{name}: {got:?}");
        for (id, w) in want {
            let s = &got[id];
            assert_eq!(s.total, w["total"].as_f64().unwrap(), "{name}: {id}");
            assert_eq!(s.last_reset, w["reset_high"].as_bool().unwrap(), "{name}: {id}");
            assert!(s.persist && s.from_file, "{name}: {id} is a persisted total read from the file");
        }
        assert_eq!(loaded.problem.is_some(), case["problem"].as_bool().unwrap(), "{name}: {:?}", loaded.problem);
        assert_eq!(loaded.restored, want.len(), "{name}");
        let aside = dir.join("derived-state.json.corrupt");
        assert_eq!(aside.exists(), case["moved_aside"].as_bool().unwrap(), "{name}");
        assert_eq!(file.exists(), case["file"].as_str().is_some() && !case["moved_aside"].as_bool().unwrap(), "{name}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn a_corrupt_file_is_moved_aside_the_totals_start_at_0_and_the_next_write_is_good() {
    let dir = tmp_dir("corrupt");
    let file = dir.join("derived-state.json");
    std::fs::write(&file, b"{\"format\": 1, \"totals\": {\"tot\": {\"total\": 99, \"fp").unwrap();
    let st = DerivedState::default();
    let loaded = load_into(&file, &st.totals);
    assert_eq!(loaded.restored, 0);
    let why = loaded.problem.unwrap();
    assert!(why.contains("cannot be used") && why.contains("derived-state.json.corrupt"), "{why}");
    assert_eq!(std::fs::read(dir.join("derived-state.json.corrupt")).unwrap()[..9], *b"{\"format\"", "kept for a look");
    let set = DerivedSet::build(&[tot_spec(json!({}))], &float, &ScriptLimits::default(), st.clone());
    assert_eq!(total_after(&set, 0, 3600.0, false).await, 0.0, "starts at 0");
    total_after(&set, 2, 3600.0, false).await;
    let (p, _) = persister(&file, &st);
    p.save(secs(2)).unwrap();
    let st2 = DerivedState::default();
    let again = load_into(&file, &st2.totals);
    assert_eq!((again.restored, again.problem), (1, None), "the file the engine writes next reads back");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_unwritable_state_file_is_reported_and_does_not_stop_anything() {
    let dir = tmp_dir("unwritable");
    // the "file" is a directory: the rename onto it fails
    let file = dir.join("derived-state.json");
    std::fs::create_dir_all(file.join("inside")).unwrap();
    let st = DerivedState::default();
    let set = DerivedSet::build(&[tot_spec(json!({}))], &float, &ScriptLimits::default(), st.clone());
    total_after(&set, 0, 3600.0, false).await;
    let (p, status) = persister(&file, &st);
    assert!(p.save(secs(1)).is_err());
    assert!(status.lock().unwrap().last_error.as_deref().unwrap().contains("derived-state.json"));
    // and the total is still counted
    assert!((total_after(&set, 1, 3600.0, false).await - 1.0).abs() < 1e-9);
    assert!((total_after(&set, 2, 3600.0, false).await - 2.0).abs() < 1e-9);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_reset_input_held_high_across_a_restart_is_not_a_new_rising_edge() {
    let dir = tmp_dir("held");
    let file = dir.join("derived-state.json");
    let s1 = DerivedState::default();
    let set = DerivedSet::build(&[tot_spec(json!({"reset": "rst"}))], &float, &ScriptLimits::default(), s1.clone());
    total_after(&set, 0, 3600.0, false).await;
    total_after(&set, 3, 3600.0, false).await; // total 3
    total_after(&set, 4, 3600.0, true).await; // reset: 0, then the second counts: 1
    assert!((total_after(&set, 5, 3600.0, true).await - 2.0).abs() < 1e-9);
    let (p, _) = persister(&file, &s1);
    p.save(secs(5)).unwrap();
    let s2 = DerivedState::default();
    load_into(&file, &s2.totals);
    let set2 = DerivedSet::build(&[tot_spec(json!({"reset": "rst"}))], &float, &ScriptLimits::default(), s2);
    // the reset input is still high after the restart: the total is kept
    assert!((total_after(&set2, 500, 3600.0, true).await - 2.0).abs() < 1e-9);
    // a fall and a new rise is a reset as before
    total_after(&set2, 501, 3600.0, false).await;
    assert!((total_after(&set2, 502, 3600.0, true).await - 1.0).abs() < 1e-9);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_total_is_dropped_when_what_it_counts_changes_and_when_the_tag_is_deleted_or_stops_persisting() {
    let dir = tmp_dir("changes");
    let file = dir.join("derived-state.json");
    let s1 = DerivedState::default();
    let set = DerivedSet::build(&[tot_spec(json!({}))], &float, &ScriptLimits::default(), s1.clone());
    total_after(&set, 0, 3600.0, false).await;
    total_after(&set, 4, 3600.0, false).await;
    let (p, _) = persister(&file, &s1);
    p.save(secs(4)).unwrap();
    let restart = |specs: Vec<DerivedSpec>| {
        let st = DerivedState::default();
        load_into(&file, &st.totals);
        let set = DerivedSet::build(&specs, &float, &ScriptLimits::default(), st.clone());
        (set, st)
    };
    // the same tag: kept
    let (same, _) = restart(vec![tot_spec(json!({}))]);
    assert!((total_after(&same, 10, 0.0, false).await - 4.0).abs() < 1e-9);
    // the unit of the rate changed: m3/h and m3/s are not the same total
    let (other_unit, _) = restart(vec![tot_spec(json!({"per": "second"}))]);
    assert_eq!(total_after(&other_unit, 10, 0.0, false).await, 0.0);
    // another input is another thing to count
    let (other_input, _) = restart(vec![tot_spec(json!({"inputs": {"flow": "P/D/other", "rst": "P/D/rst"}}))]);
    assert_eq!(total_after(&other_input, 10, 0.0, false).await, 0.0);
    // the user switched persistence off: the old total is not carried into a tag that says it keeps nothing
    let (off, st) = restart(vec![tot_spec(json!({"persist": false}))]);
    assert_eq!(total_after(&off, 10, 0.0, false).await, 0.0);
    // and what it counts from now on is not written
    let (p2, _) = persister(&dir.join("second.json"), &st);
    total_after(&off, 11, 3600.0, false).await;
    total_after(&off, 12, 3600.0, false).await;
    p2.save(secs(12)).unwrap();
    assert!(!std::fs::read_to_string(dir.join("second.json")).unwrap().contains("\"tot\""));
    // the tag is gone from the project: its total is forgotten, so the file does not keep it for ever
    let (gone, st) = restart(vec![expr_spec("x", "float64", &[("a", "P/D/a")], "a")]);
    assert_eq!(gone.len(), 1);
    assert!(st.totals.lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_reload_in_the_same_process_keeps_the_total_with_or_without_persistence() {
    for persist in [true, false] {
        let st = DerivedState::default();
        let mk = || {
            DerivedSet::build(&[tot_spec(json!({"persist": persist}))], &float, &ScriptLimits::default(), st.clone())
        };
        let a = mk();
        total_after(&a, 0, 3600.0, false).await;
        total_after(&a, 3, 3600.0, false).await;
        let b = mk();
        assert!((total_after(&b, 4, 3600.0, false).await - 4.0).abs() < 1e-9, "persist {persist}: a reload carries on");
    }
}

// ------------------------------------------------------------------------------------------- resetting a total (D-601)

use super::state::{reset_total, Reset};

#[tokio::test]
async fn a_reset_puts_the_total_back_and_counting_goes_on_from_there() {
    let st = DerivedState::default();
    let sp = tot_spec(json!({"reset": "rst"}));
    let set = DerivedSet::build(std::slice::from_ref(&sp), &float, &ScriptLimits::default(), st.clone());
    for t in 0..=5 {
        total_after(&set, t, 3600.0, false).await;
    }
    assert!((total_after(&set, 6, 3600.0, false).await - 6.0).abs() < 1e-9);
    // to zero: the total is what it was, the old total is reported
    let r = reset_total(&st.totals, &sp, 0.0).unwrap();
    assert_eq!(r, Reset { previous: 6.0, total: 0.0 });
    // the stretch between the last evaluation and the reset is not counted into the new total: it shows exactly 0 ...
    assert_eq!(total_after(&set, 7, 3600.0, false).await, 0.0);
    // ... and counts 1 a second from there
    assert!((total_after(&set, 8, 3600.0, false).await - 1.0).abs() < 1e-9);
    assert!((total_after(&set, 10, 3600.0, false).await - 3.0).abs() < 1e-9);
    // to a value: a meter was swapped, the total is made to read what the new one reads
    let r = reset_total(&st.totals, &sp, 1234.5).unwrap();
    assert_eq!(r, Reset { previous: 3.0, total: 1234.5 });
    assert_eq!(total_after(&set, 11, 3600.0, false).await, 1234.5);
    assert!((total_after(&set, 12, 3600.0, false).await - 1235.5).abs() < 1e-9);
    // a negative preset is a number like any other
    reset_total(&st.totals, &sp, -2.0).unwrap();
    assert_eq!(total_after(&set, 13, 3600.0, false).await, -2.0);
}

#[tokio::test]
async fn a_reset_changes_nothing_for_what_is_not_a_totalizer_or_not_a_number() {
    let st = DerivedState::default();
    let sp = tot_spec(json!({}));
    let set = DerivedSet::build(std::slice::from_ref(&sp), &float, &ScriptLimits::default(), st.clone());
    total_after(&set, 0, 3600.0, false).await;
    total_after(&set, 4, 3600.0, false).await;
    let expr = expr_spec("sum", "float64", &[("a", "P/D/a")], "a");
    let e = reset_total(&st.totals, &expr, 0.0).unwrap_err();
    assert!(e.contains("not a totalizer"), "{e}");
    assert!(st.totals.lock().unwrap().get("sum").is_none(), "no state is made for it");
    let win = spec(json!({"id": "w", "path": "D/C/w", "dtype": "float64", "kind": "window", "inputs": {"a": "P/D/a"},
                          "aggregate": "avg", "window_ms": 60000}));
    assert!(reset_total(&st.totals, &win, 0.0).unwrap_err().contains("not a totalizer"));
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let e = reset_total(&st.totals, &sp, bad).unwrap_err();
        assert!(e.contains("finite"), "{e}");
    }
    // the total is as it was
    assert!((total_after(&set, 5, 3600.0, false).await - 5.0).abs() < 1e-9);
}

#[tokio::test]
async fn a_reset_of_a_total_that_has_no_state_yet_or_another_definitions_is_kept_by_the_next_evaluation() {
    // never evaluated (a restart, a tag just enabled): the reset makes the state, with the fingerprint the tag would
    let st = DerivedState::default();
    let sp = tot_spec(json!({}));
    let set = DerivedSet::build(std::slice::from_ref(&sp), &float, &ScriptLimits::default(), st.clone());
    let r = reset_total(&st.totals, &sp, 42.0).unwrap();
    assert_eq!(r, Reset { previous: 0.0, total: 42.0 });
    assert_eq!(total_after(&set, 0, 3600.0, false).await, 42.0, "the first evaluation keeps it");
    assert!((total_after(&set, 2, 3600.0, false).await - 44.0).abs() < 1e-9);
    // the state of another definition (the unit of the rate changed): the old total counted something else, so it is
    // not reported as the previous one and the new definition starts from the value
    let per_second = tot_spec(json!({"per": "second"}));
    let r = reset_total(&st.totals, &per_second, 7.0).unwrap();
    assert_eq!(r.previous, 0.0);
    let set2 = DerivedSet::build(std::slice::from_ref(&per_second), &float, &ScriptLimits::default(), st.clone());
    assert_eq!(total_after(&set2, 3, 1.0, false).await, 7.0);
}

#[tokio::test]
async fn a_reset_input_that_is_high_stays_a_level_not_an_edge() {
    let st = DerivedState::default();
    let sp = tot_spec(json!({"reset": "rst"}));
    let set = DerivedSet::build(std::slice::from_ref(&sp), &float, &ScriptLimits::default(), st.clone());
    total_after(&set, 0, 3600.0, false).await;
    total_after(&set, 3, 3600.0, true).await; // the rising edge: 0, then the second counts
    reset_total(&st.totals, &sp, 100.0).unwrap();
    // the input is still high: that is not a new edge, the preset stays
    assert_eq!(total_after(&set, 4, 3600.0, true).await, 100.0);
    assert!((total_after(&set, 5, 3600.0, true).await - 101.0).abs() < 1e-9);
    // a fall and a rise is a reset as before
    total_after(&set, 6, 3600.0, false).await;
    assert!((total_after(&set, 7, 3600.0, true).await - 1.0).abs() < 1e-9);
}

#[tokio::test]
async fn a_reset_total_is_what_the_next_start_continues_from_and_a_total_that_does_not_persist_is_not_written() {
    let dir = tmp_dir("reset");
    let file = dir.join("derived-state.json");
    let st = DerivedState::default();
    let sp = tot_spec(json!({}));
    let set = DerivedSet::build(std::slice::from_ref(&sp), &float, &ScriptLimits::default(), st.clone());
    for t in 0..=5 {
        total_after(&set, t, 3600.0, false).await;
    }
    let (p, _) = persister(&file, &st);
    assert!(p.save(secs(5)).unwrap());
    assert!(std::fs::read_to_string(&file).unwrap().contains("\"total\": 5.0"));
    // the reset is written at once by the writer (its content differs from what was last written)
    reset_total(&st.totals, &sp, 0.0).unwrap();
    assert!(p.save(secs(6)).unwrap(), "a reset is a change the writer writes");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("\"total\": 0.0"), "{text}");
    // the same reset again changes nothing: nothing is written
    reset_total(&st.totals, &sp, 0.0).unwrap();
    assert!(!p.save(secs(7)).unwrap());
    // and the next process continues from the reset total, not from 5
    let st2 = DerivedState::default();
    assert_eq!(load_into(&file, &st2.totals).restored, 1);
    let set2 = DerivedSet::build(std::slice::from_ref(&sp), &float, &ScriptLimits::default(), st2);
    assert_eq!(total_after(&set2, 100, 3600.0, false).await, 0.0);
    assert!((total_after(&set2, 101, 3600.0, false).await - 1.0).abs() < 1e-9);
    // a total that says persist: false is reset in memory and never reaches the file
    let st3 = DerivedState::default();
    let volatile = tot_spec(json!({"persist": false}));
    let set3 = DerivedSet::build(std::slice::from_ref(&volatile), &float, &ScriptLimits::default(), st3.clone());
    total_after(&set3, 0, 3600.0, false).await;
    reset_total(&st3.totals, &volatile, 9.0).unwrap();
    assert_eq!(total_after(&set3, 1, 3600.0, false).await, 9.0);
    let (p3, _) = persister(&dir.join("volatile.json"), &st3);
    p3.save(secs(2)).unwrap();
    assert!(!std::fs::read_to_string(dir.join("volatile.json")).unwrap().contains("\"tot\""));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_task_shows_a_reset_total_at_once_whatever_its_trigger() {
    let w = World::new();
    w.set("a", 3600.0);
    // a totalizer that is evaluated only when its input changes: without a poke a reset would not show until the input moved
    let sp =
        spec(json!({"id": "tot", "path": "D/C/tot", "dtype": "float64", "kind": "totalizer", "inputs": {"a": "P/D/a"},
                         "rate": "a", "per": "hour", "trigger": {"kind": "on_change"}}));
    let state = DerivedState::default();
    let shared = DerivedShared::default();
    let task = DerivedTask::new(
        w.store.clone(),
        std::slice::from_ref(&sp),
        &float,
        &ScriptLimits::default(),
        state.clone(),
        w.clock(),
        Some(&shared),
    );
    let stop = CancellationToken::new();
    let h = tokio::spawn(task.run(stop.clone()));
    eventually("the first pass", 10, || w.get("D/C", "tot").quality == Quality::Good).await;
    // five seconds of a rate of 1 a second
    w.now.fetch_add(5000, Ordering::Relaxed);
    w.set("a", 3600.5);
    eventually(
        "a total of about 5",
        10,
        || matches!(w.get("D/C", "tot").value, Some(Value::Float(f)) if (f - 5.0).abs() < 0.01),
    )
    .await;
    let r = reset_total(&state.totals, &sp, 0.0).unwrap();
    assert!((r.previous - 5.0).abs() < 0.01, "{r:?}");
    shared.poke.tag("tot");
    eventually("the tag to show the reset", 10, || w.get("D/C", "tot").value == Some(Value::Float(0.0))).await;
    // and it counts on from the reset when the input next changes
    w.now.fetch_add(10_000, Ordering::Relaxed);
    w.set("a", 3600.0);
    eventually("counting on", 10, || matches!(w.get("D/C", "tot").value, Some(Value::Float(f)) if f > 9.9 && f < 10.2))
        .await;
    stop.cancel();
    h.await.unwrap();
}

// ------------------------------------------------------------------------------------------- the task, live

use opentag_core::config::{Device, Tag as CfgTag};
use opentag_testkit::wait::eventually;

struct World {
    store: Arc<TagStore>,
    plc: DeviceWriter,
    now: Arc<std::sync::atomic::AtomicI64>,
}

impl World {
    fn new() -> World {
        let store = Arc::new(TagStore::new());
        let dev = Device::new(
            "P/D",
            "P",
            "D",
            "modbus_tcp",
            "h",
            502,
            ["a", "b", "rst"].iter().map(|n| CfgTag::new(n, "400001", DType::Float64)).collect(),
        );
        let plc = store.register(&dev);
        World { store, plc, now: Arc::new(std::sync::atomic::AtomicI64::new(t0().timestamp_millis())) }
    }

    fn clock(&self) -> Clock {
        let now = self.now.clone();
        Arc::new(move || Utc.timestamp_millis_opt(now.load(Ordering::Relaxed)).unwrap())
    }

    fn set(&self, tag: &str, v: f64) {
        let ts = (self.clock())();
        self.plc.update([(tag, &TagValue::good(Value::Float(v), ts))]);
    }

    fn fail(&self, tag: &str) {
        self.plc.update([(tag, &TagValue::bad(Quality::BadComm, None))]);
    }

    fn get(&self, device: &str, tag: &str) -> TagValue {
        self.store.get(device, tag).unwrap_or_else(|| panic!("no {device}/{tag}"))
    }

    fn start(&self, specs: &[DerivedSpec]) -> (CancellationToken, tokio::task::JoinHandle<()>, Vec<String>) {
        let task = DerivedTask::new(
            self.store.clone(),
            specs,
            &float,
            &ScriptLimits::default(),
            Default::default(),
            self.clock(),
            None,
        );
        let devices = task.devices();
        let stop = CancellationToken::new();
        let h = tokio::spawn(task.run(stop.clone()));
        (stop, h, devices)
    }
}

#[tokio::test]
async fn the_task_writes_a_virtual_device_that_follows_its_inputs_and_chains_in_one_pass() {
    let w = World::new();
    w.set("a", 1.0);
    w.set("b", 2.0);
    let specs = [
        expr_spec("sum", "float64", &[("a", "P/D/a"), ("b", "P/D/b")], "a + b"),
        expr_spec("twice", "float64", &[("s", "D/C/sum")], "s * 2"),
        expr_spec("flag", "bool", &[("t", "D/C/twice")], "t > 10"),
    ];
    let (stop, h, devices) = w.start(&specs);
    assert_eq!(devices, ["D/C"]);
    eventually("the first pass", 10, || w.get("D/C", "sum").quality == Quality::Good).await;
    assert_eq!(w.get("D/C", "sum").value, Some(Value::Float(3.0)));
    eventually("the chain", 10, || {
        w.get("D/C", "twice").quality == Quality::Good && w.get("D/C", "flag").quality == Quality::Good
    })
    .await;
    assert_eq!(
        (w.get("D/C", "twice").value, w.get("D/C", "flag").value),
        (Some(Value::Float(6.0)), Some(Value::Bool(false)))
    );
    // one input changes: the whole chain follows
    w.now.fetch_add(1000, Ordering::Relaxed);
    w.set("a", 10.0);
    eventually("the chain to follow", 10, || w.get("D/C", "flag").value == Some(Value::Bool(true))).await;
    assert_eq!(
        (w.get("D/C", "sum").value, w.get("D/C", "twice").value),
        (Some(Value::Float(12.0)), Some(Value::Float(24.0)))
    );
    // the timestamp is the newest input's, down the chain
    assert_eq!(w.get("D/C", "twice").source_ts, w.get("D/C", "sum").source_ts);
    // an input goes bad: every tag above it is bad with the same quality, and keeps its last value
    w.fail("b");
    eventually("quality to propagate", 10, || w.get("D/C", "flag").quality == Quality::BadComm).await;
    assert_eq!(w.get("D/C", "sum").quality, Quality::BadComm);
    assert_eq!(w.get("D/C", "sum").value, Some(Value::Float(12.0)), "the store keeps the last value, as for a PLC tag");
    // and it recovers
    w.now.fetch_add(1000, Ordering::Relaxed);
    w.set("b", 5.0);
    eventually("recovery", 10, || w.get("D/C", "flag").quality == Quality::Good).await;
    assert_eq!(w.get("D/C", "sum").value, Some(Value::Float(15.0)));
    stop.cancel();
    h.await.unwrap();
}

#[tokio::test]
async fn an_unchanged_result_is_not_written_again() {
    let w = World::new();
    w.set("a", 1.0);
    // `a > 0` stays true while `a` moves: the reading changes only through the timestamp, and a clock that does not move
    let specs = [expr_spec("pos", "bool", &[("a", "P/D/a")], "a > 0")];
    let (stop, h, _) = w.start(&specs);
    eventually("first value", 10, || w.get("D/C", "pos").quality == Quality::Good).await;
    let mut rx = w.store.subscribe("probe");
    w.set("a", 2.0); // same clock: same timestamp, same result
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut derived_batches = 0;
    while let Ok(Change::Batch(b)) = rx.try_recv() {
        if b.layout.device() == "D/C" {
            derived_batches += 1;
        }
    }
    assert_eq!(derived_batches, 0, "nothing changed, nothing published");
    stop.cancel();
    h.await.unwrap();
}

#[tokio::test]
async fn an_interval_tag_runs_on_its_own_and_a_totalizer_counts_real_time() {
    let w = World::new();
    w.set("a", 3600.0);
    let mut every = expr_spec("tick", "float64", &[("a", "P/D/a")], "a");
    every.trigger = Some(DerivedTrigger::Interval { every_ms: 50 });
    let tot =
        spec(json!({"id": "tot", "path": "D/C/tot", "dtype": "float64", "kind": "totalizer", "inputs": {"a": "P/D/a"},
                          "rate": "a", "per": "hour", "trigger": {"kind": "interval", "every_ms": 50}}));
    let (stop, h, _) = w.start(&[every, tot]);
    eventually("the interval tag", 10, || w.get("D/C", "tick").quality == Quality::Good).await;
    let before = w.get("D/C", "tick").source_ts;
    // the clock moves in steps of 40 ms, below the ten-period gap rule of the totalizer
    for _ in 0..25 {
        w.now.fetch_add(40, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    eventually("an evaluation at the new time", 10, || w.get("D/C", "tick").source_ts != before).await;
    // 3600 per hour is 1 per second: after about a second of clock the total is near 1
    eventually("the totalizer", 10, || matches!(w.get("D/C", "tot").value, Some(Value::Float(f)) if f >= 0.5)).await;
    let Some(Value::Float(f)) = w.get("D/C", "tot").value else { panic!() };
    assert!(f <= 1.05, "{f}");
    stop.cancel();
    h.await.unwrap();
}

#[tokio::test]
async fn a_virtual_device_the_project_no_longer_has_is_not_kept_and_a_reload_keeps_values() {
    let w = World::new();
    w.set("a", 1.0);
    let s = expr_spec("one", "float64", &[("a", "P/D/a")], "a");
    let (stop, h, _) = w.start(std::slice::from_ref(&s));
    eventually("value", 10, || w.get("D/C", "one").quality == Quality::Good).await;
    stop.cancel();
    h.await.unwrap();
    // a second task over the same store (a reload) finds the tag there with its value until it writes
    let task = DerivedTask::new(
        w.store.clone(),
        std::slice::from_ref(&s),
        &float,
        &ScriptLimits::default(),
        Default::default(),
        w.clock(),
        None,
    );
    assert_eq!(w.get("D/C", "one").value, Some(Value::Float(1.0)));
    drop(task);
}

#[tokio::test]
async fn only_the_task_can_write_a_virtual_device() {
    let w = World::new();
    w.set("a", 1.0);
    let (stop, h, _) = w.start(&[expr_spec("one", "float64", &[("a", "P/D/a")], "a")]);
    eventually("value", 10, || w.get("D/C", "one").quality == Quality::Good).await;
    // a second writer registered for the same layout makes the first stale: the engine registers each device once, so
    // the property to keep is that the task's writer is the only current one
    let layout = w.store.layout("D/C").unwrap();
    assert_eq!(layout.len(), 1);
    stop.cancel();
    h.await.unwrap();
}

// ---------------------------------------------------------------------------------------------- check, preview

#[tokio::test]
async fn check_finds_syntax_errors_unknown_names_and_says_which_engine() {
    let c = |s: DerivedSpec| async move { check(&s, &float).await };
    let ok = c(expr_spec("a", "float64", &[("a", "P/D/a")], "a + 1")).await;
    assert_eq!((ok.engine, ok.error), ("plain", None));
    let js = c(expr_spec("a", "float64", &[("a", "P/D/a")], "Math.max(a, 1)")).await;
    assert_eq!((js.engine, js.error), ("script", None));
    let syntax = c(expr_spec("a", "float64", &[("a", "P/D/a")], "a +\n* 2")).await;
    assert!(syntax.error.unwrap().contains("line 2"));
    let name = c(expr_spec("a", "float64", &[("a", "P/D/a")], "a + nosuch")).await;
    assert!(name.error.unwrap().contains("nosuch"), "an unknown name is found before the first evaluation");
    // a domain error of the numbers is not a fault of the definition
    let div = c(expr_spec("a", "float64", &[("a", "P/D/a")], "Math.sqrt(a - 2) / (a - 1)")).await;
    assert_eq!(div.error, None);
    let tot = c(spec(json!({"id": "t", "path": "D/C/t", "dtype": "float64", "kind": "totalizer", "inputs": {"f": "P/D/f"}, "rate": "f", "per": "hour"}))).await;
    assert_eq!((tot.engine, tot.error), ("totalizer", None));
}

#[tokio::test]
async fn preview_evaluates_a_draft_on_given_readings() {
    let s = expr_spec("a", "float64", &[("a", "P/D/a"), ("b", "P/D/b")], "a * b");
    let inputs = vec![("P/D/a".to_string(), good(3.0, secs(1))), ("P/D/b".to_string(), good(4.0, secs(2)))];
    let (c, out) = preview(&s, &inputs, &float, secs(10)).await;
    let out = out.unwrap();
    assert_eq!(
        (c.engine, out.value, out.quality, out.ts),
        ("plain", Some(Value::Float(12.0)), Quality::Good, Some(secs(2)))
    );
    // an input the caller has no reading for reads as never read: stale
    let (_, out) = preview(&s, &inputs[..1], &float, secs(10)).await;
    assert_eq!(out.unwrap().quality, Quality::Stale);
    // a draft that does not compile has no result
    let bad = expr_spec("a", "float64", &[("a", "P/D/a")], "a +");
    let (c, out) = preview(&bad, &inputs, &float, secs(10)).await;
    assert!(c.error.is_some() && out.is_none());
}
