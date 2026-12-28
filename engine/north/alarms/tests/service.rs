//! The service with its file: readings in, records out, acknowledgement, restart, reconfiguration, history queries.

use std::path::PathBuf;

use chrono::{TimeZone, Utc};

use opentag_alarms::{AckError, AckFailure, ActiveQuery, AlarmState, Event, Filter, HistoryQuery, Now, Service, Sort};
use opentag_core::config::alarms::{AlarmKind, AlarmSpec, AlarmsNodeCfg, ConditionKind, LimitSpec, Limits};
use opentag_core::config::{Channel, DType, Device, Tag};
use opentag_core::value::{Quality, TagValue, Value};

const D: &str = "Plant/PLC1";

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("opentag-alarms-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn file(&self) -> PathBuf {
        self.0.join("alarms.sqlite")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn channels() -> Vec<Channel> {
    let tags = vec![Tag::new("LEVEL", "400001", DType::Float32), Tag::new("TRIP", "000001", DType::Bool)];
    let device = Device::new(D, "Plant", "PLC1", "simulator", "192.0.2.10", 1, tags);
    vec![Channel { name: "Plant".into(), enabled: true, description: None, devices: vec![device] }]
}

fn level() -> AlarmSpec {
    AlarmSpec {
        limits: Some(Limits { hi: Some(LimitSpec::at(80.0)), hihi: Some(LimitSpec::at(95.0)), ..Default::default() }),
        deadband: 1.0,
        ..AlarmSpec::new("level", "Plant/PLC1/LEVEL", AlarmKind::Limit)
    }
}

fn trip() -> AlarmSpec {
    AlarmSpec { severity: Some(900), ..AlarmSpec::new("trip", "Plant/PLC1/TRIP", AlarmKind::Digital) }
}

fn at(s: u32) -> Now {
    Now { ms: i64::from(s) * 1000, utc: Utc.with_ymd_and_hms(2026, 12, 3, 10, 0, s).unwrap() }
}

fn open(dir: &Dir, defs: &[AlarmSpec]) -> std::sync::Arc<Service> {
    let cfg = AlarmsNodeCfg::default();
    let s = Service::open(&dir.file(), &cfg).unwrap();
    s.configure(defs, &channels(), &cfg, at(0));
    s
}

fn feed(s: &Service, tag: &str, v: Value, sec: u32) -> Vec<(String, Event)> {
    let tv = TagValue::good(v, at(sec).utc);
    s.observe(D, [(tag, &tv)], at(sec)).into_iter().map(|r| (r.record.key, r.event)).collect()
}

fn level_to(s: &Service, v: f64, sec: u32) -> Vec<(String, Event)> {
    feed(s, "LEVEL", Value::Float(v), sec)
}

fn standing(s: &Service) -> Vec<(String, AlarmState)> {
    s.standing().into_iter().map(|r| (r.key, r.state)).collect()
}

fn ok_audit(_: &opentag_alarms::Record) -> Result<(), String> {
    Ok(())
}

#[test]
fn readings_make_records_and_history_and_acknowledgement_names_the_user() {
    let dir = Dir::new("basic");
    let s = open(&dir, &[level(), trip()]);
    assert_eq!(s.watched()[D].len(), 2);
    assert!(level_to(&s, 50.0, 1).is_empty());
    assert_eq!(level_to(&s, 85.5, 2), [("level:hi".to_string(), Event::Activated)]);
    assert!(level_to(&s, 86.0, 3).is_empty(), "no new row while nothing changes");
    let r = &s.standing()[0];
    assert_eq!((r.state, r.severity, r.occurrence), (AlarmState::Active, 600, 1));
    assert_eq!(r.value, serde_json::json!(85.5), "the value at the change");
    assert_eq!(r.active_since.as_deref(), Some("2026-12-03T10:00:02.000Z"));
    assert_eq!(r.message, "LEVEL HI limit 80");

    let mut audited = Vec::new();
    let acked = s
        .ack("level:hi", Some(1), "operator1", Some("seen"), at(4), |r| {
            audited.push((r.key.clone(), r.state));
            Ok(())
        })
        .unwrap();
    assert_eq!(audited, [("level:hi".to_string(), AlarmState::Active)], "audited before the change");
    assert_eq!(
        (acked.state, acked.ack_by.as_deref(), acked.comment.as_deref()),
        (AlarmState::Acknowledged, Some("operator1"), Some("seen"))
    );
    assert_eq!(acked.ack_at.as_deref(), Some("2026-12-03T10:00:04.000Z"));
    assert_eq!(level_to(&s, 10.0, 5), [("level:hi".to_string(), Event::Cleared)]);
    assert!(s.standing().is_empty());

    let (rows, next) = s.history(&HistoryQuery::default()).unwrap();
    assert_eq!(next, None);
    let events: Vec<(Event, Option<&str>)> = rows.iter().map(|r| (r.event, r.who.as_deref())).collect();
    assert_eq!(events, [(Event::Cleared, None), (Event::Acknowledged, Some("operator1")), (Event::Activated, None)]);
}

#[test]
fn a_follower_sees_every_row_committed_after_it_subscribed_in_order() {
    let dir = Dir::new("follow");
    let s = open(&dir, &[level()]);
    assert!(level_to(&s, 85.5, 1).len() == 1, "raised before anybody follows");
    let mut rx = s.subscribe();
    assert!(rx.try_recv().is_err(), "the row of before is not replayed");
    s.ack("level:hi", Some(1), "operator1", Some("seen"), at(2), ok_audit).unwrap();
    assert_eq!(level_to(&s, 10.0, 3).len(), 1);
    assert_eq!(level_to(&s, 90.0, 4).len(), 1);
    let seen: Vec<(Event, AlarmState, Option<String>)> =
        std::iter::from_fn(|| rx.try_recv().ok()).map(|r| (r.event, r.record.state, r.who)).collect();
    assert_eq!(
        seen,
        [
            (Event::Acknowledged, AlarmState::Acknowledged, Some("operator1".to_string())),
            (Event::Cleared, AlarmState::Cleared, None),
            (Event::Activated, AlarmState::Active, None),
        ]
    );
    // a definition that goes away removes the standing condition, and the follower hears of it
    let cfg = AlarmsNodeCfg::default();
    s.configure(&[], &channels(), &cfg, at(5));
    let row = rx.try_recv().expect("the removal is a row");
    assert_eq!((row.event, row.record.state), (Event::Removed, AlarmState::Cleared));
}

#[test]
fn refusals_change_nothing() {
    let dir = Dir::new("refuse");
    let s = open(&dir, &[level()]);
    level_to(&s, 85.0, 1);
    let no = |r: Result<opentag_alarms::Record, AckFailure>| r.unwrap_err();
    assert!(matches!(no(s.ack("nope:hi", None, "a", None, at(2), ok_audit)), AckFailure::NotFound(_)));
    assert!(matches!(no(s.ack("level:lo", None, "a", None, at(2), ok_audit)), AckFailure::NotFound(_)));
    assert!(matches!(
        no(s.ack("level:hihi", None, "a", None, at(2), ok_audit)),
        AckFailure::Refused(AckError::NothingToAcknowledge)
    ));
    assert!(matches!(
        no(s.ack("level:hi", Some(7), "a", None, at(2), ok_audit)),
        AckFailure::Refused(AckError::OtherOccurrence { current: 1 })
    ));
    let e = no(s.ack("level:hi", None, "a", None, at(2), |_| Err("disk full".into())));
    assert!(matches!(e, AckFailure::Audit(_)), "{e}");
    assert_eq!(standing(&s), [("level:hi".to_string(), AlarmState::Active)], "unaudited: not acknowledged");
    assert_eq!(s.history(&HistoryQuery::default()).unwrap().0.len(), 1);
}

#[test]
fn state_survives_a_restart() {
    let dir = Dir::new("restart");
    {
        let s = open(&dir, &[level(), trip()]);
        level_to(&s, 99.0, 1);
        feed(&s, "TRIP", Value::Bool(true), 2);
        s.ack("level:hi", None, "op", None, at(3), ok_audit).unwrap();
        feed(&s, "TRIP", Value::Bool(false), 4);
    }
    let s = open(&dir, &[level(), trip()]);
    let want = [
        ("level:hi".to_string(), AlarmState::Acknowledged),
        ("level:hihi".to_string(), AlarmState::Active),
        ("trip:state".to_string(), AlarmState::UnackedCleared),
    ];
    assert_eq!(standing(&s), want);
    // a tag not read yet says nothing; still met says nothing; gone clears
    let never = TagValue::bad(Quality::Stale, None);
    assert!(s.observe(D, [("LEVEL", &never)], at(5)).is_empty());
    assert!(level_to(&s, 99.0, 6).is_empty(), "still met: no second activation");
    assert_eq!(
        level_to(&s, 50.0, 7),
        [("level:hihi".to_string(), Event::Cleared), ("level:hi".to_string(), Event::Cleared)]
    );
    assert_eq!(feed(&s, "TRIP", Value::Bool(true), 8), [("trip:state".to_string(), Event::Activated)]);
    let r = s.standing().into_iter().find(|r| r.alarm == "trip").unwrap();
    assert_eq!(r.occurrence, 2, "the count goes on after the restart");
}

#[test]
fn delays_are_finished_by_the_timer() {
    let dir = Dir::new("delay");
    let s = open(&dir, &[AlarmSpec { on_delay_ms: 5000, ..trip() }]);
    assert!(feed(&s, "TRIP", Value::Bool(true), 1).is_empty());
    assert_eq!(s.deadline(), Some(6000));
    assert!(s.tick(at(5)).is_empty());
    assert_eq!(s.tick(at(6)).len(), 1);
    assert_eq!(s.deadline(), None);
}

#[test]
fn a_reload_drops_what_is_gone_and_keeps_the_rest() {
    let dir = Dir::new("reload");
    let cfg = AlarmsNodeCfg::default();
    let s = open(&dir, &[level(), trip()]);
    level_to(&s, 99.0, 1);
    feed(&s, "TRIP", Value::Bool(true), 2);
    // hihi removed, hi gets another severity, trip disabled
    let mut changed = level();
    changed.limits.as_mut().unwrap().hihi = None;
    changed.severity = Some(300);
    let rows = s.configure(&[changed.clone(), AlarmSpec { enabled: false, ..trip() }], &channels(), &cfg, at(3));
    let got: Vec<(String, Event)> = rows.into_iter().map(|r| (r.record.key, r.event)).collect();
    assert_eq!(got, [("level:hihi".to_string(), Event::Removed), ("trip:state".to_string(), Event::Disabled)]);
    assert_eq!(standing(&s), [("level:hi".to_string(), AlarmState::Active)]);
    assert_eq!(s.standing()[0].severity, 300);
    assert!(level_to(&s, 99.0, 4).is_empty(), "the kept condition was not raised again");
    // the definition now names another tag: the old state says nothing about it
    let moved = AlarmSpec { tag: "Plant/PLC1/OTHER".into(), ..changed.clone() };
    let rows = s.configure(&[moved], &channels(), &cfg, at(5));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].event, Event::Removed);
    assert!(s.standing().is_empty());
    assert!(s.configure(&[], &channels(), &cfg, at(6)).is_empty());
    drop(s);
    assert!(open(&dir, &[]).standing().is_empty());
}

#[test]
fn the_active_list_filters_sorts_and_pages_and_ack_all_matches_the_filter() {
    let dir = Dir::new("list");
    let s = open(&dir, &[level(), trip()]);
    level_to(&s, 99.0, 1);
    feed(&s, "TRIP", Value::Bool(true), 2);
    let all = s.active(&ActiveQuery::default());
    let keys: Vec<&str> = all.items.iter().map(|r| r.key.as_str()).collect();
    assert_eq!(keys, ["trip:state", "level:hihi", "level:hi"], "severity first, newest first");
    assert_eq!((all.total, all.summary.active, all.summary.highest_severity), (3, 3, Some(900)));
    let page = s.active(&ActiveQuery { sort: Sort::Tag, limit: Some(1), offset: 2, ..Default::default() });
    assert_eq!((page.items[0].key.as_str(), page.total), ("trip:state", 3));
    let filter = Filter { tag: Some("level".into()), min_severity: Some(700), ..Default::default() };
    let some = s.active(&ActiveQuery { filter: filter.clone(), ..Default::default() });
    assert_eq!((some.total, some.summary.active), (1, 3), "the summary ignores the filters");

    let mut seen = 0;
    let done = s.ack_all(&filter, "op", None, at(3), |r| {
        seen = r.len();
        Ok(())
    });
    assert_eq!((done.unwrap().len(), seen), (1, 1));
    let rest = s.ack_all(&Filter::default(), "op", Some("shift change"), at(4), |_| Ok(())).unwrap();
    assert_eq!(rest.len(), 2);
    let nothing = s.ack_all(&Filter::default(), "op", None, at(5), |_| panic!("nothing to audit")).unwrap();
    assert!(nothing.is_empty());
    let after = s.active(&ActiveQuery {
        filter: Filter { states: vec![AlarmState::Acknowledged], ..Default::default() },
        ..Default::default()
    });
    assert_eq!(after.total, 3);
    assert_eq!(after.summary.unacknowledged(), 0);
}

#[test]
fn history_filters_pages_waits_for_publishing_and_is_pruned() {
    let dir = Dir::new("history");
    let cfg = AlarmsNodeCfg { history_max_rows: 1000, ..Default::default() };
    let s = Service::open(&dir.file(), &cfg).unwrap();
    s.configure(&[trip(), level()], &channels(), &cfg, at(0));
    for i in 0..10 {
        feed(&s, "TRIP", Value::Bool(i % 2 == 0), i);
    }
    level_to(&s, 85.0, 20);
    let (p1, next) = s.history(&HistoryQuery { limit: 4, ..Default::default() }).unwrap();
    assert_eq!(p1.len(), 4);
    let (p2, _) = s.history(&HistoryQuery { limit: 100, before: next, ..Default::default() }).unwrap();
    assert_eq!(p2.len(), 7);
    assert!(p1.last().unwrap().seq > p2[0].seq);
    let q = |q: HistoryQuery| s.history(&q).unwrap().0.len();
    assert_eq!(q(HistoryQuery { alarm: Some("level".into()), ..Default::default() }), 1);
    assert_eq!(q(HistoryQuery { key: Some("trip:state".into()), ..Default::default() }), 10);
    assert_eq!(q(HistoryQuery { tag: Some("trip".into()), ..Default::default() }), 10);
    assert_eq!(q(HistoryQuery { events: vec![Event::Cleared], ..Default::default() }), 5);
    assert_eq!(q(HistoryQuery { min_severity: Some(700), ..Default::default() }), 10);
    assert_eq!(
        q(HistoryQuery {
            from: Some("2026-12-03T10:00:03.000Z".into()),
            to: Some("2026-12-03T10:00:05.000Z".into()),
            ..Default::default()
        }),
        3
    );

    // everything waits for the publisher, oldest first
    let waiting = s.unpublished(100).unwrap();
    assert_eq!(waiting.len(), 11);
    assert!(waiting.windows(2).all(|w| w[0].seq < w[1].seq));
    s.mark_published(waiting[5].seq).unwrap();
    assert_eq!(s.unpublished(100).unwrap().len(), 5);

    // over the limit the oldest sent rows go; the waiting ones stay however many there are
    for i in 0..1300u32 {
        let tv = TagValue::good(Value::Bool(i % 2 == 0), at(30).utc);
        s.observe(D, [("TRIP", &tv)], at(30));
    }
    assert!(s.unpublished(2000).unwrap().len() >= 1300);
    let newest = s.history(&HistoryQuery { limit: 1, ..Default::default() }).unwrap().0[0].seq;
    s.mark_published(newest).unwrap();
    for i in 0..200u32 {
        let tv = TagValue::good(Value::Bool(i % 2 == 0), at(31).utc);
        s.observe(D, [("TRIP", &tv)], at(31));
    }
    let mut rows = 0;
    let mut before = None;
    loop {
        let (page, next) = s.history(&HistoryQuery { limit: 1000, before, ..Default::default() }).unwrap();
        rows += page.len();
        before = next;
        if before.is_none() {
            break;
        }
    }
    assert!((1000..=1100).contains(&rows), "{rows} rows kept");
}

#[test]
fn without_mqtt_nothing_waits() {
    let dir = Dir::new("nomqtt");
    let cfg = AlarmsNodeCfg { mqtt: false, ..Default::default() };
    let s = Service::open(&dir.file(), &cfg).unwrap();
    s.configure(&[trip()], &channels(), &cfg, at(0));
    feed(&s, "TRIP", Value::Bool(true), 1);
    assert!(s.unpublished(10).unwrap().is_empty());
    assert_eq!(s.standing().len(), 1);
    assert_eq!(s.standing()[0].condition, ConditionKind::State);
}

#[test]
fn a_copy_of_the_active_nodes_alarm_state_keeps_a_standing_alarm_acknowledged_after_a_takeover() {
    // the active node: the level goes high and the operator acknowledges it
    let (da, db) = (Dir::new("rep-active"), Dir::new("rep-standby"));
    let active = open(&da, &[level(), trip()]);
    assert_eq!(level_to(&active, 85.0, 1), [("level:hi".to_string(), Event::Activated)]);
    active.ack("level:hi", None, "olga", None, at(2), ok_audit).unwrap();
    assert_eq!(standing(&active), [("level:hi".to_string(), AlarmState::Acknowledged)]);

    // the standby: its own file, the same definitions, nothing evaluated; it takes the copy (also through JSON, as it travels)
    let standby = open(&db, &[level(), trip()]);
    assert!(standing(&standby).is_empty());
    let wire: Vec<serde_json::Value> = active.snapshot().iter().map(|r| r.to_state()).collect();
    let copy: Vec<opentag_alarms::Record> =
        wire.iter().map(|v| opentag_alarms::Record::from_state(v).expect("a record reads back")).collect();
    assert_eq!(copy, active.snapshot(), "nothing is lost on the way");
    standby.replace_state(copy).unwrap();
    assert_eq!(standing(&standby), [("level:hi".to_string(), AlarmState::Acknowledged)]);
    assert!(
        standby.history(&HistoryQuery::default()).unwrap().0.is_empty(),
        "a copy writes no history and publishes nothing"
    );

    // the takeover: the standby evaluates the same high level: the alarm is not raised again, and still says who acknowledged it
    assert!(level_to(&standby, 86.0, 10).is_empty(), "no new activation: the state was copied");
    let rec = standby.standing().into_iter().find(|r| r.key == "level:hi").unwrap();
    assert_eq!((rec.state, rec.ack_by.as_deref(), rec.occurrence), (AlarmState::Acknowledged, Some("olga"), 1));
    // and the level falling clears it as it would have on the active node
    assert_eq!(level_to(&standby, 70.0, 12), [("level:hi".to_string(), Event::Cleared)]);

    // a copy that has fewer alarms removes the ones that are gone, also from the file (a restart does not bring them back)
    standby.replace_state(Vec::new()).unwrap();
    assert!(standing(&standby).is_empty());
    drop(standby);
    let reopened = open(&db, &[level(), trip()]);
    assert!(standing(&reopened).is_empty());
}

#[test]
fn a_record_that_this_version_cannot_read_is_not_taken_for_a_copy() {
    assert!(opentag_alarms::Record::from_state(&serde_json::json!({"key": "x"})).is_none());
    assert!(opentag_alarms::Record::from_state(&serde_json::json!({"key": "a:hi", "alarm": "a", "condition": "nope"}))
        .is_none());
}
