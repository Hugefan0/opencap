//! The timing settings of a channel and a device besides the scan rates (CH-05, DEV-16, DEV-17, D-766): their ranges, and how
//! long one connect attempt may take. Pure.

use std::ops::RangeInclusive;
use std::time::Duration;

use serde_json::Value as Json;

use super::drivers::driver_info;
use super::models::{Channel, Device};
use super::serialization;
use crate::worker::safety_timeout_s;

/// `(setting, range)` of a channel: idle time on the wire between two devices, and the requests of a turn in its
/// `serialization_group` (D-768).
pub const CHANNEL_RANGES: [(&str, RangeInclusive<i64>); 2] =
    [("inter_device_delay_ms", 0..=60_000), ("transactions_per_turn", 1..=99)];

/// `(setting, range)` of a device.
pub const DEVICE_RANGES: [(&str, RangeInclusive<i64>); 2] =
    [("connect_timeout_ms", 1_000..=30_000), ("inter_request_delay_ms", 0..=300_000)];

fn fault(key: &str, range: &RangeInclusive<i64>, value: i64) -> Option<String> {
    (!range.contains(&value))
        .then(|| format!("{key} must be between {} and {} (got {value})", range.start(), range.end()))
}

/// `(setting, message)` of every setting in `ranges` that `new` sets or changes against `old` to a value out of range. A
/// value of the wrong JSON type is left to the model.
pub fn faults(
    ranges: &[(&'static str, RangeInclusive<i64>)],
    new: &Json,
    old: Option<&Json>,
) -> Vec<(&'static str, String)> {
    ranges
        .iter()
        .filter(|(key, _)| old.is_none_or(|o| o.get(*key) != new.get(*key)))
        .filter_map(|(key, range)| Some((*key, fault(key, range, new[*key].as_i64()?)?)))
        .collect()
}

pub(super) fn check_channel(ch: &Channel) -> Result<(), String> {
    let [delay, turn] = &CHANNEL_RANGES;
    let why = fault(delay.0, &delay.1, ch.inter_device_delay_ms)
        .or_else(|| fault(turn.0, &turn.1, ch.transactions_per_turn))
        .or_else(|| ch.serialization_group.as_deref().and_then(serialization::fault));
    why.map_or(Ok(()), |why| Err(format!("channel {}: {why}", ch.name)))
}

pub(super) fn check_device(dev: &Device) -> Result<(), String> {
    let [connect, request] = &DEVICE_RANGES;
    let why = dev
        .connect_timeout_ms
        .and_then(|v| fault(connect.0, &connect.1, v))
        .or_else(|| fault(request.0, &request.1, dev.inter_request_delay_ms));
    why.map_or(Ok(()), |why| Err(format!("{}: {why}", dev.id)))
}

/// Where the limit of a connect attempt comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectLimit {
    /// `connect_timeout_ms` of the device.
    Explicit,
    /// The driver names its own (`Driver::connect_timeout`): its connect is more than one exchange.
    Driver,
    /// `timeout_ms` with the margin of every driver call.
    RequestTimeout,
}

impl ConnectLimit {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Driver => "driver",
            Self::RequestTimeout => "request_timeout",
        }
    }
}

/// How long one connect attempt of `dev` may take. `driver` is what its driver says ([`Driver::connect_timeout`]).
///
/// `connect_timeout_ms` can only shorten: a driver gives up by itself after `timeout_ms` for each step of its connect. Over
/// UDP there is no connection to wait for, so it does nothing.
///
/// [`Driver::connect_timeout`]: crate::driver::Driver::connect_timeout
pub fn connect_limit(dev: &Device, driver: Option<Duration>) -> (Duration, ConnectLimit) {
    let (own, from) = match driver {
        Some(d) => (d, ConnectLimit::Driver),
        None => (Duration::from_secs_f64(safety_timeout_s(dev.timeout_ms)), ConnectLimit::RequestTimeout),
    };
    let explicit = dev
        .connect_timeout_ms
        .filter(|_| !driver_info(&dev.driver).is_some_and(|d| d.over_udp(&dev.params)))
        .map(|ms| Duration::from_millis(ms.max(0) as u64));
    match explicit {
        Some(e) if e < own => (e, ConnectLimit::Explicit),
        _ => (own, from),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn device(driver: &str) -> Device {
        Device::new("S/D", "S", "D", driver, "192.0.2.1", 502, vec![])
    }

    #[test]
    fn a_value_out_of_range_is_refused_with_its_range() {
        let mut d = device("modbus_tcp");
        for (connect, request, ok) in [
            (None, 0, true),
            (Some(1_000), 300_000, true),
            (Some(30_000), 0, true),
            (Some(999), 0, false),
            (Some(30_001), 0, false),
            (None, -1, false),
            (None, 300_001, false),
        ] {
            (d.connect_timeout_ms, d.inter_request_delay_ms) = (connect, request);
            assert_eq!(check_device(&d).is_ok(), ok, "{connect:?} {request}");
        }
        assert_eq!(
            check_device(&d).unwrap_err(),
            "S/D: inter_request_delay_ms must be between 0 and 300000 (got 300001)"
        );
        let mut ch = Channel::new("S", vec![]);
        for (v, ok) in [(0, true), (60_000, true), (-1, false), (60_001, false)] {
            ch.inter_device_delay_ms = v;
            assert_eq!(check_channel(&ch).is_ok(), ok, "{v}");
        }
        for (v, ok) in [(1, true), (99, true), (0, false), (100, false)] {
            let ch = Channel { transactions_per_turn: v, ..Channel::new("S", vec![]) };
            assert_eq!(check_channel(&ch).is_ok(), ok, "{v}");
        }
        ch = Channel { serialization_group: Some(String::new()), ..Channel::new("S", vec![]) };
        assert!(check_channel(&ch).unwrap_err().starts_with("channel S: serialization_group must be"));
    }

    #[test]
    fn an_edit_is_judged_on_what_it_changes() {
        let old = json!({"connect_timeout_ms": 5, "inter_request_delay_ms": 10});
        let mut new = old.clone();
        assert!(faults(&DEVICE_RANGES, &new, Some(&old)).is_empty());
        new["inter_request_delay_ms"] = json!(-1);
        let got = faults(&DEVICE_RANGES, &new, Some(&old));
        assert_eq!(got.iter().map(|f| f.0).collect::<Vec<_>>(), ["inter_request_delay_ms"]);
        assert_eq!(faults(&DEVICE_RANGES, &new, None).len(), 2);
        assert!(faults(&DEVICE_RANGES, &json!({"connect_timeout_ms": null}), Some(&old)).is_empty());
    }

    #[test]
    fn the_connect_limit_is_the_shorter_of_the_setting_and_the_drivers_own() {
        let mut d = device("modbus_tcp");
        d.timeout_ms = 2_000;
        let own = Duration::from_millis(2_600);
        assert_eq!(connect_limit(&d, None), (own, ConnectLimit::RequestTimeout));
        let driver = Some(Duration::from_secs(60));
        assert_eq!(connect_limit(&d, driver), (Duration::from_secs(60), ConnectLimit::Driver));
        d.connect_timeout_ms = Some(1_500);
        assert_eq!(connect_limit(&d, None), (Duration::from_millis(1_500), ConnectLimit::Explicit));
        assert_eq!(connect_limit(&d, driver), (Duration::from_millis(1_500), ConnectLimit::Explicit));
        d.connect_timeout_ms = Some(10_000);
        assert_eq!(connect_limit(&d, None), (own, ConnectLimit::RequestTimeout), "the driver gives up before");
    }

    #[test]
    fn a_connect_over_udp_has_no_connect_timeout() {
        for (driver, params, udp) in [
            ("snmp", json!({}), true),
            ("bacnet_ip", json!({}), true),
            ("melsec_mc", json!({}), false),
            ("melsec_mc", json!({"protocol": "udp"}), true),
            ("omron_fins", json!({}), true),
            ("omron_fins", json!({"transport": "tcp"}), false),
            ("s7", json!({}), false),
            ("dnp3", json!({}), false),
            ("dnp3", json!({"transport": "udp"}), true),
        ] {
            let mut d = device(driver);
            d.params = params.as_object().unwrap().clone();
            d.connect_timeout_ms = Some(1_000);
            let from = connect_limit(&d, None).1;
            assert_eq!(from == ConnectLimit::RequestTimeout, udp, "{driver} {params}");
        }
    }
}
