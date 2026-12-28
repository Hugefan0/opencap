use std::time::{Duration, Instant};

use super::*;
use crate::config::Right;

fn project(channels: Json, derived: Json) -> Arc<ProjectV2> {
    Arc::new(serde_json::from_value(json!({"version": 2, "channels": channels, "derived": derived})).unwrap())
}

fn device(id: &str, tags: &[&str], more: Json) -> Json {
    let (channel, name) = id.split_once('/').unwrap();
    let tags: Vec<Json> = tags.iter().map(|t| json!({"name": t, "address": "1", "dtype": "float32"})).collect();
    let mut device = json!({"id": id, "channel": channel, "name": name, "driver": "simulator", "host": "192.0.2.1", "port": 1, "tags": tags});
    device.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    device
}

fn plant() -> Browse {
    let groups = json!({"groups": [{"path": "Empty.Inner"}, {"path": "Off", "enabled": false}]});
    let channels = json!([
        {"name": "North", "devices": [device("North/P1", &["Level", "Pump.Speed", "Pump.Motor.Temp", "Off.X", "a/b.c/d"], groups),
                                      device("North/P2", &["Level"], json!({}))]},
        {"name": "South", "devices": [device("South/P1", &["Level"], json!({}))]}]);
    let derived = json!([{"id": "sum", "path": "Derived/Calc/Sum", "dtype": "float64", "description": "All levels",
                          "inputs": {"a": "North/P1/Level"}, "expression": "a"},
                         {"id": "x", "path": "North/Calc/X.Y", "dtype": "float64", "inputs": {"a": "North/P1/Level"}, "expression": "a"}]);
    Browse::new("r1".into(), Some(project(channels, derived)))
}

fn system() -> Vec<SystemTag> {
    let paths = [
        "_System._Time",
        "_System._North.mqtt._Queue",
        "North._System._Devices",
        "North.P1._System._Error",
        "North.P1._Statistics._Reads",
        "South._System._Devices",
    ];
    paths.iter().map(|p| (p.to_string(), "uint32")).collect()
}

/// `kind path` of what is at a path. As the route does it, `system` has only what the query asks for.
fn at(b: &Browse, query: BrowseQuery, with_system: bool) -> Option<Vec<String>> {
    let mut wanted = Vec::new();
    for prefix in system_prefixes(&query) {
        wanted.extend(system().into_iter().filter(|(p, _)| with_system && p.starts_with(&prefix)));
    }
    let page = b.page(&query, &wanted)?;
    let text = |i: &Json| format!("{} {}", i["kind"].as_str().unwrap(), i["path"].as_str().unwrap());
    let items: Vec<String> = page["items"].as_array().unwrap().iter().map(text).collect();
    assert_eq!(page["total"], json!(items.len()));
    Some(items)
}

fn path(path: &str) -> BrowseQuery {
    BrowseQuery { path: path.into(), ..Default::default() }
}

#[test]
fn each_level_has_what_is_directly_there() {
    let b = plant();
    let level = |p: &str| at(&b, path(p), false).unwrap();
    assert_eq!(level(""), ["channel North", "channel South", "channel Derived"]);
    assert_eq!(
        level("North"),
        ["device North/P1", "device North/P2", "device North/Calc"],
        "a derived tag can be in a channel of the project"
    );
    assert_eq!(
        level("North/P1"),
        [
            "group North/P1/Empty",
            "group North/P1/Off",
            "group North/P1/Pump",
            "group North/P1/a/b",
            "tag North/P1/Level"
        ]
    );
    assert_eq!(level("North/P1/Pump"), ["group North/P1/Pump.Motor", "tag North/P1/Pump.Speed"]);
    assert_eq!(level("North/P1/Pump.Motor"), ["tag North/P1/Pump.Motor.Temp"]);
    assert_eq!(level("North/P1/Empty"), ["group North/P1/Empty.Inner"]);
    assert_eq!(level("North/P1/Empty.Inner"), [""; 0], "an empty group is there");
    assert_eq!(level("North/P1/a/b"), ["tag North/P1/a/b.c/d"], "a tag may have a slash in its name");
    assert_eq!(level("Derived/Calc"), ["tag Derived/Calc/Sum"]);
    for nothing in ["Nope", "North/Nope", "North/P1/Nope", "North/P1/Pum", "North/P1/Level", "North/P1/_System"] {
        assert_eq!(at(&b, path(nothing), false), None, "{nothing}");
    }
}

#[test]
fn an_entry_says_what_it_is() {
    let b = plant();
    let items = |p: &str| b.page(&path(p), &[]).unwrap()["items"].clone();
    assert_eq!(
        items("")[0],
        json!({"kind": "channel", "name": "North", "path": "North", "enabled": true, "devices": 3, "tags": 7})
    );
    assert_eq!(
        items("North")[0],
        json!({"kind": "device", "name": "P1", "path": "North/P1", "driver": "simulator", "enabled": true, "tags": 5})
    );
    assert_eq!(items("North/P1")[2], json!({"kind": "group", "name": "Pump", "path": "North/P1/Pump", "tags": 2}));
    assert_eq!(
        items("North/P1/Off")[0],
        json!({"kind": "tag", "name": "X", "path": "North/P1/Off.X", "dtype": "float32", "address": "1", "enabled": false})
    );
    assert_eq!(
        items("Derived/Calc")[0],
        json!({"kind": "tag", "name": "Sum", "path": "Derived/Calc/Sum", "dtype": "float64", "description": "All levels", "enabled": true})
    );
}

#[test]
fn a_search_finds_tags_on_all_levels_below_the_path() {
    let b = plant();
    let find = |p: &str, q: &str| at(&b, BrowseQuery { q: Some(q.into()), ..path(p) }, false).unwrap();
    assert_eq!(
        find("", "level"),
        ["tag North/P1/Level", "tag North/P2/Level", "tag South/P1/Level", "tag Derived/Calc/Sum"]
    );
    assert_eq!(find("North", "LEVEL"), ["tag North/P1/Level", "tag North/P2/Level"]);
    assert_eq!(find("North/P1/Pump", "p1"), ["tag North/P1/Pump.Speed", "tag North/P1/Pump.Motor.Temp"]);
    assert_eq!(find("South", "pump"), [""; 0]);
    let all = at(&b, BrowseQuery { all: true, ..path("North/P1/Pump") }, false).unwrap();
    assert_eq!(all, ["tag North/P1/Pump.Speed", "tag North/P1/Pump.Motor.Temp"]);
    // an empty search is none
    assert_eq!(find("", " "), at(&b, path(""), false).unwrap());
}

#[test]
fn system_tags_are_there_when_they_are_asked_for() {
    let b = plant();
    let level = |p: &str| at(&b, path(p), true).unwrap();
    assert_eq!(level("").last().unwrap(), "group _System");
    assert_eq!(level("_System"), ["group _System._North", "tag _System._Time"]);
    assert_eq!(level("_System._North"), ["group _System._North.mqtt"]);
    assert_eq!(level("_System._North.mqtt"), ["tag _System._North.mqtt._Queue"]);
    assert_eq!(level("North").last().unwrap(), "group North/_System");
    assert_eq!(level("North/P1")[5..], ["group North/P1/_System", "group North/P1/_Statistics"]);
    assert_eq!(level("North/P1/_System"), ["tag North.P1._System._Error"], "the path of a system tag has dots");
    assert!(level("North/P1/Pump").iter().all(|i| !i.contains("_System")));
    let all = |p: &str| at(&b, BrowseQuery { all: true, ..path(p) }, true).unwrap();
    assert_eq!(all("South"), ["tag South/P1/Level", "tag South._System._Devices"]);
    assert_eq!(all("North/P1/_System"), ["tag North.P1._System._Error"]);
    assert_eq!(all("").len(), 9 + 6);
}

/// D-764: a station that somebody has no access to is not there for them, in no level and in no search.
#[test]
fn other_stations_are_not_shown() {
    let b = plant();
    let only: &'static Stations = Box::leak(Box::new(Stations::new([("North".to_string(), Right::Read)]).unwrap()));
    let here = |q: BrowseQuery| at(&b, BrowseQuery { only: Some(only), ..q }, true);
    assert_eq!(here(path("")).unwrap(), ["channel North"]);
    for hidden in ["South", "South/P1", "Derived", "Derived/Calc", "South/_System", "_System", "_System._North"] {
        assert_eq!(here(path(hidden)), None, "{hidden}");
        assert_eq!(here(BrowseQuery { all: true, ..path(hidden) }), None, "{hidden}");
    }
    for query in [BrowseQuery { all: true, ..path("") }, BrowseQuery { q: Some("e".into()), ..path("") }] {
        let found = here(query).unwrap();
        assert!(!found.is_empty() && found.iter().all(|i| i.starts_with("tag North")), "{found:?}");
        assert!(found.iter().any(|i| i.contains("North.P1._System")), "{found:?}");
    }
}

#[test]
fn a_page_is_a_part_and_the_total_is_all() {
    let b = plant();
    let page = b.page(&BrowseQuery { limit: Some(2), offset: 1, ..path("North/P1") }, &[]).unwrap();
    assert_eq!((page["items"].as_array().unwrap().len(), &page["total"], &page["offset"]), (2, &json!(5), &json!(1)));
    assert_eq!(page["items"][0]["path"], "North/P1/Off");
    assert_eq!((&page["revision"], &page["path"]), (&json!("r1"), &json!("North/P1")));
}

/// NFR-1. The bounds are those that docs/api/index.md names.
#[test]
fn a_level_and_a_search_of_250_000_tags_answer_within_the_bound() {
    let names: Vec<String> = (0..2_500).map(|t| format!("Unit{}.T{t}", t % 25)).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let channels: Vec<Json> = (0..10)
        .map(|c| {
            let devices: Vec<Json> = (0..10).map(|d| device(&format!("C{c}/D{d}"), &names, json!({}))).collect();
            json!({"name": format!("C{c}"), "devices": devices})
        })
        .collect();
    let b = Browse::new("r".into(), Some(project(json!(channels), json!([]))));
    let timed = |query: BrowseQuery| {
        let began = Instant::now();
        let page = b.page(&query, &[]).unwrap();
        (page, began.elapsed())
    };
    let (top, took) = timed(path(""));
    assert_eq!(top["items"].as_array().unwrap().iter().map(|c| c["tags"].as_u64().unwrap()).sum::<u64>(), 250_000);
    let mut slowest = took;
    for level in ["C3", "C3/D3", "C3/D3/Unit7"] {
        slowest = slowest.max(timed(path(level)).1);
    }
    let bound = Duration::from_millis(100);
    assert!(slowest < bound, "a level took {slowest:?}");
    let (found, took) = timed(BrowseQuery { q: Some("c9/d9/unit24.t2499".into()), ..path("") });
    assert_eq!(found["total"], 1);
    println!("the slowest level {slowest:?}, a search {took:?}");
    assert!(took < Duration::from_secs(2), "a search took {took:?}");
}
