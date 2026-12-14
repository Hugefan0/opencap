//! Typed view of `Device.params` for enip (docs/driver_params.md). Unknown keys are ignored; `null` means the default.
//! EtherNet/IP explicit messaging has no password and the project holds nothing secret.

use serde_json::{Map, Value as Json};

use opencap_core::config::Device;
use opencap_core::pyfmt::py_repr_json;

pub const DEFAULT_PORT: u16 = 44818;
pub const DEFAULT_MAX_REPLY: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnipParams {
    /// The most data bytes one reply may hold: a tag that reaches past it is refused when it is planned, and a frame
    /// longer than it (plus the headers) is not read.
    pub max_reply_bytes: usize,
}

fn bad(key: &str, v: &Json, what: &str) -> String {
    format!("enip param {key}={}: {what}", py_repr_json(v))
}

fn int(p: &Map<String, Json>, key: &str, lo: i64, hi: i64) -> Result<Option<i64>, String> {
    match p.get(key).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(v) => match v.as_i64() {
            Some(n) if (lo..=hi).contains(&n) => Ok(Some(n)),
            Some(_) => Err(bad(key, v, &format!("must be {lo}..{hi}"))),
            None => Err(bad(key, v, "expected an integer")),
        },
    }
}

impl EnipParams {
    pub fn from_device(device: &Device) -> Result<Self, String> {
        let p = &device.params;
        Ok(Self {
            max_reply_bytes: int(p, "max_reply_bytes", 16, 65_000)?.unwrap_or(DEFAULT_MAX_REPLY as i64) as usize,
        })
    }
}
