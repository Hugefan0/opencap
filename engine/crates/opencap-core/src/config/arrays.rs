//! Array tags (D-471): "this tag is N, or R by C, elements of its dtype" as part of the tag model.
//!
//! A tag says it with `array: [n]` or `array: [rows, cols]`. The word-based drivers (Modbus, S7, MELSEC, FINS) have
//! always taken the same thing as a suffix of the address (`400001[4]`, `DB1,INT0[2][3]`); that keeps working and means
//! exactly the same, so a project written before the field existed is an array project without an edit. [`tag_dims`] is
//! the one place that answers "is this tag an array, and of what shape" for everything that is not a driver: `check`,
//! the API, the OPC UA server (ValueRank and ArrayDimensions), Sparkplug, the data logger, alarms and derived tags.
//!
//! An array value is a [`crate::value::Value::List`]: the elements for one dimension, a list of rows for two.

use std::borrow::Cow;

use super::models::Tag;

/// The drivers whose address grammar ends in `[n]` or `[rows][cols]` for an array.
pub const SUFFIX_DRIVERS: [&str; 5] = ["modbus_tcp", "modbus_rtu", "s7", "melsec_mc", "omron_fins"];

/// The drivers that read an array from the tag's `array` field alone: their addresses have no array suffix.
pub const FIELD_DRIVERS: [&str; 7] = ["simulator", "ab_logix", "ads", "opcua_client", "ab_pccc", "ab_df1", "bacnet_ip"];

/// The most elements an `array` field may declare. An address suffix is not capped here: the driver's own limits
/// apply to it, as they always have.
pub const MAX_ELEMENTS: u64 = 10_000;

/// Whether `driver` reads array tags at all.
pub fn driver_reads_arrays(driver: &str) -> bool {
    SUFFIX_DRIVERS.contains(&driver) || FIELD_DRIVERS.contains(&driver)
}

/// The dimensions an address of a suffix driver ends in, `None` when it has none or the driver has no such suffix.
pub fn address_dims(driver: &str, address: &str) -> Option<Vec<u32>> {
    if !SUFFIX_DRIVERS.contains(&driver) {
        return None;
    }
    let mut rest = address.trim_end();
    let mut dims = Vec::new();
    while let Some(head) = rest.strip_suffix(']') {
        let open = head.rfind('[')?;
        let n: u32 = head[open + 1..].trim().parse().ok()?;
        dims.push(n);
        rest = head[..open].trim_end();
    }
    dims.reverse();
    (!dims.is_empty()).then_some(dims)
}

fn dims_text(dims: &[u32]) -> String {
    dims.iter().map(|d| format!("[{d}]")).collect()
}

/// Why a driver that reads single values only has no array tag, and what to do instead (D-507). It follows
/// "reads single values only: " in the refusal, so it has no capital letter and no full stop.
pub fn single_value_advice(driver: &str) -> &'static str {
    match driver {
        "dnp3" => {
            "a DNP3 point is read by its own index and the protocol has no array of points; make one tag per point \
             (AI:0, AI:1, ...), or put the tags in a tag group"
        }
        "enip" => {
            "an EtherNet/IP tag is one value at a byte offset of an assembly or an attribute; make one tag per value \
             (asm:100+0, asm:100+2, ...)"
        }
        "iec104" => {
            "an IEC 60870-5-104 point is one information object with its own address; make one tag per \
             information object address"
        }
        "snmp" => {
            "an SNMP value is one OID, and a table is columns of different types; make one tag per OID (a table \
             cell is the column OID plus the row index)"
        }
        _ => "make one tag per value",
    }
}

/// The shape of a tag of a device of `driver`: `None` for a single value, one or two dimensions for an array. `Err`
/// is a configuration error a person can act on; the text has no tag name (the caller knows where it is).
pub fn tag_dims(driver: &str, tag: &Tag) -> Result<Option<Vec<u32>>, String> {
    let suffix = address_dims(driver, &tag.address);
    let Some(field) = &tag.array else { return Ok(suffix) };
    if !driver_reads_arrays(driver) {
        return Err(format!(
            "array {field:?}: the {driver} driver reads single values only: {} (drivers that read arrays: {}, {})",
            single_value_advice(driver),
            SUFFIX_DRIVERS.join(", "),
            FIELD_DRIVERS.join(", ")
        ));
    }
    if field.is_empty() || field.len() > 2 {
        return Err(format!("array {field:?}: one dimension [n] or two [rows, cols]"));
    }
    if field.contains(&0) {
        return Err(format!("array {field:?}: a dimension is at least 1"));
    }
    let total = field.iter().fold(1u64, |a, d| a.saturating_mul(u64::from(*d)));
    if total > MAX_ELEMENTS {
        return Err(format!("array {field:?}: {total} elements, at most {MAX_ELEMENTS}"));
    }
    match suffix {
        Some(s) if &s != field => Err(format!(
            "array {field:?} and the address {:?} disagree: the address says {}; leave one of them out or make them the same",
            tag.address,
            dims_text(&s)
        )),
        _ => Ok(Some(field.clone())),
    }
}

/// The address a suffix driver plans: the tag's own, with the `array` field's dimensions appended when the address
/// does not carry them. For every other driver, and for a tag without the field, the address as it is.
pub fn planned_address<'a>(driver: &str, tag: &'a Tag) -> Cow<'a, str> {
    match &tag.array {
        Some(field) if SUFFIX_DRIVERS.contains(&driver) && address_dims(driver, &tag.address).is_none() => {
            Cow::Owned(format!("{}{}", tag.address.trim_end(), dims_text(field)))
        }
        _ => Cow::Borrowed(&tag.address),
    }
}

/// `tag` as the suffix driver's planner should see it (see [`planned_address`]).
pub fn planned_tag<'a>(driver: &str, tag: &'a Tag) -> Cow<'a, Tag> {
    match planned_address(driver, tag) {
        Cow::Borrowed(_) => Cow::Borrowed(tag),
        Cow::Owned(address) => Cow::Owned(Tag { address, ..tag.clone() }),
    }
}

/// How many values an array of `dims` holds.
pub fn element_count(dims: &[u32]) -> u64 {
    dims.iter().fold(1u64, |a, d| a.saturating_mul(u64::from(*d)))
}

/// The enabled array tags of a device and the values they hold together: what `check` and the plan report say.
pub fn device_arrays(driver: &str, tags: &[Tag]) -> (usize, u64) {
    let shapes = tags.iter().filter(|t| t.enabled).filter_map(|t| tag_dims(driver, t).ok().flatten());
    shapes.fold((0, 0), |(n, values), dims| (n + 1, values + element_count(&dims)))
}

/// What a consumer that takes one value per tag (an alarm, a derived tag's input) says about an array tag.
pub fn single_value_refusal(path: &str, dims: &[u32]) -> String {
    format!("{path} is an array {}: this needs a tag with a single value", dims_text(dims))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DType;

    fn tag(address: &str, array: Option<&[u32]>) -> Tag {
        Tag { array: array.map(<[u32]>::to_vec), ..Tag::new("T", address, DType::Int16) }
    }

    #[test]
    fn an_address_suffix_is_an_array_only_for_the_drivers_that_have_one() {
        assert_eq!(address_dims("modbus_tcp", "400001[4]"), Some(vec![4]));
        assert_eq!(address_dims("s7", "DB1,INT0[2][3]"), Some(vec![2, 3]));
        assert_eq!(address_dims("omron_fins", "D0 [ 2 ] [ 2 ]"), Some(vec![2, 2]));
        assert_eq!(address_dims("melsec_mc", "D100"), None);
        // a Logix index is an element, an OPC UA node id may end in a bracket: neither is an array
        assert_eq!(address_dims("ab_logix", "Recipe[3]"), None);
        assert_eq!(address_dims("opcua_client", "ns=2;s=Line[4]"), None);
        assert_eq!(address_dims("modbus_tcp", "400001[x]"), None, "the driver's parser reports it");
    }

    #[test]
    fn the_field_and_the_suffix_mean_the_same_and_must_agree() {
        assert_eq!(tag_dims("modbus_tcp", &tag("400001", None)), Ok(None));
        assert_eq!(tag_dims("modbus_tcp", &tag("400001[4]", None)), Ok(Some(vec![4])));
        assert_eq!(tag_dims("modbus_tcp", &tag("400001", Some(&[4]))), Ok(Some(vec![4])));
        assert_eq!(tag_dims("modbus_tcp", &tag("400001[2][3]", Some(&[2, 3]))), Ok(Some(vec![2, 3])));
        let e = tag_dims("modbus_tcp", &tag("400001[4]", Some(&[5]))).unwrap_err();
        assert!(e.contains("disagree") && e.contains("[4]"), "{e}");
        assert_eq!(tag_dims("simulator", &tag("CONST(1)", Some(&[10]))), Ok(Some(vec![10])));
        assert_eq!(tag_dims("ab_logix", &tag("Recipe[3]", None)), Ok(None), "element 3, a single value");
    }

    #[test]
    fn a_bad_field_is_refused_with_what_to_write() {
        for (driver, dims, why) in [
            ("snmp", &[4][..], "reads single values only"),
            ("modbus_tcp", &[][..], "one dimension"),
            ("modbus_tcp", &[2, 2, 2][..], "one dimension"),
            ("modbus_tcp", &[0][..], "at least 1"),
            ("simulator", &[200, 200][..], "at most 10000"),
        ] {
            let e = tag_dims(driver, &tag("X", Some(dims))).unwrap_err();
            assert!(e.contains(why), "{driver} {dims:?}: {e}");
        }
    }

    #[test]
    fn the_planner_of_a_suffix_driver_gets_the_dimensions_in_the_address() {
        assert_eq!(planned_address("modbus_tcp", &tag("400001", Some(&[4]))), "400001[4]");
        assert_eq!(planned_address("s7", &tag("DB1,INT0", Some(&[2, 3]))), "DB1,INT0[2][3]");
        assert_eq!(planned_address("modbus_tcp", &tag("400001[4]", Some(&[4]))), "400001[4]");
        assert_eq!(planned_address("ab_logix", &tag("Recipe", Some(&[4]))), "Recipe");
        assert_eq!(planned_address("modbus_tcp", &tag("400001", None)), "400001");
        assert_eq!(planned_tag("modbus_tcp", &tag("400001", Some(&[4]))).address, "400001[4]");
        assert_eq!(element_count(&[2, 3]), 6);
    }

    #[test]
    fn a_device_counts_its_enabled_array_tags_and_their_values() {
        let mut off = tag("400030[9]", None);
        off.enabled = false;
        let tags = [tag("400001[4]", None), tag("400010", Some(&[2, 3])), tag("400020", None), off];
        assert_eq!(device_arrays("modbus_tcp", &tags), (2, 10));
        assert_eq!(device_arrays("snmp", &tags), (0, 0), "a bracket in another driver's address is not a shape");
    }
}
