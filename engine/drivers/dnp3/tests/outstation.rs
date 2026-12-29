//! The driver against the testkit's DNP3 outstation (`tests/suite/`) over TCP, over UDP and over a serial line, which is a pair of
//! pseudo terminals (D-773); and what only one of the three has: several outstations on one line or one local port, an echo,
//! link-layer confirmation.

mod suite;

use std::time::Duration;

use serde_json::json;

use opentag_core::config::DType;
use opentag_core::driver::{Driver, DriverError};
use opentag_core::value::{Quality, Value};
use opentag_driver_dnp3::DnpDriver;
use opentag_testkit::dnp3::{Transport, Type, ONLINE};
use opentag_testkit::wait::eventually;
use opentag_testkit::Dnp3Outstation;

use suite::{bare, comm, connected, outstation, plan, read};

/// The whole suite over one transport.
macro_rules! suite_over {
    ($transport:ident: $($test:ident,)+) => {
        $(
            #[tokio::test]
            async fn $test() {
                super::suite::$test(opentag_testkit::dnp3::Transport::$transport).await;
            }
        )+
    };
}

macro_rules! suite {
    ($($test:ident,)+) => {
        mod tcp {
            suite_over!(Tcp: $($test,)+);
        }
        mod udp {
            suite_over!(Udp: $($test,)+);
        }
        #[cfg(unix)]
        mod serial {
            suite_over!(Serial: $($test,)+);
        }
    };
}

suite!(
    every_point_type_reads_with_its_flags_as_quality,
    events_bring_the_device_time_are_confirmed_and_are_not_sent_twice,
    relative_times_and_an_unsynchronised_clock,
    device_time_never_and_need_time_use_the_arrival_time,
    a_response_in_many_fragments_is_confirmed_one_by_one,
    replies_cut_into_single_bytes_and_confirmed_link_data_work,
    unsolicited_reports_are_confirmed_and_read_at_the_next_scan,
    unsolicited_reporting_is_asked_for_only_when_set,
    without_event_classes_every_scan_reads_the_static_data,
    an_analog_variation_asks_for_decimals_and_is_dropped_when_refused,
    an_event_buffer_overflow_calls_for_an_integrity_poll,
    a_restart_indication_calls_for_an_integrity_poll_and_is_not_cleared,
    the_integrity_interval_repeats_the_integrity_poll,
    faults_map_to_the_driver_errors,
    two_requests_in_a_row_without_a_reply_give_up_the_connection,
    a_late_first_read_polls_again_instead_of_serving_the_connects_data,
    a_wrong_address_or_nobody_listening_fails_the_connect,
    browse_lists_the_points_the_outstation_reports,
    identity_reports_what_the_master_learnt,
    a_point_that_appears_later_leaves_bad_config,
);

/// D-470: 8-bit integers fit or are a decode error, a date reads only a point's time, BCD has no DNP3 form.
#[test]
fn the_dtypes_of_d470_are_read_or_refused_when_planning() {
    use opentag_dnp3::response::PointValue;
    use opentag_driver_dnp3::parse_address;
    use opentag_driver_dnp3::station::convert;
    assert_eq!(convert(PointValue::Int(-128), DType::Int8), Some(Value::Int(-128)));
    assert_eq!(convert(PointValue::Int(255), DType::Uint8), Some(Value::Int(255)));
    assert_eq!(convert(PointValue::Int(128), DType::Int8), None);
    assert_eq!(convert(PointValue::Int(256), DType::Uint8), None);
    assert_eq!(convert(PointValue::Float(7.0), DType::Uint8), Some(Value::Int(7)));
    assert!(parse_address("AI:1", DType::Int8).is_ok() && parse_address("AI:1.TIME", DType::Date).is_ok());
    for (address, dtype, why) in [
        ("AI:1", DType::Bcd16, "not BCD"),
        ("AI:1", DType::Bcd32, "not BCD"),
        ("AI:1", DType::Date, "add .TIME"),
        ("AI:1.TIME", DType::Uint8, "does not fit"),
    ] {
        let e = parse_address(address, dtype).unwrap_err();
        assert!(e.message.contains(why), "{address} as {dtype:?}: {}", e.message);
    }
}

fn transports() -> Vec<Transport> {
    let all = [Transport::Tcp, Transport::Udp, Transport::Serial];
    all.into_iter().filter(|t| cfg!(unix) || *t != Transport::Serial).collect()
}

#[tokio::test]
async fn link_confirmation_is_off_by_default_and_repeats_what_is_not_acknowledged() {
    for over in transports() {
        let o = outstation(over).await;
        let mut d = connected(&o, json!({})).await;
        let seen = o.seen();
        assert_eq!((seen.link_resets, seen.confirmed_frames), (0, 0), "{over:?}: unconfirmed user data by default");
        d.close().await;

        let o = outstation(over).await;
        let mut d = connected(&o, json!({"link_confirm": true})).await;
        let block = plan(&d, &[("ai", "AI:0", DType::Int32)]);
        assert_eq!(read(&mut d, &block).await["ai"].value, Some(Value::Int(250)));
        let seen = o.seen();
        assert_eq!((seen.link_resets, seen.confirmed_frames, seen.repeated_frames), (1, 1, 0), "{over:?}");

        // a frame that is lost is sent again, and so is one whose acknowledgement is lost: the outstation uses it once
        o.set_behaviour(|b| b.lose_confirmed_frames = 1);
        read(&mut d, &block).await;
        assert_eq!((o.seen().confirmed_frames, o.seen().repeated_frames), (3, 0), "{over:?}");
        o.set_behaviour(|b| b.lose_link_acks = 1);
        o.change(Type::Analog, 0, 7.0, ONLINE, 1_767_323_045_678);
        assert_eq!(read(&mut d, &block).await["ai"].value, Some(Value::Int(7)), "{over:?}");
        eventually("the frame is repeated and the event confirmed", 5, || {
            o.seen().repeated_frames == 1 && o.pending_events() == 0
        })
        .await;
        assert_eq!(o.seen().reads.len(), 3, "{over:?}: the repeat is not a second request");

        // an outstation that has forgotten the link answers NACK: reset, then the frame again
        o.set_behaviour(|b| b.forget_link = true);
        read(&mut d, &block).await;
        assert_eq!(o.seen().link_resets, 2, "{over:?}");
        assert_eq!(o.seen().forbidden, Vec::<u8>::new());
        assert_eq!(o.seen().broken_datagrams, 0, "a datagram holds whole frames");

        // nobody acknowledges: the request fails like any other without a reply, and the next one works
        o.set_behaviour(|b| b.lose_confirmed_frames = 3);
        comm(d.read(block.as_ref()).await);
        assert!(d.connected());
        assert_eq!(read(&mut d, &block).await["ai"].quality, Quality::Good, "{over:?}");
    }
}

#[tokio::test]
async fn a_closed_port_can_be_opened_again_at_once() {
    for over in transports() {
        let o = outstation(over).await;
        // a fixed local port, taken by nobody a moment ago
        let port = std::net::UdpSocket::bind(("0.0.0.0", 0)).unwrap().local_addr().unwrap().port();
        let mut d = connected(&o, json!({"local_port": port})).await;
        for _ in 0..20 {
            d.close().await;
            assert!(!d.connected());
            d.connect().await.unwrap_or_else(|e| panic!("{over:?}: {e}"));
        }
    }
}

#[tokio::test]
async fn outstations_that_answer_to_one_local_port_each_get_their_own_values() {
    let (a, b) = (bare(Transport::Udp).await, Dnp3Outstation::start_udp(5, 3).await.unwrap());
    a.set(Type::Analog, 0, 1.0, ONLINE);
    b.set(Type::Analog, 0, 2.0, ONLINE);
    let port = std::net::UdpSocket::bind(("0.0.0.0", 0)).unwrap().local_addr().unwrap().port();
    let mut da = connected(&a, json!({"local_port": port})).await;
    let mut db = connected(&b, json!({"local_port": port, "outstation_address": 5})).await;
    let block = plan(&da, &[("ai", "AI:0", DType::Int32)]);
    for _ in 0..5 {
        let (va, vb) = tokio::join!(read(&mut da, &block), read(&mut db, &block));
        assert_eq!((&va["ai"].value, &vb["ai"].value), (&Some(Value::Int(1)), &Some(Value::Int(2))));
    }
    // one leaves: the other keeps the port
    da.close().await;
    read(&mut db, &block).await;
    da.connect().await.unwrap();
    assert_eq!(read(&mut da, &block).await["ai"].value, Some(Value::Int(1)));
}

/// Whoever can send to the port of the master must not be able to speak for the outstation from another address.
#[cfg(target_os = "linux")] // 127.0.0.2 is there without being set up
#[tokio::test]
async fn a_datagram_from_another_host_is_not_the_outstations() {
    let o = outstation(Transport::Udp).await;
    let port = std::net::UdpSocket::bind(("0.0.0.0", 0)).unwrap().local_addr().unwrap().port();
    let mut d = connected(&o, json!({"local_port": port})).await;
    let block = plan(&d, &[("bi", "BI:0", DType::Bool)]);
    read(&mut d, &block).await;
    // an unsolicited response: BI:0 is off (g2v1), with the addresses of the outstation
    let fragment = [0xD0, 0x82, 0, 0, 2, 1, 0x17, 1, 0, 0x01];
    let segment = opentag_dnp3::transport::segment(&fragment, &mut 0).remove(0);
    let frame = opentag_dnp3::link::encode(&opentag_dnp3::link::outstation::user_data(3, 4, segment)).unwrap();
    let to = ("127.0.0.1", port);
    std::net::UdpSocket::bind(("127.0.0.2", 0)).unwrap().send_to(&frame, to).unwrap();
    assert_eq!(read(&mut d, &block).await["bi"].value, Some(Value::Bool(true)));
    assert_eq!(d.station().lock().unwrap().counters.unsolicited_responses, 0);
    // the same bytes from the outstation's address count, so it was the address
    std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap().send_to(&frame, to).unwrap();
    eventually("the report arrives", 5, || d.station().lock().unwrap().counters.unsolicited_responses == 1).await;
    assert_eq!(read(&mut d, &block).await["bi"].value, Some(Value::Bool(false)));
}

#[test]
fn a_wrong_setting_of_the_port_is_refused_when_the_device_is_planned() {
    let mut d = opentag_core::config::Device::new("S/R", "S", "R", "dnp3", "192.0.2.40", 20000, vec![]);
    for (params, why) in [
        (json!({"local_port": 65536}), "local_port=65536"),
        (json!({"link_confirm": "yes"}), "link_confirm='yes'"),
        (json!({"transport": "serial", "parity": "X"}), "parity='X'"),
    ] {
        d.params = params.as_object().unwrap().clone();
        let e = DnpDriver::new(&d).err().unwrap();
        assert!(e.contains(why), "{e}");
    }
}

#[tokio::test]
async fn a_device_without_a_transport_says_what_to_set() {
    let mut d = opentag_core::config::Device::new("S/R", "S", "R", "dnp3", "COM3", 0, vec![]);
    d.params = json!({"transport": "unmapped", "com_port": "COM3"}).as_object().unwrap().clone();
    match DnpDriver::new(&d).unwrap().connect().await {
        Err(DriverError::ConnectionLost(e)) => assert!(e.contains("COM3 has no transport yet"), "{e}"),
        other => panic!("{other:?}"),
    }
}

#[cfg(unix)]
mod line {
    use super::*;
    use opentag_testkit::serial::SerialBus;

    #[tokio::test]
    async fn several_outstations_share_a_line_and_one_request_is_on_it_at_a_time() {
        let bus = SerialBus::open(false).unwrap();
        let (a, b) = (Dnp3Outstation::start_on(&bus, 4, 3).await, Dnp3Outstation::start_on(&bus, 5, 3).await);
        a.set(Type::Analog, 0, 1.0, ONLINE);
        b.set(Type::Analog, 0, 2.0, ONLINE);
        let mut da = connected(&a, json!({})).await;
        let mut db = connected(&b, json!({"outstation_address": 5})).await;
        let block = plan(&da, &[("ai", "AI:0", DType::Int32)]);
        for _ in 0..5 {
            let (va, vb) = tokio::join!(read(&mut da, &block), read(&mut db, &block));
            assert_eq!((&va["ai"].value, &vb["ai"].value), (&Some(Value::Int(1)), &Some(Value::Int(2))));
        }
        // the request to the one waits until the one to the other is over
        a.set_behaviour(|b| b.delay = Duration::from_millis(300));
        let mut order = Vec::new();
        {
            let slow = da.read(block.as_ref());
            tokio::pin!(slow);
            let before = a.seen().requests_received;
            tokio::select! {
                _ = &mut slow => panic!("the answer is not due yet"),
                _ = eventually("the first request is on the line", 5, || a.seen().requests_received > before) => {}
            }
            let quick = db.read(block.as_ref());
            tokio::pin!(quick);
            tokio::select! {
                r = &mut slow => { r.unwrap(); order.push("slow"); quick.await.unwrap(); order.push("quick"); }
                r = &mut quick => { r.unwrap(); order.push("quick"); }
            }
        }
        assert_eq!(order, ["slow", "quick"]);
        // a silent one does not close the line for the other
        a.set_behaviour(|b| b.mute = true);
        comm(da.read(block.as_ref()).await);
        comm(da.read(block.as_ref()).await);
        assert!(!da.connected() && db.connected());
        assert_eq!(read(&mut db, &block).await["ai"].value, Some(Value::Int(2)));
    }

    #[tokio::test]
    async fn the_echo_of_a_two_wire_adapter_is_no_answer() {
        let bus = SerialBus::open(true).unwrap();
        let o = Dnp3Outstation::start_on(&bus, 4, 3).await;
        o.set(Type::Analog, 0, 9.0, ONLINE);
        for params in [json!({}), json!({"link_confirm": true})] {
            let mut d = connected(&o, params).await;
            let block = plan(&d, &[("ai", "AI:0", DType::Int32)]);
            assert_eq!(read(&mut d, &block).await["ai"].value, Some(Value::Int(9)));
            d.close().await;
        }
    }

    #[tokio::test]
    async fn a_port_that_goes_away_ends_the_connection() {
        let o = outstation(Transport::Serial).await;
        let d = connected(&o, json!({})).await;
        assert!(d.connected());
        drop(o);
        eventually("the connection ends", 5, || !d.connected()).await;
    }
}
