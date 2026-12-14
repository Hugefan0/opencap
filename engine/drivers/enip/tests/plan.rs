//! The planner, written before the planner (D-519): tags of one object are one request, a request reads the whole object,
//! and a tag that cannot be read is refused with a reason when it is planned (it never goes on the wire).

use opencap_core::config::{DType, Device, Tag};
use opencap_driver_enip::{plan_tags, EnipBlock, EnipParams, Work};

fn params() -> EnipParams {
    EnipParams::from_device(&Device::new("S/D", "S", "D", "enip", "192.0.2.5", 44818, vec![])).unwrap()
}

fn tag(name: &str, address: &str, dtype: DType) -> Tag {
    Tag::new(name, address, dtype)
}

fn works(tags: &[Tag]) -> (Vec<Work>, std::collections::BTreeMap<String, String>) {
    let plan = plan_tags(&params(), tags);
    let works = plan.blocks.iter().map(|b| b.as_any().downcast_ref::<EnipBlock>().unwrap().work.clone()).collect();
    (works, plan.invalid)
}

#[test]
fn tags_of_one_assembly_share_one_request() {
    let tags = [
        tag("A", "asm:100+0", DType::Uint16),
        tag("B", "asm:100+2", DType::Float32),
        tag("C", "asm:100+6.3", DType::Bool),
        tag("D", "asm:101", DType::Uint8),
    ];
    let plan = plan_tags(&params(), &tags);
    assert!(plan.invalid.is_empty(), "{:?}", plan.invalid);
    assert_eq!(plan.blocks.len(), 2);
    assert_eq!(plan.wire_requests(), 2);
    let first = &plan.blocks[0];
    assert_eq!(first.tags(), ["A", "B", "C"]);
    assert!(
        first.describe().contains("Get_Attribute_Single") && first.describe().contains("0x04/100/3"),
        "{}",
        first.describe()
    );
    assert!(first.describe().contains("3 tags") && first.describe().contains("7 bytes"), "{}", first.describe());
}

#[test]
fn the_assembly_form_and_the_attribute_form_of_one_object_are_one_request() {
    let tags = [tag("A", "asm:100", DType::Uint16), tag("B", "attr:0x04/100/3+2", DType::Uint16)];
    let (works, invalid) = works(&tags);
    assert!(invalid.is_empty());
    assert_eq!(works.len(), 1);
}

#[test]
fn get_attributes_all_and_get_attribute_single_are_different_requests() {
    let tags = [tag("Vendor", "attr:1/1/1", DType::Uint16), tag("Serial", "all:1/1+10", DType::Uint32)];
    let (works, invalid) = works(&tags);
    assert!(invalid.is_empty());
    assert_eq!(works.len(), 2);
    let text: Vec<String> = works.iter().map(Work::describe).collect();
    assert!(text.iter().any(|t| t.contains("Get_Attributes_All")), "{text:?}");
    assert!(text.iter().any(|t| t.contains("Get_Attribute_Single")), "{text:?}");
}

#[test]
fn blocks_come_out_in_object_order() {
    let tags =
        [tag("Z", "asm:200", DType::Uint8), tag("A", "asm:100", DType::Uint8), tag("M", "attr:1/1/7", DType::Uint8)];
    let plan = plan_tags(&params(), &tags);
    let names: Vec<&str> = plan.blocks.iter().map(|b| b.tags()[0].as_str()).collect();
    // class 1 before class 4, then by instance
    assert_eq!(names, ["M", "A", "Z"]);
}

#[test]
fn every_dtype_has_a_width_and_a_bit_needs_a_bool() {
    let ok = [
        ("a", "asm:100", DType::Bool),
        ("b", "asm:100+1", DType::Int8),
        ("c", "asm:100+2", DType::Uint16),
        ("d", "asm:100+4", DType::Int32),
        ("e", "asm:100+8", DType::Uint64),
        ("f", "asm:100+16", DType::Float64),
        ("g", "attr:1/1/7", DType::String),
        ("h", "asm:100+3.2", DType::Bool),
    ];
    let tags: Vec<Tag> = ok.iter().map(|(n, a, d)| tag(n, a, *d)).collect();
    let (works, invalid) = works(&tags);
    assert!(invalid.is_empty(), "{invalid:?}");
    assert_eq!(works.len(), 2);
}

#[test]
fn what_cannot_be_read_is_refused_with_a_reason() {
    let tags = [
        tag("Write", "write:asm:100", DType::Uint16),
        tag("Junk", "MAIN.x", DType::Uint16),
        tag("BitOfInt", "asm:100+0.2", DType::Uint16),
        tag("BadStr", "asm:100:short", DType::Uint16),
        tag("Bcd", "asm:100", DType::Bcd16),
        tag("Date", "asm:100", DType::Date),
        tag("FloatBit", "asm:100.1", DType::Float32),
        tag("Good", "asm:100", DType::Uint16),
    ];
    let (works, invalid) = works(&tags);
    assert_eq!(works.len(), 1);
    for name in ["Write", "Junk", "BitOfInt", "BadStr", "Bcd", "Date", "FloatBit"] {
        let why = invalid.get(name).unwrap_or_else(|| panic!("{name} should be refused: {invalid:?}"));
        assert!(why.len() > 20, "{name}: {why}");
    }
    assert!(!invalid.contains_key("Good"));
    assert!(invalid["Write"].contains("read-only") || invalid["Write"].contains("read only"), "{}", invalid["Write"]);
    assert!(invalid["Bcd"].contains("uint16"), "a refusal says what to use instead: {}", invalid["Bcd"]);
}

#[test]
fn a_disabled_tag_is_not_planned() {
    let mut t = tag("Off", "asm:100", DType::Uint16);
    t.enabled = false;
    let (works, invalid) = works(&[t]);
    assert!(works.is_empty() && invalid.is_empty());
}

#[test]
fn an_array_tag_is_refused_one_tag_per_value() {
    let mut t = tag("Arr", "asm:100", DType::Uint16);
    t.array = Some(vec![4]);
    let (works, invalid) = works(&[t]);
    assert!(works.is_empty());
    assert!(invalid["Arr"].contains("one tag per value"), "{invalid:?}");
}

#[test]
fn a_tag_that_reaches_past_the_most_the_device_may_send_is_refused() {
    let tags = [tag("Far", "asm:100+5000", DType::Uint16)];
    let (works, invalid) = works(&tags);
    assert!(works.is_empty());
    assert!(invalid["Far"].contains("max_reply_bytes"), "{invalid:?}");
}
