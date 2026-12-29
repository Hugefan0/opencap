//! What clients write (RFC 0002 phase 2), as far as this server decides: who can write what, over which connection, which values are
//! ones, and what a client is told. The way from here to the wire of a PLC is tested in `opentag-engine`.

mod common;

use std::time::Duration;

use opcua::client::Session;
use opcua::types::{
    AttributeId, DataValue, DateTime, MessageSecurityMode, NodeId, NumericRange, StatusCode, Variant, WriteValue,
};
use opentag_north_opcua::clientwrite::{Refused, Why};
use opentag_testkit::wait::eventually;
use serde_json::json;

use common::writer::{Plant, SECURE};
use common::*;

fn value_of(node: NodeId, value: impl Into<Variant>) -> WriteValue {
    WriteValue {
        node_id: node,
        attribute_id: AttributeId::Value as u32,
        index_range: NumericRange::None,
        value: DataValue::value_only(value),
    }
}

fn raw(value: impl Into<Variant>) -> WriteValue {
    value_of(nid("SITE.PLC.Raw"), value)
}

async fn levels(session: &Session, node: &NodeId) -> (Option<Variant>, Option<Variant>) {
    let level = read_attr(session, node, AttributeId::AccessLevel).await.value;
    (level, read_attr(session, node, AttributeId::UserAccessLevel).await.value)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_levels_say_what_can_be_written_and_who_can() {
    let plant = Plant::start("levels", true).await;
    let (read, both) = (Some(Variant::Byte(1)), Some(Variant::Byte(3)));
    let sign = ("Basic256Sha256", MessageSecurityMode::Sign);
    let plain = ("None", MessageSecurityMode::None);
    for (how, who, may) in [
        (SECURE, Some("hmi"), true),
        (SECURE, Some("boss"), false),
        (SECURE, Some("viewer"), false),
        (SECURE, Some("old"), false),
        (SECURE, None, false),
        (sign, Some("hmi"), false),
        (plain, Some("hmi"), false),
        (plain, None, false),
    ] {
        let session = plant.connect(how, who).await;
        let user = if may { &both } else { &read };
        assert_eq!(levels(&session, &nid("SITE.PLC.Raw")).await, (both.clone(), user.clone()), "{who:?} {how:?}");
        assert_eq!(levels(&session, &nid("SITE.PLC.Level")).await, (read.clone(), read.clone()), "{who:?} {how:?}");
        // the level is what the server goes by, too
        let answer = session.write(&[raw(7i16), value_of(nid("SITE.PLC.Level"), 7f64)]).await.unwrap();
        let expected = if may { StatusCode::Good } else { StatusCode::BadUserAccessDenied };
        assert_eq!(answer, [expected, StatusCode::BadNotWritable], "{who:?} {how:?}");
        let calls = plant.writer.take();
        assert_eq!(calls.len(), 2, "the pipeline records what is refused here: {calls:?}");
        assert_eq!(calls[0].who, who.unwrap_or("anonymous"));
        // `boss` has a role, and that it may not is for the pipeline to say
        assert_eq!(calls[0].value.is_ok(), may || who == Some("boss"), "{calls:?}");
        assert_eq!((calls[0].tag.as_str(), calls[1].tag.as_str()), ("Raw", "Level"));
        assert_eq!(calls[1].value.as_ref().unwrap_err().why, Why::NotWritable);
        let _ = session.disconnect().await;
    }
    plant.rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn values_are_written_in_order_and_each_has_the_answer_of_the_pipeline() {
    let plant = Plant::start("answers", true).await;
    let session = plant.connect(SECURE, Some("hmi")).await;
    let all = [
        (Why::NotWritable, StatusCode::BadNotWritable),
        (Why::Gone, StatusCode::BadNodeIdUnknown),
        (Why::Denied, StatusCode::BadUserAccessDenied),
        (Why::Type, StatusCode::BadTypeMismatch),
        (Why::NotSupported, StatusCode::BadWriteNotSupported),
        (Why::Range, StatusCode::BadOutOfRange),
        (Why::NotNow, StatusCode::BadInvalidState),
        (Why::TooMany, StatusCode::BadTooManyOperations),
        (Why::NotRecorded, StatusCode::BadResourceUnavailable),
        (Why::NotSent, StatusCode::BadNoCommunication),
        (Why::Rejected, StatusCode::BadDeviceFailure),
        (Why::NoAnswer, StatusCode::BadTimeout),
        (Why::NotTaken, StatusCode::Uncertain),
    ];
    plant.writer.answers.lock().unwrap().extend(all.iter().map(|(why, _)| Err(Refused::new(*why, "a test"))));
    let count = i16::try_from(all.len()).unwrap();
    let values: Vec<WriteValue> = (0..=count).map(raw).collect();
    let expected: Vec<StatusCode> = all.iter().map(|(_, status)| *status).chain([StatusCode::Good]).collect();
    assert_eq!(session.write(&values).await.unwrap(), expected);
    let given: Vec<_> = plant.writer.take().into_iter().map(|call| call.value).collect();
    assert_eq!(given, (0..=count).map(|n| Ok(json!(n))).collect::<Vec<_>>());

    // what has another type or more than a value does not get there as a value
    let dated = |value: &mut DataValue| value.source_timestamp = Some(DateTime::now());
    let mut odd = [raw(8i16), raw(8i16), raw(8i16), raw(8i16), raw(8i16)];
    dated(&mut odd[0].value);
    odd[1].value.server_timestamp = Some(DateTime::now());
    odd[2].value.status = Some(StatusCode::BadSensorFailure);
    odd[3].index_range = NumericRange::Index(0);
    odd[4].value.value = None;
    let types = [raw(8i32), raw(8u16), raw("8"), raw(8f64), raw(true), raw(vec![8i16])];
    let answers = session.write(&[&odd[..], &types[..]].concat()).await.unwrap();
    assert_eq!(answers[..4], [StatusCode::BadWriteNotSupported; 4]);
    assert_eq!(answers[4..], [StatusCode::BadTypeMismatch; 7]);
    let calls = plant.writer.take();
    assert!(calls.len() == 11 && calls.iter().all(|call| call.value.is_err()), "{calls:?}");

    // only the Value of a variable of a tag is ever handed over
    let mut description = raw("x");
    description.attribute_id = AttributeId::Description as u32;
    let nodes = [
        description,
        value_of(nid("SITE.PLC"), 8i16),
        value_of(nid("SITE.PLC.Nowhere"), 8i16),
        value_of(NodeId::new(0, 2256u32), 8i16),
    ];
    let answers = session.write(&nodes).await.unwrap();
    assert!(answers.iter().all(|status| status.is_bad()), "{answers:?}");
    assert_eq!(plant.writer.take(), []);
    plant.rig.stop().await;
}

/// Without the pipeline a write role is worth nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_without_a_writer_has_nothing_that_can_be_written() {
    let plant = Plant::start("without", false).await;
    let session = plant.connect(SECURE, Some("hmi")).await;
    let read = Some(Variant::Byte(1));
    assert_eq!(levels(&session, &nid("SITE.PLC.Raw")).await, (read.clone(), read));
    assert_eq!(session.write(&[raw(7i16)]).await.unwrap(), [StatusCode::BadNotWritable]);
    assert_eq!(plant.writer.take(), []);
    plant.rig.stop().await;
}

/// The task of the write ends with a panic: the client has an answer, and the server goes on.
#[tokio::test]
async fn a_write_that_ends_with_a_defect_is_no_good_one() {
    let log = opentag_testkit::log::capture();
    let plant = Plant::start("defect", true).await;
    let session = plant.connect(SECURE, Some("hmi")).await;
    let answers = session.write(&[raw(1i16), raw(common::writer::DEFECT)]).await.unwrap();
    assert_eq!(answers, [StatusCode::BadInternalError; 2]);
    assert_eq!(log.of("opcua_server.write_failed").len(), 1);
    assert_eq!(session.write(&[raw(1i16)]).await.unwrap(), [StatusCode::Good]);
    plant.rig.stop().await;
}

/// A client that does not wait any more, a certificate that is not trusted any more, a session that is closed and a server that stops:
/// none of them stands behind a write that has not been sent yet.
#[tokio::test]
async fn a_client_stands_behind_its_write_until_it_is_sent() {
    let log = opentag_testkit::log::capture();
    let plant = Plant::start("stands", true).await;
    let writer = plant.writer.clone();
    writer.gate.forget_permits(1000);
    let waits = || eventually("a write is at the gate", 30, || writer.calls.lock().unwrap().len() == 1);
    let stood = |why: &'static str| {
        let writer = writer.clone();
        async move {
            writer.gate.add_permits(1);
            eventually("the write has an end", 30, || !writer.stood.lock().unwrap().is_empty()).await;
            let stood = writer.stood.lock().unwrap().remove(0);
            assert!(stood.as_ref().is_err_and(|refused| refused.message.contains(why)), "{why}: {stood:?}");
            assert_eq!(writer.take().len(), 1, "{why}: the second value is not begun");
        }
    };

    // it gave up: the second value of its request is not even begun
    let hasty = plant.connect_for(SECURE.0, SECURE.1, Some("hmi"), Duration::from_secs(5)).await;
    let answer = hasty.write(&[raw(1i16), raw(2i16)]).await;
    assert!(answer.is_err(), "{answer:?}");
    waits().await;
    // the server ends the request after the time the client gave it, which can be a moment later than the client does
    let session = plant.connect(SECURE, Some("hmi")).await;
    stood("does not wait").await;
    eventually("the log says so", 30, || !log.of("opcua_server.write_abandoned").is_empty()).await;
    let line = &log.of("opcua_server.write_abandoned")[0];
    assert_eq!((&line["user"], &line["begun"], &line["asked"]), (&json!("hmi"), &json!(1), &json!(2)), "{line}");

    // its session is closed meanwhile
    let asking = session.clone();
    let asked = tokio::spawn(async move { asking.write(&[raw(1i16)]).await });
    waits().await;
    session.disconnect().await.unwrap();
    stood("the session of the client has ended").await;
    let _ = asked.await;

    // its certificate is not trusted any more
    let session = plant.connect(SECURE, Some("hmi")).await;
    let asked = tokio::spawn(async move { session.write(&[raw(1i16)]).await });
    waits().await;
    for file in std::fs::read_dir(plant.pki.join("trusted")).unwrap() {
        std::fs::remove_file(file.unwrap().path()).unwrap();
    }
    stood("not trusted any more").await;
    assert_eq!(asked.await.unwrap().unwrap(), [StatusCode::BadUserAccessDenied]);
    plant.rig.stop().await;
}
