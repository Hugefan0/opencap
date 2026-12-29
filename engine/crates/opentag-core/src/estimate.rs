//! How long the wire of a channel is busy, estimated from the block plans alone (`check`, `GET /api/v1/project/validate`).
//!
//! A request takes the assumed round trip; `inter_request_delay_ms` and `inter_device_delay_ms` add the time the channel
//! waits (D-766). The estimate is an upper one: a pause that ends while other devices are served costs less than it says.

use std::collections::BTreeMap;

use crate::config::{Channel, Device, ScanMode};
use crate::registry::{DevicePlan, Registry};

/// One channel, over its enabled devices without those that are read on demand.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ChannelEstimate {
    pub wire_requests: usize,
    /// One pass over every rate group of every device.
    pub cycle_ms: f64,
    /// Share of the time the channel is busy; above 1 its cycles overrun.
    pub load: f64,
}

/// The most changes of device there can be among requests of which each device has a share: devices take turns request by
/// request, so all of them when no device has more than half.
fn device_changes(requests: impl Iterator<Item = f64>) -> f64 {
    let (total, most) = requests.fold((0.0, 0.0f64), |(sum, most), r| (sum + r, most.max(r)));
    total.min(2.0 * (total - most))
}

pub fn estimate_channel(channel: &Channel, registry: &Registry, rtt_ms: f64) -> ChannelEstimate {
    estimate_devices(channel, &channel.devices.iter().collect::<Vec<_>>(), registry, rtt_ms)
}

/// `devices` as if they were all that a channel with the settings of `channel` has.
pub fn estimate_devices(channel: &Channel, devices: &[&Device], registry: &Registry, rtt_ms: f64) -> ChannelEstimate {
    let plans: Vec<&DevicePlan> = devices
        .iter()
        .filter(|d| d.enabled && d.scan_mode != ScanMode::Demand)
        .filter_map(|d| registry.plans.get(&d.id))
        .map(|p| p.as_ref())
        .filter(|p| p.ok())
        .collect();
    let gap = channel.inter_device_delay_ms as f64;
    ChannelEstimate {
        wire_requests: plans.iter().map(|p| p.wire_requests()).sum(),
        cycle_ms: plans.iter().map(|p| p.est_cycle_ms(rtt_ms)).sum::<f64>()
            + gap * device_changes(plans.iter().map(|p| p.polled_blocks() as f64)),
        load: plans.iter().map(|p| p.est_load(rtt_ms)).sum::<f64>()
            + gap * device_changes(plans.iter().map(|p| p.blocks_per_ms())),
    }
}

/// The channels that share a medium (D-768) by their group, each with the sum of what its enabled channels do: only one of them
/// sends at a time.
pub fn estimate_groups(
    channels: &[Channel],
    registry: &Registry,
    rtt_ms: f64,
) -> BTreeMap<String, (Vec<String>, ChannelEstimate)> {
    let mut groups: BTreeMap<String, (Vec<String>, ChannelEstimate)> = BTreeMap::new();
    for channel in channels.iter().filter(|c| c.enabled) {
        let Some(group) = &channel.serialization_group else { continue };
        let one = estimate_channel(channel, registry, rtt_ms);
        let (names, sum) = groups.entry(group.clone()).or_default();
        names.push(channel.name.clone());
        sum.wire_requests += one.wire_requests;
        sum.cycle_ms += one.cycle_ms;
        sum.load += one.load;
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_take_turns_as_far_as_their_requests_go() {
        assert_eq!(device_changes([4.0].into_iter()), 0.0, "one device never changes");
        assert_eq!(device_changes([2.0, 2.0].into_iter()), 4.0, "A B A B, and A again");
        assert_eq!(device_changes([5.0, 1.0].into_iter()), 2.0, "to the small one and back");
        assert_eq!(device_changes([0.0, 3.0].into_iter()), 0.0, "a device without requests is not there");
        assert_eq!(device_changes(std::iter::empty()), 0.0);
    }
}
