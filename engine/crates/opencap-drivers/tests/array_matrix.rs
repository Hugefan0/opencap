//! Array tags (D-471), driver by driver: a driver either reads a tag that declares `array: [n]` or the project is
//! refused at load with the reason. Three places say which: the driver's planner, `arrays` in the driver catalogue
//! (what the UI's tag dialog reads) and `driver_reads_arrays` in the core (what `check`, the OPC UA server and the
//! other consumers ask). This test fails when any two of them disagree.

use opencap_core::config::arrays::{driver_reads_arrays, tag_dims, FIELD_DRIVERS, SUFFIX_DRIVERS};
use opencap_core::config::{DType, Device, Tag};
use opencap_drivers::{catalogue_entry, compiled_in, create_driver};
use serde_json::{json, Value as Json};

/// The params a device of `driver` needs to be built at all.
fn params(driver: &str) -> Json {
    match driver {
        "modbus_rtu" | "ab_df1" => json!({"serial_port": "/dev/ttyS0"}),
        _ => json!({}),
    }
}

/// An address at which `driver` reads an `int16`.
fn address(driver: &str) -> &'static str {
    match driver {
        "modbus_tcp" | "modbus_rtu" => "400001",
        "s7" => "DB1,INT0",
        "ab_logix" => "Line1_Values",
        "ab_pccc" | "ab_df1" => "N7:0",
        "melsec_mc" | "omron_fins" => "D100",
        "opcua_client" => "ns=2;s=Line1.Values",
        "simulator" => "CONST(1)",
        "bacnet_ip" => "AO:1.PriorityArray",
        "dnp3" => "AI:1",
        "snmp" => "1.3.6.1.2.1.1.3.0",
        "ads" => "MAIN.aValues",
        "iec104" => "1.1001",
        "enip" => "asm:100",
        other => panic!("the test has no address for the driver {other}"),
    }
}

fn device(driver: &str, tags: Vec<Tag>) -> Device {
    let mut d = Device::new("SITE/PLC", "SITE", "PLC", driver, "192.0.2.10", 502, tags);
    d.params = params(driver).as_object().unwrap().clone();
    d
}

#[test]
fn the_planners_the_catalogue_and_the_core_agree_on_who_reads_arrays() {
    let mut reading = 0;
    for driver in compiled_in() {
        let listed = catalogue_entry(driver).unwrap()["arrays"].as_bool().unwrap_or_else(|| panic!("{driver}: arrays"));
        assert_eq!(listed, driver_reads_arrays(driver), "{driver}: catalogue.json and driver_reads_arrays disagree");
        let shaped = Tag { array: Some(vec![3]), ..Tag::new("T", address(driver), DType::Int16) };
        let loaded = device(driver, vec![shaped.clone()]).validate();
        if !listed {
            // the project does not load, so the planner never sees the tag
            let why = loaded.unwrap_err();
            assert!(
                why.contains("tag 'T': array [3]")
                    && why.contains("reads single values only")
                    && why.contains("one tag per"),
                "{driver}: {why}"
            );
            continue;
        }
        reading += 1;
        loaded.unwrap_or_else(|e| panic!("{driver}: {e}"));
        let drv = create_driver(&device(driver, vec![])).unwrap_or_else(|e| panic!("{driver}: {e}"));
        let plan = drv.plan(&[&shaped]);
        assert!(plan.invalid.is_empty(), "{driver}: {:?}", plan.invalid);
        assert!(plan.blocks.iter().any(|b| b.tags().contains(&"T".to_string())), "{driver}");
        assert_eq!(tag_dims(driver, &shaped), Ok(Some(vec![3])), "{driver}");
    }
    assert!(reading >= 5, "{reading}");
}

/// For the drivers whose address ends in `[n]`, the field and the suffix are the same request on the wire, and a
/// project that says both differently does not load.
#[test]
fn the_array_field_is_the_address_suffix_for_the_drivers_that_have_one() {
    for driver in compiled_in().into_iter().filter(|d| SUFFIX_DRIVERS.contains(d)) {
        let drv = create_driver(&device(driver, vec![])).unwrap_or_else(|e| panic!("{driver}: {e}"));
        for dims in [&[4][..], &[2, 3][..]] {
            let suffix: String = dims.iter().map(|d| format!("[{d}]")).collect();
            let by_field = Tag { array: Some(dims.to_vec()), ..Tag::new("T", address(driver), DType::Int16) };
            let by_suffix = Tag::new("T", &format!("{}{suffix}", address(driver)), DType::Int16);
            let single = Tag::new("T", address(driver), DType::Int16);
            let describe = |t: &Tag| {
                let plan = drv.plan(&[t]);
                assert!(plan.invalid.is_empty(), "{driver} {dims:?}: {:?}", plan.invalid);
                plan.blocks.iter().map(|b| b.describe()).collect::<Vec<_>>()
            };
            assert_eq!(describe(&by_field), describe(&by_suffix), "{driver} {dims:?}");
            assert_ne!(describe(&by_field), describe(&single), "{driver} {dims:?}: the field must change the read");
            assert_eq!(tag_dims(driver, &by_field), tag_dims(driver, &by_suffix), "{driver}");
        }
        let both = Tag { array: Some(vec![5]), ..Tag::new("T", &format!("{}[4]", address(driver)), DType::Int16) };
        let why = device(driver, vec![both]).validate().unwrap_err();
        assert!(why.contains("disagree"), "{driver}: {why}");
    }
}

/// A driver whose address has no array suffix takes the shape from the field alone: a bracket in its address is
/// its own business (a Logix element, an OPC UA node id) and never a shape.
#[test]
fn a_bracket_in_the_address_of_a_field_driver_is_not_a_shape() {
    for driver in compiled_in().into_iter().filter(|d| FIELD_DRIVERS.contains(d)) {
        let t = Tag::new("T", "Recipe[3]", DType::Int16);
        assert_eq!(tag_dims(driver, &t), Ok(None), "{driver}");
    }
}
