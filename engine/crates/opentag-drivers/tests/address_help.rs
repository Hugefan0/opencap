//! The address help of every driver (`address_help` and `address_examples` in its catalogue.json, UI-07, D-775) is about addresses that
//! the driver takes: each example is planned, and those of the help with the dtype beside them.

mod common;

use common::device;
use opentag_core::config::{driver_info, DType, Tag};
use opentag_core::driver::Driver;
use opentag_drivers::{catalogue_entry, compiled_in, create_driver};
use serde_json::{json, Map};

/// With the parameters that some of the addresses need.
fn build(driver: &str) -> Box<dyn Driver> {
    let mut device = device(driver, Vec::new());
    device.params.extend(match driver {
        "snmp" => Map::from_iter([("traps".to_string(), json!(true))]),
        "simulator" => Map::from_iter([("memory".to_string(), json!({"K1": 5}))]),
        _ => Map::new(),
    });
    create_driver(&device).unwrap()
}

#[test]
fn every_example_of_the_address_help_plans_with_its_dtype() {
    for driver in compiled_in() {
        let help = catalogue_entry(driver).unwrap()["address_help"].clone();
        let forms = help.as_array().unwrap_or_else(|| panic!("{driver} has no address_help"));
        assert!(forms.len() >= 3, "{driver}");
        for form in forms {
            let of = |key: &str| {
                form[key].as_str().filter(|t| !t.is_empty()).unwrap_or_else(|| panic!("{driver}: {key}: {form}"))
            };
            let dtype = DType::parse(of("dtype")).unwrap_or_else(|| panic!("{driver}: no such dtype: {form}"));
            assert!(driver_info(driver).unwrap().reads(dtype) && !of("area").is_empty() && !of("form").is_empty());
            let tag = Tag::new("T", of("example"), dtype);
            let plan = build(driver).plan(&[&tag]);
            assert_eq!(plan.invalid.get("T"), None, "{driver}: {form}");
        }
    }
}

#[test]
fn every_address_example_plans_with_some_dtype() {
    for driver in compiled_in() {
        for example in catalogue_entry(driver).unwrap()["address_examples"].as_array().unwrap() {
            let address = example.as_str().unwrap();
            let takes = |dtype: &DType| build(driver).plan(&[&Tag::new("T", address, *dtype)]).invalid.is_empty();
            assert!(
                DType::ALL.iter().any(takes),
                "{driver}: {address}: {:?}",
                build(driver).plan(&[&Tag::new("T", address, DType::Int16)]).invalid
            );
        }
    }
}
