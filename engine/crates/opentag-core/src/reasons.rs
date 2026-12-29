//! Stable reason codes (LOG-R6, #133): every `warning` and `error` log line carries `reason`
//! from a closed list next to the free-text `error`, and `/devices/{id}` shows `last_reason`
//! next to `last_error`.
//!
//! Drivers report errors as text, so the code is found from the class (`BlockConfigError`,
//! `ConnectionLost`, ...) and the words of the text. The mapping is pinned by the vectors in
//! `tests/conformance/reasons/` (the simulator's faults included).

/// Device communication (LOG-R6's starting list, plus `unsupported`: the driver is not built or
/// not implemented, and `internal`: a bug, not a device fault).
pub const DEVICE: [&str; 12] = [
    "timeout",
    "refused",
    "reset",
    "unreachable",
    "name_resolution",
    "port_missing",
    "port_busy",
    "line_settings",
    "protocol_error",
    "address_rejected",
    "unsupported",
    "internal",
];
/// Alarms (docs/spec/alarms.md): the reason of an `alarm.activated` warning.
pub const ALARM: [&str; 1] = ["alarm"];
/// Config writes.
pub const CONFIG: [&str; 5] = ["invalid", "read_only", "disk_full", "partial", "io"];
/// Write refusals and outcomes (RFC 0002, `writes` feature). The list is closed: the pipeline cannot refuse
/// with a code that is not here (`writes::tests::every_code_is_a_reason`).
pub const WRITE: [&str; 39] = [
    "write.node_disabled",
    "write.killswitch",
    "write.interface",
    "write.device_disabled",
    "write.no_grant",
    "write.role",
    "write.standby",
    "write.unknown_device",
    "write.unknown_tag",
    "write.type",
    "write.range",
    "write.scale",
    "write.not_allowed",
    "write.bit_in_word",
    "write.step",
    "write.stale",
    "write.interlock",
    "write.interlock_unknown",
    "write.maintenance_closed",
    "write.rate_tag",
    "write.rate_device",
    "write.rate_principal",
    "write.rate_node",
    "write.suspended",
    "write.replay",
    "write.bad_request",
    "write.identity",
    "write.token",
    "write.state",
    "write.expired",
    "write.same_principal",
    "write.not_requester",
    "write.account",
    "write.audit_unavailable",
    "write.no_writer",
    "write.not_sent",
    "write.device_rejected",
    "write.unknown_outcome",
    "write.cancelled",
];
/// The outbox.
pub const OUTBOX: [&str; 3] = ["disk_full", "io", "corrupt"];

/// True for any code of any list.
pub fn is_reason(code: &str) -> bool {
    DEVICE.contains(&code)
        || ALARM.contains(&code)
        || CONFIG.contains(&code)
        || OUTBOX.contains(&code)
        || WRITE.contains(&code)
}

/// The device-communication code for a failure's text (`CommError`, `ConnectionLost`, ...).
pub fn classify_comm(text: &str) -> &'static str {
    let t = text.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
    if has(&["name or service not known", "lookup", "resolve", "no such host", "nodename", "name resolution"]) {
        "name_resolution"
    } else if has(&["refused", "simulated connect failure"]) {
        "refused"
    } else if has(&["reset", "broken pipe", "closed by peer", "connection closed", "aborted", "unexpected eof"]) {
        "reset"
    } else if has(&["unreachable", "no route", "host is down", "network is down", "cannot bind to the local address"]) {
        "unreachable"
    } else if has(&[
        "timed out",
        "timeout",
        "no answer",
        "no reply",
        "did not answer",
        "did not reply",
        "deadline",
        "simulated read failure",
    ]) {
        "timeout"
    } else if has(&["resource busy", "port is busy", "access is denied", "permission denied", "in use by"]) {
        "port_busy"
    } else if has(&["no such file", "could not open", "cannot open", "port not found", "does not exist"]) {
        "port_missing"
    } else if has(&["baud", "parity", "stop bits", "line settings", "framing"]) {
        "line_settings"
    } else {
        "protocol_error"
    }
}

/// The code for a driver error, from its class name (`DriverError::class_name`) and its text.
pub fn classify(class: &str, text: &str) -> &'static str {
    match class {
        "BlockConfigError" => "address_rejected",
        "NotImplementedError" => "unsupported",
        "Exception" => "internal",
        _ => classify_comm(text),
    }
}

/// The code for a device's `last_error` text, as the worker writes it (`<block>: CommError: ...`,
/// `connect failed: ...`, `<block>: rejected: BlockConfigError: ...`).
pub fn of_last_error(text: &str) -> &'static str {
    if text.contains("BlockConfigError") || text.contains(": rejected: ") {
        "address_rejected"
    } else if text.contains("NotImplementedError") {
        "unsupported"
    } else if text.starts_with("internal error") {
        "internal"
    } else {
        classify_comm(text)
    }
}

/// The code a warning or error event gets when its call site names none: by event name first,
/// then by the words of its `error` text, else `internal`.
pub fn event_default(event: &str, error: Option<&str>) -> &'static str {
    match event {
        "device.unsupported" => return "unsupported",
        "device.idle" => return "address_rejected",
        "device.loop_error"
        | "channel.on_cycle_error"
        | "north.lagged"
        | "north.plugin_failed"
        | "north.plugin_restarted"
        | "publisher_loop_ended" => return "internal",
        "north.plugin_stop_timeout" => return "timeout",
        "reload_failed" | "mqtt_settings_changed" | "sparkplug.command_invalid" => return "invalid",
        "saf_not_wal" | "sd_notify failed" | "api.sign_in_not_recorded" => return "io",
        "saf_dropped_oldest" | "saf.disk_low" | "saf.memory_full" => return "disk_full",
        "saf.open_failed" | "saf.write_failed" | "saf.location_invalid" | "saf.adopt_failed" => return "io",
        "saf.legacy_ignored" => return "invalid",
        "saf.corrupt" => return "corrupt",
        "mqtt_message_rejected" => return "protocol_error",
        "api.sign_in_refused" => return "refused",
        "alarm.activated" => return "alarm",
        "alarm.store_failed" | "alarm.persist_failed" | "alarm.publish_failed" => return "io",
        "logger.outbox_failed" | "logger.reject_file_failed" => return "io",
        "logger.config_failed" | "accounts" | "api.no_accounts" => return "invalid",
        "logger.rows_rejected" => return "protocol_error",
        _ => {}
    }
    if event.contains("rejected") {
        return "address_rejected";
    }
    match error {
        Some(e) => classify_comm(e),
        None if event.starts_with("plugin.") || event.starts_with("ab_logix.") || event.contains("cpu_error") => {
            "protocol_error"
        }
        None => "internal",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_default_is_in_a_closed_list() {
        for event in ["device.block_rejected", "mqtt_disconnected", "saf_dropped_oldest", "plugin.log", "x"] {
            for error in [None, Some("Connection refused (os error 111)")] {
                assert!(is_reason(event_default(event, error)), "{event}");
            }
        }
    }

    #[test]
    fn words_of_the_text_pick_the_code() {
        assert_eq!(classify_comm("Connection refused (os error 111)"), "refused");
        assert_eq!(classify_comm("failed to lookup address information: Name or service not known"), "name_resolution");
        assert_eq!(classify_comm("something else entirely"), "protocol_error");
        assert_eq!(classify("BlockConfigError", "x"), "address_rejected");
        assert_eq!(event_default("mqtt_disconnected", Some("Connection reset by peer")), "reset");
    }
}
