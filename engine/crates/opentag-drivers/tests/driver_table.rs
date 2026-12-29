//! The driver table (`opentag-core/src/config/drivers.rs`) says what the rest of the engine may assume about a driver, and
//! the driver's own `catalogue.json` says what its parameters are. Where the two speak of the same thing they must agree:
//! this test fails when a parameter is renamed in one place, or a driver gets one that its row does not mention.

use opentag_core::config::driver_info;
use opentag_drivers::catalogue;
use serde_json::{json, Value as Json};

/// The parameters that set a byte or word order, in every driver that has one.
const ORDER_PARAMS: [&str; 3] = ["first_word_low", "byte_order_big", "first_dword_low"];

/// (driver name, the properties of its `params_schema`).
fn params() -> impl Iterator<Item = (&'static str, &'static Json)> {
    catalogue().iter().map(|e| (e["name"].as_str().unwrap(), &e["params_schema"]["properties"]))
}

#[test]
fn the_order_params_are_the_ones_the_driver_has() {
    for (driver, props) in params() {
        let has: Vec<&str> = ORDER_PARAMS.into_iter().filter(|p| !props[p].is_null()).collect();
        let row = driver_info(driver).unwrap().order_params;
        assert_eq!(row, has, "{driver}: `order_params` of the driver table against catalogue.json");
    }
}

/// The lock of D-772, and what the catalogue and so the web UI say about it.
#[test]
fn a_param_that_is_locked_over_the_api_says_so() {
    for (driver, props) in params() {
        let says =
            |p: &Json| p["description"].as_str().is_some_and(|d| d.contains("on the computer of the engine only"));
        let has: Vec<&str> =
            props.as_object().unwrap().iter().filter(|(_, p)| says(p)).map(|(name, _)| name.as_str()).collect();
        assert_eq!(driver_info(driver).unwrap().file_params, has, "{driver}: `file_params` of the driver table");
    }
}

#[test]
fn a_driver_zeroes_nonnormal_floats_when_that_is_the_default_of_its_param() {
    for (driver, props) in params() {
        let zeroes = driver_info(driver).unwrap().zeroes_nonnormal_floats;
        assert_eq!(props["nonnormal_float"]["default"] == "zero", zeroes, "{driver}");
    }
}

#[test]
fn a_serial_driver_has_the_params_of_a_line() {
    for (driver, props) in params() {
        let Some(link) = driver_info(driver).unwrap().serial() else {
            assert!(props["com_port"].is_null(), "{driver} has a com_port, so its link is Link::Serial");
            continue;
        };
        for name in ["com_port", "baudrate", "parity", "bytesize", "stopbits"] {
            assert!(!props[name].is_null(), "{driver}: {name}");
        }
        let offered = props["transport"]["enum"].as_array().unwrap();
        assert!(link.transports.iter().all(|t| offered.contains(&json!(t))), "{driver}: {offered:?}");
        for (name, default) in link.line_params {
            assert_eq!(props[name]["default"], *default, "{driver}: {name}");
        }
    }
}

/// `modicon_addresses` is what gives a dynamic tag its type and the field check its neighbours.
#[test]
fn the_modicon_drivers_show_modicon_addresses() {
    for e in catalogue() {
        let modicon = |a: &Json| a.as_str().unwrap().starts_with("40000");
        let row = driver_info(e["name"].as_str().unwrap()).unwrap();
        assert_eq!(
            e["address_examples"].as_array().unwrap().iter().any(modicon),
            row.modicon_addresses,
            "{}",
            row.name
        );
    }
}
