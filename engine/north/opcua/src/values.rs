//! Tag values as OPC UA variants and status codes.

use chrono::{DateTime as ChronoDateTime, Utc};
use opcua::types::{Array, DataTypeId, DataValue, DateTime, StatusCode, Variant, VariantTypeId};

use opentag_core::config::{DType, Tag};
use opentag_core::value::{Quality, TagValue, Value};

/// OPC UA built-in type of a tag's variable. A scaled value is a Double, or what `scale.dtype` says (D-780).
pub fn data_type_id(tag: &Tag) -> DataTypeId {
    let dtype = match &tag.scale {
        Some(scale) => match scale.dtype {
            Some(d) => d,
            None => return DataTypeId::Double,
        },
        None => tag.dtype,
    };
    match dtype {
        DType::Bool => DataTypeId::Boolean,
        DType::Int16 => DataTypeId::Int16,
        DType::Uint16 => DataTypeId::UInt16,
        DType::Int32 => DataTypeId::Int32,
        DType::Uint32 => DataTypeId::UInt32,
        DType::Int64 => DataTypeId::Int64,
        DType::Uint64 => DataTypeId::UInt64,
        DType::Float32 => DataTypeId::Float,
        DType::Float64 => DataTypeId::Double,
        DType::String => DataTypeId::String,
        // D-470: the 8-bit integers have their own built-in types; a BCD tag's value is the decoded number, so it is
        // the unsigned integer of its width; a date is a DateTime
        DType::Int8 => DataTypeId::SByte,
        DType::Uint8 => DataTypeId::Byte,
        DType::Bcd16 => DataTypeId::UInt16,
        DType::Bcd32 => DataTypeId::UInt32,
        DType::Date => DataTypeId::DateTime,
    }
}

/// The default (never read) value of a variable of this type.
pub fn default_variant(t: DataTypeId) -> Variant {
    match t {
        DataTypeId::Boolean => Variant::from(false),
        DataTypeId::SByte => Variant::from(0i8),
        DataTypeId::Byte => Variant::from(0u8),
        DataTypeId::DateTime => Variant::from(DateTime::null()),
        DataTypeId::Int16 => Variant::from(0i16),
        DataTypeId::UInt16 => Variant::from(0u16),
        DataTypeId::Int32 => Variant::from(0i32),
        DataTypeId::UInt32 => Variant::from(0u32),
        DataTypeId::Int64 => Variant::from(0i64),
        DataTypeId::UInt64 => Variant::from(0u64),
        DataTypeId::Float => Variant::from(0f32),
        DataTypeId::Double => Variant::from(0f64),
        _ => Variant::from(String::new()),
    }
}

fn as_f64(v: &Value) -> Result<f64, String> {
    match v {
        Value::Bool(b) => Ok(f64::from(u8::from(*b))),
        Value::Int(i) => Ok(*i as f64),
        Value::UInt(u) => Ok(*u as f64),
        Value::Float(f) => Ok(*f),
        Value::Str(_) => Err("str as a number".into()),
        Value::List(_) => Err("list as a number".into()),
    }
}

fn as_i128(v: &Value, to: &str) -> Result<i128, String> {
    match v {
        Value::Bool(b) => Ok(i128::from(*b)),
        Value::Int(i) => Ok(i128::from(*i)),
        Value::UInt(u) => Ok(i128::from(*u)),
        Value::Float(f) if f.is_finite() => Ok(f.round() as i128),
        Value::Float(f) => Err(format!("{f} as {to}")),
        Value::Str(_) => Err("str as an integer".into()),
        Value::List(_) => Err("list as an integer".into()),
    }
}

/// A store value as a Variant of type `t`. `Err` when it does not fit (the variable is then
/// sent as bad_decode).
pub fn coerce(t: DataTypeId, v: &Value) -> Result<Variant, String> {
    macro_rules! int {
        ($ty:ty, $name:expr) => {{
            let n = as_i128(v, $name)?;
            <$ty>::try_from(n).map(Variant::from).map_err(|_| format!("{n} out of range for {}", $name))
        }};
    }
    match t {
        DataTypeId::Boolean => match v {
            Value::Str(_) | Value::List(_) => Err("not a boolean".into()),
            Value::Float(f) => Ok(Variant::from(*f != 0.0)),
            other => Ok(Variant::from(as_i128(other, "Boolean")? != 0)),
        },
        DataTypeId::Float => Ok(Variant::from(as_f64(v)? as f32)),
        DataTypeId::Double => Ok(Variant::from(as_f64(v)?)),
        DataTypeId::String => Ok(Variant::from(match v {
            Value::Str(s) => s.clone(),
            other => format!("{other:?}"),
        })),
        DataTypeId::SByte => int!(i8, "SByte"),
        DataTypeId::Byte => int!(u8, "Byte"),
        // a date tag's value is ISO 8601 text (D-470)
        DataTypeId::DateTime => match v {
            Value::Str(s) => opentag_core::dtypes::parse_date(s)
                .map(|t| Variant::from(DateTime::from(t)))
                .ok_or_else(|| "not an ISO 8601 date and time".to_string()),
            _ => Err("not a date".into()),
        },
        DataTypeId::Int16 => int!(i16, "Int16"),
        DataTypeId::UInt16 => int!(u16, "UInt16"),
        DataTypeId::Int32 => int!(i32, "Int32"),
        DataTypeId::UInt32 => int!(u32, "UInt32"),
        DataTypeId::Int64 => int!(i64, "Int64"),
        DataTypeId::UInt64 => int!(u64, "UInt64"),
        other => Err(format!("unsupported variable type {other:?}")),
    }
}

/// An array tag's value as an array Variant of element type `t` (D-471): `dims` is `[n]` or `[rows, cols]`, the store
/// value a list of `n` elements or of `rows` lists of `cols`. Two dimensions are sent as OPC UA sends them, row by
/// row with the dimensions beside the values. `Err` when the value is not that shape or an element does not fit.
pub fn coerce_array(t: DataTypeId, dims: &[u32], v: &Value) -> Result<Variant, String> {
    let Value::List(items) = v else { return Err("a single value where an array is declared".into()) };
    let shape = |n: usize, want: u32| {
        if n == want as usize {
            Ok(())
        } else {
            Err(format!("{n} elements where {want} are declared"))
        }
    };
    let mut flat = Vec::new();
    match dims {
        [n] => {
            shape(items.len(), *n)?;
            for e in items {
                flat.push(coerce(t, e)?);
            }
        }
        [rows, cols] => {
            shape(items.len(), *rows)?;
            for row in items {
                let Value::List(row) = row else { return Err("a row of a two-dimensional array is not a list".into()) };
                shape(row.len(), *cols)?;
                for e in row {
                    flat.push(coerce(t, e)?);
                }
            }
        }
        _ => return Err(format!("unsupported array shape {dims:?}")),
    }
    array_variant(t, dims, flat)
}

fn array_variant(t: DataTypeId, dims: &[u32], flat: Vec<Variant>) -> Result<Variant, String> {
    let VariantTypeId::Scalar(element) = default_variant(t).type_id() else {
        return Err(format!("unsupported element type {t:?}"));
    };
    let array = if dims.len() > 1 { Array::new_multi(element, flat, dims.to_vec()) } else { Array::new(element, flat) };
    array.map(|a| Variant::Array(Box::new(a))).map_err(|e| e.to_string())
}

/// The never-read value of an array variable: the declared shape, every element the type's default.
pub fn default_array(t: DataTypeId, dims: &[u32]) -> Variant {
    let n = usize::try_from(opentag_core::config::arrays::element_count(dims)).unwrap_or(0);
    array_variant(t, dims, vec![default_variant(t); n]).unwrap_or_else(|_| default_variant(t))
}

/// StatusCode of a store entry (ADR-0006, `tests/conformance/quality/map.json`). The store keeps the
/// last value on every non-good quality, so a tag without a value was never read good.
pub fn status_code(tv: &TagValue) -> StatusCode {
    match (tv.quality, tv.value.is_some()) {
        (Quality::Good, _) => StatusCode::Good,
        (Quality::BadComm, _) => StatusCode::BadCommunicationError,
        (Quality::BadConfig, _) => StatusCode::BadConfigurationError,
        (Quality::BadDecode, _) => StatusCode::BadDataEncodingInvalid,
        (Quality::Stale, true) => StatusCode::UncertainLastUsableValue,
        (Quality::Stale, false) => StatusCode::BadWaitingForInitialData,
    }
}

fn to_opc_time(ts: Option<ChronoDateTime<Utc>>) -> Option<DateTime> {
    ts.map(DateTime::from)
}

/// The DataValue for a store entry of a variable of shape `dims` (`None` is a single value, `Some` an array tag, D-471): the
/// value, or the type's default when it does not fit or there is none, the mapped status and the source timestamp.
pub fn shaped_value(t: DataTypeId, dims: Option<&[u32]>, tv: &TagValue) -> DataValue {
    let mut status = status_code(tv);
    let default = || dims.map_or_else(|| default_variant(t), |d| default_array(t, d));
    let value = match &tv.value {
        None => default(),
        Some(v) => match dims.map_or_else(|| coerce(t, v), |d| coerce_array(t, d, v)) {
            Ok(variant) => variant,
            Err(_) => {
                status = StatusCode::BadDataEncodingInvalid;
                default()
            }
        },
    };
    DataValue {
        value: Some(value),
        status: Some(status),
        source_timestamp: to_opc_time(tv.source_ts),
        source_picoseconds: None,
        server_timestamp: to_opc_time(tv.server_ts),
        server_picoseconds: None,
    }
}

/// UNECE Recommendation 20 code of a unit the way a tag's `units` is usually written, as OPC UA's `EUInformation.UnitId`
/// (the code's characters as one big-endian number, OPC 10000-8 Annex): `%` is `P1`, `degC` is `CEL`. A unit that is
/// not in the table is `-1` ("no code"); the display name still carries what was configured.
pub fn unece_unit_id(unit: &str) -> i32 {
    let code = match unit.trim() {
        "%" => "P1",
        "°C" | "degC" | "C" => "CEL",
        "°F" | "degF" | "F" => "FAH",
        "K" => "KEL",
        "bar" => "BAR",
        "mbar" => "MBR",
        "Pa" => "PAL",
        "kPa" => "KPA",
        "MPa" => "MPA",
        "psi" => "PS",
        "m" => "MTR",
        "mm" => "MMT",
        "cm" => "CMT",
        "km" => "KMT",
        "m3" | "m³" => "MTQ",
        "l" | "L" => "LTR",
        "m3/h" | "m³/h" => "MQH",
        "m3/s" | "m³/s" => "MQS",
        "m/s" => "MTS",
        "km/h" => "KMH",
        "kg" => "KGM",
        "g" => "GRM",
        "t" => "TNE",
        "A" => "AMP",
        "mA" => "4K",
        "V" => "VLT",
        "kV" => "KVT",
        "W" => "WTT",
        "kW" => "KWT",
        "MW" => "MAW",
        "kWh" => "KWH",
        "MWh" => "MWH",
        "Hz" => "HTZ",
        "kHz" => "KHZ",
        "rpm" => "RPM",
        "s" => "SEC",
        "min" => "MIN",
        "h" => "HUR",
        "ohm" | "Ω" => "OHM",
        _ => return -1,
    };
    code.bytes().fold(0i32, |n, b| (n << 8) | i32::from(b))
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn the_dtypes_of_d470_have_their_own_data_types() {
        let id = |d: DType| data_type_id(&Tag::new("T", "x", d));
        assert_eq!(id(DType::Int8), DataTypeId::SByte);
        assert_eq!(id(DType::Uint8), DataTypeId::Byte);
        assert_eq!(id(DType::Bcd16), DataTypeId::UInt16);
        assert_eq!(id(DType::Bcd32), DataTypeId::UInt32);
        assert_eq!(id(DType::Date), DataTypeId::DateTime);
        assert_eq!(coerce(DataTypeId::SByte, &Value::Int(-128)), Ok(Variant::from(-128i8)));
        assert_eq!(coerce(DataTypeId::Byte, &Value::Int(255)), Ok(Variant::from(255u8)));
        assert!(
            coerce(DataTypeId::SByte, &Value::Int(128)).is_err() && coerce(DataTypeId::Byte, &Value::Int(-1)).is_err()
        );
        let Ok(Variant::DateTime(t)) = coerce(DataTypeId::DateTime, &Value::Str("2026-11-16T10:15:00.250Z".into()))
        else {
            panic!("a date is a DateTime")
        };
        assert_eq!(t.as_chrono().to_rfc3339(), "2026-11-16T10:15:00.250+00:00");
        assert!(coerce(DataTypeId::DateTime, &Value::Str("soon".into())).is_err());
        assert!(coerce(DataTypeId::DateTime, &Value::Int(5)).is_err());
        assert_eq!(default_variant(DataTypeId::DateTime), Variant::from(DateTime::null()));
    }

    #[test]
    fn an_array_tag_is_an_array_variant_of_its_shape() {
        let list = |v: &[i64]| Value::List(v.iter().map(|i| Value::Int(*i)).collect());
        let Ok(Variant::Array(a)) = coerce_array(DataTypeId::Int16, &[3], &list(&[1, -2, 3])) else {
            panic!("one dimension")
        };
        assert_eq!(a.values, vec![Variant::from(1i16), Variant::from(-2i16), Variant::from(3i16)]);
        assert_eq!(a.dimensions, None, "one dimension needs none on the wire");
        let rows = Value::List(vec![list(&[1, 2, 3]), list(&[4, 5, 6])]);
        let Ok(Variant::Array(a)) = coerce_array(DataTypeId::Double, &[2, 3], &rows) else { panic!("two dimensions") };
        assert_eq!(a.values, (1..=6).map(|i| Variant::from(f64::from(i))).collect::<Vec<_>>(), "row by row");
        assert_eq!(a.dimensions, Some(vec![2, 3]));
        // the wrong shape, a single value, or an element that does not fit is an error, never a shorter array
        for (dims, v) in [
            (&[4][..], list(&[1, 2, 3])),
            (&[3][..], Value::Int(1)),
            (&[2, 2][..], rows.clone()),
            (&[2, 3][..], list(&[1, 2])),
            (&[3][..], list(&[1, 2, 70000])),
        ] {
            assert!(coerce_array(DataTypeId::Int16, dims, &v).is_err(), "{dims:?} {v:?}");
        }
        let Variant::Array(d) = default_array(DataTypeId::Float, &[2, 2]) else { panic!("an array") };
        assert_eq!((d.values.len(), d.dimensions.clone()), (4, Some(vec![2, 2])));
        // a value that is not the declared shape is bad_decode with the default array, not a guess
        let tv = TagValue::good(list(&[1]), Utc::now());
        let dv = shaped_value(DataTypeId::Int16, Some(&[3]), &tv);
        assert_eq!(dv.status, Some(StatusCode::BadDataEncodingInvalid));
        assert_eq!(dv.value, Some(default_array(DataTypeId::Int16, &[3])));
    }

    #[test]
    fn units_map_to_their_unece_code() {
        assert_eq!(unece_unit_id("%"), 0x5031); // "P1"
        assert_eq!(unece_unit_id("degC"), 0x0043_454C); // "CEL"
        assert_eq!(unece_unit_id("bar"), 0x0042_4152);
        assert_eq!(unece_unit_id("furlongs"), -1);
    }
}

#[cfg(test)]
mod scale_dtype_tests {
    use super::*;
    use opentag_core::config::Scale;

    #[test]
    fn a_scaled_variable_is_a_double_or_what_the_scale_names() {
        let mut tag = Tag::new("T", "400001", DType::Uint16);
        tag.scale = Some(Box::new(Scale::default()));
        assert_eq!(data_type_id(&tag), DataTypeId::Double);
        tag.scale = Some(Box::new(Scale { dtype: Some(DType::Int32), ..Scale::default() }));
        assert_eq!(data_type_id(&tag), DataTypeId::Int32);
        assert_eq!(coerce(data_type_id(&tag), &Value::Int(7)), Ok(Variant::from(7i32)));
    }
}
