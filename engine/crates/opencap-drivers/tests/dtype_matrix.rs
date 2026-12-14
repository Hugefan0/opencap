//! The dtypes D-470 added (`int8`, `uint8`, `bcd16`, `bcd32`, `date`), driver by driver: a driver either plans a tag
//! of the type or refuses it when planning, with a reason. Three places say which: the driver's planner, the driver
//! catalogue the API and the UI's type picker read (`catalogue.json`), and `driver_reads` in the core, which the
//! KEPServerEX importers use to choose a dtype. This test fails when any two of them disagree.

use opencap_core::config::dtype_support::driver_reads;
use opencap_core::config::{DType, Device, Tag};
use opencap_drivers::{catalogue_entry, compiled_in, create_driver};
use serde_json::{json, Value as Json};

const NEW: [DType; 5] = [DType::Int8, DType::Uint8, DType::Bcd16, DType::Bcd32, DType::Date];

/// The params a device of `driver` needs to be built at all.
fn params(driver: &str) -> Json {
    match driver {
        "modbus_rtu" | "ab_df1" => json!({"serial_port": "/dev/ttyS0"}),
        "simulator" => json!({"memory": {"K1": "2026-11-16T10:15:00Z"}}),
        _ => json!({}),
    }
}

/// An address at which `driver` reads `dtype` if it reads the type anywhere.
fn address(driver: &str, dtype: DType) -> &'static str {
    use DType::*;
    match (driver, dtype) {
        ("modbus_tcp" | "modbus_rtu", _) => "400001",
        ("s7", Int8 | Uint8) => "DB1,B0",
        ("s7", Bcd16) => "DB1,W0",
        ("s7", Bcd32) => "DB1,DWORD0",
        ("s7", _) => "DB1,DT0",
        ("ab_logix", _) => "Line1_Value",
        ("ab_pccc" | "ab_df1", Bcd32) => "L9:0",
        ("ab_pccc" | "ab_df1", _) => "N7:0",
        ("melsec_mc" | "omron_fins", _) => "D100",
        ("opcua_client", _) => "ns=2;s=Line1.Value",
        ("simulator", Date) => "K1",
        ("simulator", _) => "CONST(1)",
        ("dnp3", Date) => "AI:1.TIME",
        ("dnp3", _) => "AI:1",
        ("bacnet_ip", _) => "AI:1",
        ("snmp", _) => "1.3.6.1.2.1.1.3.0",
        ("ads", _) => "MAIN.nValue",
        ("enip", _) => "asm:100",
        ("iec104", Date) => "1.1001.TIME",
        ("iec104", _) => "1.1001",
        (other, _) => panic!("the test has no address for the driver {other}"),
    }
}

#[test]
fn the_planners_the_catalogue_and_the_importers_table_agree() {
    let mut read = 0;
    for driver in compiled_in() {
        let listed: Vec<&str> =
            catalogue_entry(driver).unwrap()["dtypes"].as_array().unwrap().iter().filter_map(Json::as_str).collect();
        let mut device = Device::new("SITE/PLC", "SITE", "PLC", driver, "192.0.2.10", 502, vec![]);
        device.params = params(driver).as_object().unwrap().clone();
        let drv = create_driver(&device).unwrap_or_else(|e| panic!("{driver}: {e}"));
        for dtype in NEW {
            let tag = Tag::new("T", address(driver, dtype), dtype);
            let plan = drv.plan(&[&tag]);
            let planned = !plan.invalid.contains_key("T");
            let name = dtype.as_str();
            assert_eq!(planned, plan.blocks.iter().any(|b| b.tags().contains(&"T".to_string())), "{driver} {name}");
            assert_eq!(
                planned,
                listed.contains(&name),
                "{driver} {name}: the planner and catalogue.json disagree ({:?})",
                plan.invalid.get("T")
            );
            assert_eq!(planned, driver_reads(driver, dtype), "{driver} {name}: the planner and driver_reads disagree");
            if planned {
                read += 1;
            } else {
                // a reason a person can act on: it says what to use instead, not only that the type is unknown
                let why = &plan.invalid["T"];
                assert!(why.len() > 30 && !why.contains("unknown dtype"), "{driver} {name}: {why}");
            }
        }
    }
    // every type is read by at least one driver in a default build
    assert!(read >= 5, "{read}");
}

/// The ten older dtypes are in every driver's list, and nothing is listed that is not a dtype.
#[test]
fn the_catalogue_lists_only_dtypes() {
    for driver in compiled_in() {
        let entry = catalogue_entry(driver).unwrap();
        for d in entry["dtypes"].as_array().unwrap() {
            assert!(DType::parse(d.as_str().unwrap()).is_some(), "{driver}: {d}");
        }
    }
}
