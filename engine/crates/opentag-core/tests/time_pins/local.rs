//! The one line of the pins that names a type of the time library: a local time is written as if it were UTC.

use opentag_core::device_time::{DeviceZone, Fold};

pub fn local_to_utc(zone: &DeviceZone, local: &str) -> (String, Fold) {
    let local = opentag_core::dtypes::parse_date(local).expect("a time").civil();
    let (utc, fold) = zone.local_to_utc(local);
    (opentag_core::value::iso_utc(utc), fold)
}
