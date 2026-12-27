//! RFC 0002 phase 3 (D-590): which drivers have a `Writer`. A driver can write only when its crate implements the capability
//! **and** its name is in `WRITE_DRIVERS` (so a grant on it loads). This test builds every driver the build has and fails
//! if the two disagree, in either direction: a driver that was not enabled for writes has no writer, and a name on the list
//! has one. Run with `--features writes` (without the feature nothing has a writer, which `no_write_in_driver_trait.rs` pins).
#![cfg(feature = "writes")]

mod common;

use common::build;
use opentag_core::config::grants::WRITE_DRIVERS;
use opentag_drivers::compiled_in;

#[test]
fn a_driver_has_a_writer_if_and_only_if_it_is_enabled_for_writes() {
    let mut with = Vec::new();
    let mut without = Vec::new();
    for driver in compiled_in() {
        let has_writer = build(driver).as_writer().is_some();
        assert_eq!(
            has_writer,
            WRITE_DRIVERS.contains(&driver),
            "{driver}: has a writer = {has_writer}, but WRITE_DRIVERS says {}",
            WRITE_DRIVERS.contains(&driver)
        );
        if has_writer {
            with.push(driver);
        } else {
            without.push(driver);
        }
    }
    // the drivers that stay read-only are the ones nobody has enabled, whatever their protocol
    for must_stay_read_only in
        ["ab_pccc", "ab_df1", "omron_fins", "opcua_client", "dnp3", "bacnet_ip", "snmp", "ads", "iec104", "enip"]
    {
        assert!(without.contains(&must_stay_read_only), "{must_stay_read_only} must have no writer: {without:?}");
    }
    for must_write in ["modbus_tcp", "ab_logix", "modbus_rtu", "melsec_mc", "s7", "simulator"] {
        assert!(with.contains(&must_write), "{must_write} has no writer: {with:?}");
    }
}
