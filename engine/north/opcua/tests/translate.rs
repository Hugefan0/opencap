//! TranslateBrowsePathsToNodeIds on a folder of many tags (D-600).
//!
//! The stack walks every child of a folder for every element of every path (65 ms a path in a folder of 100,000 tags); the
//! server answers from an index of the folder's children instead (`translate.rs`). Three kinds of test:
//!
//! - **the answer is the stack's answer**: two servers with the same tags, one with the index and one with the stack's own walk
//!   (`without_path_index`), are asked the same 40-odd paths in one call (hits, misses, wrong case, a wrong namespace, partial
//!   and deep paths, properties, the other direction, reference types with and without subtypes, a start node that is not
//!   there, an empty path) and every status code and every target must be equal; the answers the SCADA relies on are also
//!   asserted by value;
//! - **it is fast**: 200 paths into a flat device of 10,000 tags, under a bound of 2 s that a slow runner passes and the stack's walk does
//!   not in a debug build, which is the build `cargo test` and CI use (the walk took 4.5 s here; in a release build it is 0.5 to 0.6 s, under
//!   the bound, which is why the 100,000-tag release test in `scale.rs` carries the release-build bound);
//! - **a measurement** (`#[ignore]`d): the same with the stack's own walk, to compare.

mod common;

use std::time::Instant;

use opcua::client::Session;
use opcua::types::{
    BrowsePath, BrowsePathResult, ObjectId, QualifiedName, ReferenceTypeId, RelativePath, RelativePathElement,
    StatusCode,
};
use serde_json::json;

use opencap_core::config::{DType, Device, Tag};
use opencap_north_opcua::OpcUaNorth;

use common::{connect, nid, rig_with};

fn el(ty: Option<ReferenceTypeId>, subtypes: bool, inverse: bool, ns: u16, name: &str) -> RelativePathElement {
    RelativePathElement {
        reference_type_id: ty.map(Into::into).unwrap_or_else(opcua::types::NodeId::null),
        is_inverse: inverse,
        include_subtypes: subtypes,
        target_name: QualifiedName::new(ns, name),
    }
}

/// `names` below `start`, along any hierarchical reference, each in the tag namespace (a leading `0:` is namespace 0).
fn path(start: opcua::types::NodeId, names: &[&str]) -> BrowsePath {
    let elements = names
        .iter()
        .map(|n| match n.strip_prefix("0:") {
            Some(name) => el(Some(ReferenceTypeId::HierarchicalReferences), true, false, 0, name),
            None => el(Some(ReferenceTypeId::HierarchicalReferences), true, false, 2, n),
        })
        .collect();
    BrowsePath { starting_node: start, relative_path: RelativePath { elements: Some(elements) } }
}

fn objects() -> opcua::types::NodeId {
    ObjectId::ObjectsFolder.into()
}

/// `SITE.PLC` of the common rig has the group `G` (n tags `T0000`..), a scaled `Level` and `Raw`.
fn battery() -> Vec<(&'static str, BrowsePath)> {
    let h = Some(ReferenceTypeId::HierarchicalReferences);
    let one = |start: opcua::types::NodeId, elements: Vec<RelativePathElement>| BrowsePath {
        starting_node: start,
        relative_path: RelativePath { elements: Some(elements) },
    };
    vec![
        ("a tag in the group", path(objects(), &["SITE", "PLC", "G", "T0042"])),
        ("the first and the last tag", path(objects(), &["SITE", "PLC", "G", "T0000"])),
        ("the last tag", path(objects(), &["SITE", "PLC", "G", "T0199"])),
        ("a tag beyond the last", path(objects(), &["SITE", "PLC", "G", "T0200"])),
        ("wrong case", path(objects(), &["SITE", "PLC", "G", "t0042"])),
        ("wrong case of a folder", path(objects(), &["SITE", "plc", "G", "T0042"])),
        ("a trailing space", path(objects(), &["SITE", "PLC", "G", "T0042 "])),
        ("a longer name", path(objects(), &["SITE", "PLC", "G", "T0042x"])),
        ("a prefix of a name", path(objects(), &["SITE", "PLC", "G", "T004"])),
        (
            "the right name in the wrong namespace",
            BrowsePath {
                starting_node: objects(),
                relative_path: RelativePath {
                    elements: Some(vec![
                        el(h, true, false, 2, "SITE"),
                        el(h, true, false, 2, "PLC"),
                        el(h, true, false, 2, "G"),
                        el(h, true, false, 3, "T0042"),
                    ]),
                },
            },
        ),
        ("a tag of the device, not of the group", path(objects(), &["SITE", "PLC", "T0042"])),
        ("a tag in the device", path(objects(), &["SITE", "PLC", "Level"])),
        ("a folder", path(objects(), &["SITE", "PLC", "G"])),
        ("the channel only", path(objects(), &["SITE"])),
        ("a path that ends in a missing folder", path(objects(), &["SITE", "PLC", "H", "T0042"])),
        ("a missing channel", path(objects(), &["NOPE", "PLC", "G", "T0042"])),
        ("the property EURange", path(objects(), &["SITE", "PLC", "Level", "0:EURange"])),
        ("the property EngineeringUnits", path(objects(), &["SITE", "PLC", "Level", "0:EngineeringUnits"])),
        ("a property of a tag that has none", path(objects(), &["SITE", "PLC", "Raw", "0:EURange"])),
        ("a property in the wrong namespace", path(objects(), &["SITE", "PLC", "Level", "EURange"])),
        ("below a variable", path(objects(), &["SITE", "PLC", "Level", "Nothing"])),
        ("from the device folder", path(nid("SITE.PLC"), &["G", "T0042"])),
        ("from the group folder", path(nid("SITE.PLC.G"), &["T0042"])),
        ("from the group folder, a miss", path(nid("SITE.PLC.G"), &["T9999"])),
        ("from a tag", path(nid("SITE.PLC.G.T0042"), &["Nothing"])),
        ("from a node that is not there", path(nid("SITE.PLC.Nothing"), &["T0042"])),
        ("from the Server object", path(ObjectId::Server.into(), &["T0042"])),
        (
            "with no reference type",
            one(
                objects(),
                vec![
                    el(None, true, false, 2, "SITE"),
                    el(None, true, false, 2, "PLC"),
                    el(None, true, false, 2, "G"),
                    el(None, true, false, 2, "T0042"),
                ],
            ),
        ),
        (
            "HasComponent, subtypes",
            one(nid("SITE.PLC.G"), vec![el(Some(ReferenceTypeId::HasComponent), true, false, 2, "T0042")]),
        ),
        (
            "HasComponent, exactly",
            one(nid("SITE.PLC.G"), vec![el(Some(ReferenceTypeId::HasComponent), false, false, 2, "T0042")]),
        ),
        (
            "Organizes, exactly (the tags are components)",
            one(nid("SITE.PLC.G"), vec![el(Some(ReferenceTypeId::Organizes), false, false, 2, "T0042")]),
        ),
        (
            "Organizes, subtypes",
            one(nid("SITE.PLC.G"), vec![el(Some(ReferenceTypeId::Organizes), true, false, 2, "T0042")]),
        ),
        (
            "Aggregates, subtypes",
            one(nid("SITE.PLC.G"), vec![el(Some(ReferenceTypeId::Aggregates), true, false, 2, "T0042")]),
        ),
        (
            "Aggregates, exactly",
            one(nid("SITE.PLC.G"), vec![el(Some(ReferenceTypeId::Aggregates), false, false, 2, "T0042")]),
        ),
        ("HierarchicalReferences, exactly", one(nid("SITE.PLC.G"), vec![el(h, false, false, 2, "T0042")])),
        (
            "HasProperty to a tag",
            one(nid("SITE.PLC.G"), vec![el(Some(ReferenceTypeId::HasProperty), true, false, 2, "T0042")]),
        ),
        (
            "a reference type that does not exist",
            one(
                nid("SITE.PLC.G"),
                vec![RelativePathElement {
                    reference_type_id: opcua::types::NodeId::new(2, "NoSuchReference"),
                    is_inverse: false,
                    include_subtypes: true,
                    target_name: QualifiedName::new(2, "T0042"),
                }],
            ),
        ),
        ("the other direction: a tag to its group", one(nid("SITE.PLC.G.T0042"), vec![el(h, true, true, 2, "G")])),
        (
            "the other direction: a tag to its group, by its type",
            one(nid("SITE.PLC.G.T0042"), vec![el(Some(ReferenceTypeId::HasComponent), false, true, 2, "G")]),
        ),
        ("the other direction, a wrong name", one(nid("SITE.PLC.G.T0042"), vec![el(h, true, true, 2, "H")])),
        (
            "up and down again",
            one(nid("SITE.PLC.G.T0042"), vec![el(h, true, true, 2, "G"), el(h, true, false, 2, "T0043")]),
        ),
        (
            "up two and down",
            one(
                nid("SITE.PLC.G.T0042"),
                vec![el(h, true, true, 2, "G"), el(h, true, true, 2, "PLC"), el(h, true, false, 2, "Level")],
            ),
        ),
        (
            "a property up to its tag",
            one(nid("SITE.PLC.Level.EURange"), vec![el(Some(ReferenceTypeId::HasProperty), false, true, 2, "Level")]),
        ),
        // a folder's type definition is a node of another namespace: the stack hands it on to the node manager that owns it, with
        // the name to match, and with any reference type (a null one) the name FolderType matches it
        (
            "the type definition of a folder, by any reference",
            one(nid("SITE.PLC.G"), vec![el(None, true, false, 0, "FolderType")]),
        ),
        (
            "the type definition of a folder, by its type",
            one(nid("SITE.PLC.G"), vec![el(Some(ReferenceTypeId::HasTypeDefinition), false, false, 0, "FolderType")]),
        ),
        (
            "the type definition of a folder, by a hierarchical reference",
            one(nid("SITE.PLC.G"), vec![el(h, true, false, 0, "FolderType")]),
        ),
        (
            "the type definition of a folder, a wrong name",
            one(nid("SITE.PLC.G"), vec![el(None, true, false, 0, "FolderTypes")]),
        ),
        (
            "an empty path",
            BrowsePath { starting_node: objects(), relative_path: RelativePath { elements: Some(Vec::new()) } },
        ),
        (
            "a path with a null name",
            BrowsePath {
                starting_node: objects(),
                relative_path: RelativePath {
                    elements: Some(vec![
                        el(h, true, false, 2, "SITE"),
                        RelativePathElement { target_name: QualifiedName::null(), ..el(h, true, false, 2, "") },
                    ]),
                },
            },
        ),
    ]
}

/// What a result says, in a form two servers' answers can be compared in (the targets are sorted).
fn show(r: &BrowsePathResult) -> String {
    let mut targets: Vec<String> =
        r.targets.iter().flatten().map(|t| format!("{} @{}", t.target_id.node_id, t.remaining_path_index)).collect();
    targets.sort();
    format!("{} {targets:?}", r.status_code)
}

async fn ask(s: &Session, paths: &[BrowsePath]) -> Vec<BrowsePathResult> {
    s.translate_browse_paths_to_node_ids(paths).await.expect("translate")
}

fn tags_of(r: &BrowsePathResult) -> Vec<String> {
    let mut v: Vec<String> = r.targets.iter().flatten().map(|t| t.target_id.node_id.to_string()).collect();
    v.sort();
    v
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_index_answers_what_the_stacks_walk_answers() {
    // 200 tags in the group G: more than the index's threshold, so the group is indexed; the device has 2 tags and the group
    let indexed = common::rig(200, |_| {}).await;
    let walked = rig_with(vec![common::device(200)], |_| {}, &|_| None, None, OpcUaNorth::without_path_index).await;
    let (si, hi) = connect(indexed.port).await;
    let (sw, hw) = connect(walked.port).await;

    let battery = battery();
    let paths: Vec<BrowsePath> = battery.iter().map(|(_, p)| p.clone()).collect();
    let (ri, rw) = (ask(&si, &paths).await, ask(&sw, &paths).await);
    assert_eq!(ri.len(), paths.len());
    assert_eq!(rw.len(), paths.len());
    let mut unlike = Vec::new();
    for ((name, _), (a, b)) in battery.iter().zip(ri.iter().zip(&rw)) {
        if show(a) != show(b) {
            unlike.push(format!("{name}: index {} / stack {}", show(a), show(b)));
        }
    }
    assert!(unlike.is_empty(), "the index and the stack's walk disagree:\n{}", unlike.join("\n"));
    // the same again, one path a call (the service takes the paths of a request in one pass; this is the other shape)
    for ((name, p), a) in battery.iter().zip(&ri) {
        let again = ask(&si, std::slice::from_ref(p)).await;
        assert_eq!(show(&again[0]), show(a), "{name}: alone and in a batch");
    }

    // and what they say is what a SCADA relies on
    let by = |label: &str| {
        let i = battery.iter().position(|(n, _)| *n == label).unwrap_or_else(|| panic!("no path {label}"));
        &ri[i]
    };
    let hit = |label: &str, node: &str| {
        let r = by(label);
        assert!(r.status_code.is_good(), "{label}: {}", show(r));
        assert_eq!(tags_of(r), [nid(node).to_string()], "{label}");
    };
    let miss = |label: &str, status: StatusCode| {
        let r = by(label);
        assert_eq!(r.status_code, status, "{label}: {}", show(r));
        assert!(r.targets.as_deref().unwrap_or_default().is_empty(), "{label}: {}", show(r));
    };
    hit("a tag in the group", "SITE.PLC.G.T0042");
    hit("the first and the last tag", "SITE.PLC.G.T0000");
    hit("the last tag", "SITE.PLC.G.T0199");
    hit("a tag in the device", "SITE.PLC.Level");
    hit("a folder", "SITE.PLC.G");
    hit("the channel only", "SITE");
    hit("the property EURange", "SITE.PLC.Level.EURange");
    hit("the property EngineeringUnits", "SITE.PLC.Level.EngineeringUnits");
    hit("from the device folder", "SITE.PLC.G.T0042");
    hit("from the group folder", "SITE.PLC.G.T0042");
    hit("with no reference type", "SITE.PLC.G.T0042");
    hit("HasComponent, subtypes", "SITE.PLC.G.T0042");
    hit("HasComponent, exactly", "SITE.PLC.G.T0042");
    hit("Aggregates, subtypes", "SITE.PLC.G.T0042"); // HasComponent is an Aggregates
    let folder_type = |label: &str| {
        let r = by(label);
        assert!(r.status_code.is_good(), "{label}: {}", show(r));
        assert_eq!(
            tags_of(r),
            [opcua::types::NodeId::from(opcua::types::ObjectTypeId::FolderType).to_string()],
            "{label}"
        );
    };
    folder_type("the type definition of a folder, by any reference");
    folder_type("the type definition of a folder, by its type");
    hit("the other direction: a tag to its group", "SITE.PLC.G");
    hit("the other direction: a tag to its group, by its type", "SITE.PLC.G");
    hit("up and down again", "SITE.PLC.G.T0043");
    hit("up two and down", "SITE.PLC.Level");
    hit("a property up to its tag", "SITE.PLC.Level");
    for (label, status) in [
        ("a tag beyond the last", StatusCode::BadNoMatch),
        ("wrong case", StatusCode::BadNoMatch),
        ("wrong case of a folder", StatusCode::BadNoMatch),
        ("a trailing space", StatusCode::BadNoMatch),
        ("a longer name", StatusCode::BadNoMatch),
        ("a prefix of a name", StatusCode::BadNoMatch),
        ("the right name in the wrong namespace", StatusCode::BadNoMatch),
        ("a tag of the device, not of the group", StatusCode::BadNoMatch),
        ("a path that ends in a missing folder", StatusCode::BadNoMatch),
        ("a missing channel", StatusCode::BadNoMatch),
        ("a property of a tag that has none", StatusCode::BadNoMatch),
        ("a property in the wrong namespace", StatusCode::BadNoMatch),
        ("below a variable", StatusCode::BadNoMatch),
        ("from the group folder, a miss", StatusCode::BadNoMatch),
        ("from a tag", StatusCode::BadNoMatch),
        ("Organizes, exactly (the tags are components)", StatusCode::BadNoMatch),
        ("Organizes, subtypes", StatusCode::BadNoMatch), // a component is not an organized node
        ("Aggregates, exactly", StatusCode::BadNoMatch),
        ("a reference type that does not exist", StatusCode::BadNoMatch),
        ("from a node that is not there", StatusCode::BadNoMatch),
        ("from the Server object", StatusCode::BadNoMatch),
        ("HierarchicalReferences, exactly", StatusCode::BadNoMatch),
        ("HasProperty to a tag", StatusCode::BadNoMatch),
        ("the other direction, a wrong name", StatusCode::BadNoMatch),
        ("the type definition of a folder, by a hierarchical reference", StatusCode::BadNoMatch),
        ("the type definition of a folder, a wrong name", StatusCode::BadNoMatch),
        ("an empty path", StatusCode::BadNothingToDo),
        ("a path with a null name", StatusCode::BadBrowseNameInvalid),
    ] {
        miss(label, status);
    }
    si.disconnect().await.ok();
    sw.disconnect().await.ok();
    hi.abort();
    hw.abort();
    indexed.stop().await;
    walked.stop().await;
}

/// A device with `n` tags directly under it, `T00000`..: the flat shape of a PLC whose tags have no groups.
fn flat_device(n: usize) -> Device {
    let tags = (0..n).map(|i| Tag::new(&format!("T{i:05}"), "40001", DType::Uint16)).collect();
    Device::new("Line0/PLC0", "Line0", "PLC0", "modbus_tcp", "192.0.2.1", 502, tags)
}

/// `count` paths `Line0.PLC0.T<i>` spread over the `n` tags, translated in one call; every one must resolve to its tag.
async fn translate_flat(s: &Session, n: usize, count: usize) -> f64 {
    let wanted: Vec<String> = (0..count).map(|k| format!("T{:05}", k * (n / count))).collect();
    let paths: Vec<BrowsePath> = wanted.iter().map(|t| path(objects(), &["Line0", "PLC0", t])).collect();
    let started = Instant::now();
    let results = ask(s, &paths).await;
    let took = started.elapsed();
    assert_eq!(results.len(), count);
    for (r, t) in results.iter().zip(&wanted) {
        assert!(r.status_code.is_good(), "{t}: {}", show(r));
        assert_eq!(tags_of(r), [nid(&format!("Line0.PLC0.{t}")).to_string()], "{t}");
    }
    took.as_secs_f64() * 1000.0
}

/// 200 paths into one folder of 10,000 tags. The stack's walk takes 4.5 s for them in a debug build (0.5 to 0.6 s in a release
/// build, 14 s at 100,000 tags); the index makes it a lookup (about 50 ms the first time, which builds the index, and a few ms after,
/// in a debug build). The bound is generous for a slow CI runner and below what the walk takes in a debug build, the one the
/// default test run uses.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_hundred_paths_into_a_flat_device_of_ten_thousand_tags_are_fast() {
    let rig = rig_with(vec![flat_device(10_000)], |_| {}, &|_| None, None, |n| n).await;
    let (s, h) = connect(rig.port).await;
    let ms = translate_flat(&s, 10_000, 200).await;
    // a second request is served from the index that the first one built
    let again = translate_flat(&s, 10_000, 200).await;
    println!(
        "translate-report: {}",
        json!({ "tags": 10_000, "paths": 200, "first_ms": ms.round(), "second_ms": again.round() })
    );
    assert!(ms < 2_000.0, "200 paths into a folder of 10,000 tags took {ms:.0} ms (the bound is 2,000 ms)");
    assert!(again < 2_000.0, "the second request took {again:.0} ms");
    s.disconnect().await.ok();
    h.abort();
    rig.stop().await;
}

/// The same with the stack's own walk, for the comparison (`cargo test -p opencap-north-opcua --test translate -- --ignored
/// --nocapture walk_of_the_stack`; add `--release` for the number in the docs).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn walk_of_the_stack_for_200_paths_into_ten_thousand_tags() {
    let rig = rig_with(vec![flat_device(10_000)], |_| {}, &|_| None, None, OpcUaNorth::without_path_index).await;
    let (s, h) = connect(rig.port).await;
    let ms = translate_flat(&s, 10_000, 200).await;
    println!("translate-report: {}", json!({ "walk": "the stack's", "tags": 10_000, "paths": 200, "ms": ms.round() }));
    s.disconnect().await.ok();
    h.abort();
    rig.stop().await;
}
