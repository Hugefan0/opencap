//! Typed view of `Device.params` for dnp3 (docs/driver_params.md). Unknown keys are ignored; `null` means the
//! default. Defaults follow KEPServerEX's DNP3 Client where it has the setting.

use opentag_core::config::Device;
use opentag_core::params::Params;
use opentag_dnp3::app::Classes;

/// Highest data link address a station may use (65520..65535 are reserved).
pub const MAX_ADDRESS: u16 = 65_519;
pub const ANALOG_VARIATIONS: std::ops::RangeInclusive<u8> = 0..=6;

/// Which time an event's value is stamped with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceTime {
    /// The outstation's, unless it says its clock is not set (IIN1.4 NEED_TIME, or an unsynchronised time base).
    Auto,
    Always,
    /// The time the reply arrived.
    Never,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DnpParams {
    pub master_address: u16,
    pub outstation_address: u16,
    /// Seconds between integrity polls; 0 = only at connect and when the outstation calls for one.
    pub integrity_interval_s: u32,
    /// The classes an event poll asks for. None selected: every scan reads class 0 (static data) instead.
    pub event_classes: Classes,
    /// Send ENABLE_UNSOLICITED for the selected classes after connecting.
    pub unsolicited: bool,
    /// 0: the outstation's default static analog variation; 1..6: also ask for g30 in this variation.
    pub analog_variation: u8,
    pub device_time: DeviceTime,
    /// `update_mode: subscribe` (D-495): events are delivered between scans (event polls of their own, and the
    /// outstation's unsolicited responses when `unsolicited` is on), every one of them with its own time.
    pub subscribe: bool,
    /// Milliseconds between event polls (a class 1/2/3 read) of a subscribed device; 0 = none (unsolicited only).
    pub event_poll_ms: u32,
    /// Send user data with link-layer confirmation (D-773).
    pub link_confirm: bool,
    /// UDP: the local port the outstation answers to; 0: any free one.
    pub local_port: u16,
}

/// Default of `event_poll_ms`, and its limits.
pub const EVENT_POLL_DEFAULT_MS: u32 = 1000;
pub const EVENT_POLL_MIN_MS: u32 = 50;
pub const EVENT_POLL_MAX_MS: u32 = 3_600_000;

impl DnpParams {
    pub fn from_device(device: &Device) -> Result<Self, String> {
        let p = Params::new("dnp3", &device.params);
        let master_address = p.int("master_address", 0..=MAX_ADDRESS)?.unwrap_or(3);
        let outstation_address = p.int("outstation_address", 0..=MAX_ADDRESS)?.unwrap_or(4);
        if master_address == outstation_address {
            return Err(format!(
                "dnp3: master_address and outstation_address are both {master_address}; they must differ"
            ));
        }
        let times = [("auto", DeviceTime::Auto), ("always", DeviceTime::Always), ("never", DeviceTime::Never)];
        let subscribe = p.subscribes()?;
        let unsolicited = p.flag("unsolicited", false)?;
        let event_poll_ms = match p.get("event_poll_ms").and_then(|v| v.as_i64()) {
            Some(0) => 0,
            _ => p.int("event_poll_ms", EVENT_POLL_MIN_MS..=EVENT_POLL_MAX_MS)?.unwrap_or(EVENT_POLL_DEFAULT_MS),
        };
        let event_classes = Classes {
            c1: p.flag("class1_events", true)?,
            c2: p.flag("class2_events", true)?,
            c3: p.flag("class3_events", true)?,
        };
        if subscribe && event_poll_ms == 0 && !(unsolicited && event_classes.any()) {
            return Err(
                "dnp3: update_mode subscribe with event_poll_ms 0 needs unsolicited: true and at least one of \
                 class1_events, class2_events, class3_events: nothing else would ever report an event"
                    .into(),
            );
        }
        opentag_serial::SerialSettings::from_params(&device.params)?; // a wrong one shows when the device is planned
        Ok(Self {
            master_address,
            outstation_address,
            integrity_interval_s: p.int("integrity_interval_s", 0..=2_592_000)?.unwrap_or(3600),
            event_classes,
            unsolicited,
            analog_variation: p.int("analog_variation", ANALOG_VARIATIONS)?.unwrap_or(0),
            device_time: p.choice("device_time", &times, "must be auto, always or never")?.unwrap_or(DeviceTime::Auto),
            subscribe,
            event_poll_ms,
            link_confirm: p.flag("link_confirm", false)?,
            local_port: p.int("local_port", 0..=u16::MAX)?.unwrap_or(0),
        })
    }
}
