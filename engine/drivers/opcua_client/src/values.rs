//! StatusCode -> quality ([`status_quality`]) and Variant -> tag value ([`decode_value`]).
//!
//! An array tag (D-472) reads a node whose value is an array: every element is decoded like a single value of the
//! tag's dtype, and the node's shape must be the tag's (`[n]`, or `[rows, cols]` with the node's ArrayDimensions).
//! The polled Read and a monitored item's notification both come through [`data_value_to_tag`], so a value means
//! the same whichever way it arrived.

use opcua::types::{DataValue, StatusCode, Variant};
use opentag_core::time::Timestamp;

use opentag_core::config::arrays::{dims_text, element_count};
use opentag_core::config::DType;
use opentag_core::decode::{integer, shape, whole};
use opentag_core::dtypes::{date_value, parse_date};
use opentag_core::value::{Quality, TagValue, Value};

/// "This node, as configured, cannot be read": BadNodeIdUnknown, BadNodeIdInvalid,
/// BadAttributeIdInvalid, BadNotReadable, BadUserAccessDenied.
const CONFIG_STATUS: [u32; 5] = [0x8034_0000, 0x8033_0000, 0x8035_0000, 0x803A_0000, 0x801F_0000];

/// Good* -> good; Uncertain* -> stale (the uncertain value is not stored); the config codes ->
/// bad_config; every other Bad -> bad_comm. The low 16 bits are info bits and are ignored.
pub fn status_quality(code: StatusCode) -> Quality {
    let bits = code.bits();
    match bits >> 30 {
        0 => Quality::Good,
        1 => Quality::Stale,
        _ if CONFIG_STATUS.contains(&(bits & 0xFFFF_0000)) => Quality::BadConfig,
        _ => Quality::BadComm,
    }
}

fn number(v: &Variant) -> Option<f64> {
    Some(match v {
        Variant::Boolean(b) => f64::from(u8::from(*b)),
        Variant::SByte(x) => f64::from(*x),
        Variant::Byte(x) => f64::from(*x),
        Variant::Int16(x) => f64::from(*x),
        Variant::UInt16(x) => f64::from(*x),
        Variant::Int32(x) => f64::from(*x),
        Variant::UInt32(x) => f64::from(*x),
        Variant::Int64(x) => *x as f64,
        Variant::UInt64(x) => *x as f64,
        Variant::Float(x) => f64::from(*x),
        Variant::Double(x) => *x,
        _ => return None,
    })
}

fn whole_number(v: &Variant) -> Option<i128> {
    Some(match v {
        Variant::Boolean(b) => i128::from(*b),
        Variant::SByte(x) => i128::from(*x),
        Variant::Byte(x) => i128::from(*x),
        Variant::Int16(x) => i128::from(*x),
        Variant::UInt16(x) => i128::from(*x),
        Variant::Int32(x) => i128::from(*x),
        Variant::UInt32(x) => i128::from(*x),
        Variant::Int64(x) => i128::from(*x),
        Variant::UInt64(x) => i128::from(*x),
        _ => return None,
    })
}

/// Why a dtype has no OPC UA reading at all (D-470), found when the tags are planned.
pub fn no_opcua_form(dtype: DType) -> Option<&'static str> {
    match dtype {
        DType::Bcd16 | DType::Bcd32 => Some(
            "an OPC UA server says the type of every value and none of them is BCD: use the node's own integer type (uint16, uint32)",
        ),
        _ => None,
    }
}

/// How a tag reads its node: one value of its dtype, or (an array tag) an array of them in a shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    pub dtype: DType,
    /// The shape of an array tag, `[n]` or `[rows, cols]`; `None` for a single value.
    pub dims: Option<Vec<u32>>,
}

impl From<DType> for Reading {
    fn from(dtype: DType) -> Self {
        Self { dtype, dims: None }
    }
}

/// The most elements of one array value: the OPC UA stack refuses to decode a longer array, and with it the whole
/// response that carries it.
pub const MAX_ARRAY_ELEMENTS: u64 = 1000;

/// Why an array tag of `dims` is not read at all, found when the tags are planned.
pub fn array_refusal(dims: &[u32]) -> Option<String> {
    let n = element_count(dims);
    (n > MAX_ARRAY_ELEMENTS).then(|| {
        format!(
            "array {}: {n} elements, and this driver reads at most {MAX_ARRAY_ELEMENTS} in one value",
            dims_text(dims)
        )
    })
}

/// An array Variant as an array tag of `dims`: a list of the elements, or a list of rows. A ByteString is the
/// array of its bytes (servers send a Byte array that way). `Err` is the decode failure (bad_decode).
pub fn decode_array(dtype: DType, dims: &[u32], v: &Variant) -> Result<Value, String> {
    let bytes: Vec<Variant>;
    let (elements, own): (&[Variant], Vec<u32>) = match v {
        Variant::Array(a) => {
            let own = match a.dimensions.as_deref() {
                Some(d) if d.len() > 1 => d.to_vec(),
                _ => vec![a.values.len() as u32],
            };
            (&a.values, own)
        }
        Variant::ByteString(b) => {
            bytes = b.value.as_deref().unwrap_or_default().iter().map(|x| Variant::Byte(*x)).collect();
            (&bytes, vec![bytes.len() as u32])
        }
        Variant::Empty => return Err("cannot read an empty value as an array".into()),
        _ => return Err(format!("the node holds a single value and the tag says array {}", dims_text(dims))),
    };
    if own != dims {
        return Err(format!("the node holds an array {} and the tag says array {}", dims_text(&own), dims_text(dims)));
    }
    let flat = elements
        .iter()
        .enumerate()
        .map(|(i, e)| decode_value(dtype, e).map_err(|why| format!("element {i}: {why}")))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(shape(flat, dims))
}

/// `ticks` is exact for every time the 64 bits of OPC UA can hold.
fn utc_of(t: opcua::types::DateTime) -> Timestamp {
    Timestamp::from_filetime(t.ticks())
}

/// A Variant as the tag's dtype. `Err` is the decode failure (bad_decode).
pub fn decode_value(dtype: DType, v: &Variant) -> Result<Value, String> {
    if dtype == DType::Date {
        // a DateTime, or a string that is one (ISO 8601); a number is not a date
        return match v {
            Variant::DateTime(t) => Ok(date_value(utc_of(**t))),
            Variant::String(s) => s
                .value()
                .as_deref()
                .and_then(parse_date)
                .map(date_value)
                .ok_or_else(|| "the string is not an ISO 8601 date and time".to_string()),
            other => Err(format!("cannot read {} as a date: the node is not a DateTime", variant_name(other))),
        };
    }
    if let Some(why) = no_opcua_form(dtype) {
        return Err(why.to_string());
    }
    if dtype == DType::String {
        return match v {
            Variant::String(s) => Ok(Value::Str(s.value().clone().unwrap_or_default())),
            Variant::LocalizedText(t) => Ok(Value::Str(t.text.value().clone().unwrap_or_default())),
            Variant::QualifiedName(n) => Ok(Value::Str(n.name.value().clone().unwrap_or_default())),
            Variant::ByteString(b) => {
                Ok(Value::Str(b.value.clone().unwrap_or_default().iter().map(|&c| c as char).collect()))
            }
            other => match number(other) {
                Some(_) => Ok(Value::Str(match other {
                    Variant::Boolean(b) => if *b { "True" } else { "False" }.to_string(),
                    o => whole_number(o)
                        .map_or_else(|| number(o).map_or_else(String::new, |f| f.to_string()), |i| i.to_string()),
                })),
                None => Err(format!("cannot read {} as a string", variant_name(other))),
            },
        };
    }
    let Some(f) = number(v) else { return Err(format!("cannot read {} as {dtype}", variant_name(v))) };
    match dtype {
        DType::Bool => {
            if f.is_nan() {
                Err("NaN as bool".into())
            } else {
                Ok(Value::Bool(f != 0.0))
            }
        }
        DType::Float32 | DType::Float64 => Ok(Value::Float(f)),
        _ => {
            let n = match whole_number(v) {
                Some(n) => n,
                None => whole(f.round()).ok_or_else(|| format!("{f} does not fit {dtype}"))?,
            };
            integer(n, dtype)
        }
    }
}

fn variant_name(v: &Variant) -> &'static str {
    match v {
        Variant::Empty => "an empty value",
        Variant::Array(_) => "an array",
        _ => "this type",
    }
}

/// One node's DataValue as a tag's store entry: what a Read returned, or what a monitored item was notified of.
pub fn data_value_to_tag(dv: &DataValue, reading: &Reading) -> TagValue {
    let status = dv.status.unwrap_or(StatusCode::Good);
    let ts = dv.source_timestamp.or(dv.server_timestamp).map(utc_of);
    let quality = status_quality(status);
    if quality != Quality::Good {
        return TagValue::bad(quality, ts);
    }
    let decoded = dv.value.as_ref().map(|v| match &reading.dims {
        Some(dims) => decode_array(reading.dtype, dims, v),
        None => decode_value(reading.dtype, v),
    });
    match decoded {
        Some(Ok(v)) => TagValue::new(Some(v), Quality::Good, ts),
        _ => TagValue::bad(Quality::BadDecode, ts),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_mapping() {
        assert_eq!(status_quality(StatusCode::Good), Quality::Good);
        assert_eq!(status_quality(StatusCode::UncertainLastUsableValue), Quality::Stale);
        assert_eq!(status_quality(StatusCode::BadNodeIdUnknown), Quality::BadConfig);
        assert_eq!(status_quality(StatusCode::BadUserAccessDenied), Quality::BadConfig);
        assert_eq!(status_quality(StatusCode::BadCommunicationError), Quality::BadComm);
        assert_eq!(status_quality(StatusCode::BadNoCommunication), Quality::BadComm);
    }

    #[test]
    fn the_dtypes_of_d470() {
        use opentag_core::time::Timestamp;
        assert_eq!(decode_value(DType::Int8, &Variant::from(-128i8)), Ok(Value::Int(-128)));
        assert_eq!(decode_value(DType::Uint8, &Variant::from(255u8)), Ok(Value::Int(255)));
        assert_eq!(decode_value(DType::Int8, &Variant::from(200u8)), Err("200 does not fit int8".into()));
        assert_eq!(decode_value(DType::Uint8, &Variant::from(256i32)), Err("256 does not fit uint8".into()));
        let t = Timestamp::utc(2026, 11, 16, 10, 15, 0).unwrap();
        let ua = opcua::types::DateTime::from(t.filetime());
        assert_eq!(decode_value(DType::Date, &Variant::from(ua)), Ok(Value::Str("2026-11-16T10:15:00.000Z".into())));
        assert_eq!(
            decode_value(DType::Date, &Variant::from("2026-11-16T11:15:00+01:00")),
            Ok(Value::Str("2026-11-16T10:15:00.000Z".into()))
        );
        assert!(decode_value(DType::Date, &Variant::from("tomorrow")).is_err());
        assert!(decode_value(DType::Date, &Variant::from(5i32)).unwrap_err().contains("not a DateTime"));
        assert!(decode_value(DType::Bcd16, &Variant::from(0x1234u16)).is_err(), "never a silently wrong number");
        assert!(no_opcua_form(DType::Bcd32).is_some() && no_opcua_form(DType::Date).is_none());
    }

    #[test]
    fn an_array_tag_reads_an_array_of_its_shape() {
        use opcua::types::{Array, ByteString, VariantScalarTypeId};
        let ints = |v: &[i64]| Value::List(v.iter().map(|i| Value::Int(*i)).collect());
        let int16s = |v: &[i16]| {
            Variant::from(
                Array::new(VariantScalarTypeId::Int16, v.iter().map(|x| Variant::from(*x)).collect::<Vec<_>>())
                    .unwrap(),
            )
        };
        let six = int16s(&[1, -2, 3, 4, 5, 6]);
        assert_eq!(decode_array(DType::Int16, &[6], &six), Ok(ints(&[1, -2, 3, 4, 5, 6])));
        assert_eq!(
            decode_array(DType::Float64, &[6], &six),
            Ok(Value::List([1.0, -2.0, 3.0, 4.0, 5.0, 6.0].map(Value::Float).to_vec())),
            "each element is read as the tag's dtype, like a single value"
        );
        // the shape is the node's: a flat array is not rows, more or fewer elements are not the tag's array
        for dims in [&[5][..], &[7], &[2, 3]] {
            let why = decode_array(DType::Int16, dims, &six).unwrap_err();
            assert!(why.contains("the node holds an array [6]"), "{dims:?}: {why}");
        }
        let grid = Variant::from(
            Array::new_multi(
                VariantScalarTypeId::Double,
                [1.5f64, 2.5, 3.5, -1.0, 0.0, 8.25].map(Variant::from).to_vec(),
                vec![2, 3],
            )
            .unwrap(),
        );
        let row = |v: &[f64]| Value::List(v.iter().map(|f| Value::Float(*f)).collect());
        assert_eq!(
            decode_array(DType::Float64, &[2, 3], &grid),
            Ok(Value::List(vec![row(&[1.5, 2.5, 3.5]), row(&[-1.0, 0.0, 8.25])]))
        );
        assert!(decode_array(DType::Float64, &[6], &grid).unwrap_err().contains("an array [2][3]"));
        assert!(decode_array(DType::Float64, &[3, 2], &grid).unwrap_err().contains("an array [2][3]"));
        // one element that does not fit the dtype fails the tag and says which
        let why = decode_array(DType::Uint16, &[6], &six).unwrap_err();
        assert_eq!(why, "element 1: -2 does not fit uint16");
        // a ByteString is the array of its bytes
        let bytes = Variant::from(ByteString::from(vec![0u8, 127, 255]));
        assert_eq!(decode_array(DType::Uint8, &[3], &bytes), Ok(ints(&[0, 127, 255])));
        assert!(decode_array(DType::Int8, &[3], &bytes).unwrap_err().contains("element 2: 255 does not fit int8"));
        // a single value is not an array, an array is not a single value
        assert!(decode_array(DType::Int16, &[1], &Variant::from(5i16)).unwrap_err().contains("a single value"));
        assert!(decode_array(DType::Int16, &[1], &Variant::Empty).is_err());
        assert!(decode_value(DType::Int16, &six).unwrap_err().contains("an array"));

        // through the one door both paths use: the shape decides how the value is read
        let dv = DataValue::new_now(six.clone());
        let array = Reading { dtype: DType::Int16, dims: Some(vec![6]) };
        assert_eq!(data_value_to_tag(&dv, &array).value, Some(ints(&[1, -2, 3, 4, 5, 6])));
        let single = data_value_to_tag(&dv, &Reading::from(DType::Int16));
        assert_eq!((single.quality, single.value), (Quality::BadDecode, None));
        let wrong = data_value_to_tag(&dv, &Reading { dtype: DType::Int16, dims: Some(vec![4]) });
        assert_eq!((wrong.quality, wrong.value), (Quality::BadDecode, None));
        // an array of dates
        let t = Timestamp::utc(2026, 11, 16, 10, 15, 0).unwrap();
        let stamps = Variant::from(
            Array::new(
                VariantScalarTypeId::DateTime,
                vec![
                    Variant::from(opcua::types::DateTime::from(t.filetime())),
                    Variant::from(opcua::types::DateTime::from(t.filetime())),
                ],
            )
            .unwrap(),
        );
        assert_eq!(
            decode_array(DType::Date, &[2], &stamps),
            Ok(Value::List(vec![Value::Str("2026-11-16T10:15:00.000Z".into()); 2]))
        );
    }

    #[test]
    fn decoding_follows_the_dtype() {
        assert_eq!(decode_value(DType::Float64, &Variant::from(3i32)), Ok(Value::Float(3.0)));
        assert_eq!(decode_value(DType::Int16, &Variant::from(2.6f64)), Ok(Value::Int(3)));
        assert_eq!(decode_value(DType::Bool, &Variant::from(2u8)), Ok(Value::Bool(true)));
        assert_eq!(decode_value(DType::Uint16, &Variant::from(-1i32)), Err("-1 does not fit uint16".into()));
        assert_eq!(decode_value(DType::String, &Variant::from("x")), Ok(Value::Str("x".into())));
        assert_eq!(decode_value(DType::String, &Variant::from(true)), Ok(Value::Str("True".into())));
        assert!(decode_value(DType::Int32, &Variant::from("x")).is_err());
        assert!(decode_value(DType::Float64, &Variant::Empty).is_err());
        assert_eq!(decode_value(DType::Uint64, &Variant::from(u64::MAX)), Ok(Value::UInt(u64::MAX)));
    }
}
