//! The address parser, written before the parser (D-519). The grammar is in docs/drivers/enip/index.md:
//!
//! ```text
//! address := object [ "+" offset ] [ "." bit ] [ ":" text ]
//! object  := "asm:" instance            assembly data: class 0x04, attribute 3, Get_Attribute_Single
//!          | "attr:" class "/" instance "/" attribute      (or the bare "class/instance/attribute"), Get_Attribute_Single
//!          | "all:" class "/" instance                      Get_Attributes_All
//! ```

use opencap_driver_enip::address::{parse_enip_address, Reason, StringKind, Target};

fn ok(s: &str) -> opencap_driver_enip::address::EnipAddress {
    parse_enip_address(s).unwrap_or_else(|e| panic!("{s}: {e:?}"))
}

fn why(s: &str) -> Reason {
    parse_enip_address(s).expect_err(s).reason
}

#[test]
fn an_assembly_instance() {
    let a = ok("asm:100");
    assert_eq!(a.target, Target::Assembly { instance: 100 });
    assert_eq!((a.offset, a.bit, a.text_kind), (0, None, None));
    assert_eq!(a.text(), "asm:100");
    assert_eq!(ok("ASM:0x64").target, Target::Assembly { instance: 100 });
    assert_eq!(ok("assembly:100").text(), "asm:100");
}

#[test]
fn a_byte_offset_and_a_bit() {
    let a = ok("asm:101+4");
    assert_eq!((a.offset, a.bit), (4, None));
    assert_eq!(a.text(), "asm:101+4");
    let a = ok("asm:101+2.3");
    assert_eq!((a.offset, a.bit), (2, Some(3)));
    assert_eq!(a.text(), "asm:101+2.3");
    // no offset: the bit counts from the first byte
    let a = ok("asm:101.12");
    assert_eq!((a.offset, a.bit), (0, Some(12)));
    assert_eq!(ok("asm:101+0x10").offset, 16);
}

#[test]
fn a_generic_attribute() {
    let a = ok("attr:0x01/1/7");
    assert_eq!(a.target, Target::Attribute { class: 1, instance: 1, attribute: 7 });
    assert_eq!(a.text(), "attr:0x01/1/7");
    assert_eq!(ok("0x01/1/7").target, a.target, "the bare form is an attribute");
    assert_eq!(ok("ATTR:1/1/7").target, a.target);
    assert_eq!(ok("attr:0x29/1/10+2").offset, 2);
    // instance 0 is the class itself (its revision, its instance count)
    assert_eq!(ok("attr:0x04/0/1").target, Target::Attribute { class: 4, instance: 0, attribute: 1 });
}

#[test]
fn every_attribute_of_an_instance() {
    let a = ok("all:0x01/1");
    assert_eq!(a.target, Target::All { class: 1, instance: 1 });
    assert_eq!(a.text(), "all:0x01/1");
    assert_eq!(ok("all:1/1+14:short").text_kind, Some(StringKind::Short));
}

#[test]
fn a_string_form() {
    assert_eq!(ok("attr:1/1/7:short").text_kind, Some(StringKind::Short));
    assert_eq!(ok("attr:0x64/1/3:string").text_kind, Some(StringKind::String));
    assert_eq!(ok("asm:100+8:ascii").text_kind, Some(StringKind::Ascii));
    assert_eq!(ok("asm:100+8:ASCII").text(), "asm:100+8:ascii");
}

#[test]
fn spaces_around_the_address_and_its_parts_are_ignored() {
    assert_eq!(ok("  asm:100 + 4 ").text(), "asm:100+4");
    assert_eq!(ok(" attr: 1 / 1 / 7 ").text(), "attr:0x01/1/7");
}

#[test]
fn the_text_opencap_writes_reads_back_as_the_same_address() {
    for s in ["asm:100", "asm:100+4.7", "attr:0x64/3/5+8", "all:0x01/1+14:short", "asm:150+0:ascii", "0x300/1/2"] {
        let a = ok(s);
        assert_eq!(ok(&a.text()), a, "{s}");
    }
}

#[test]
fn a_write_is_refused_by_name_before_anything_else() {
    for s in [
        "write:asm:100",
        "WRITE:attr:1/1/7",
        "set:1/1/7",
        "w:asm:100",
        "svc:0x10/1/1/1",
        "service:0x0E/1/1/1",
        "reset:0x01/1",
    ] {
        assert_eq!(why(s), Reason::ReadOnly, "{s}");
    }
    let e = parse_enip_address("write:asm:100").unwrap_err();
    assert!(e.message.contains("read-only") || e.message.contains("read only"), "{}", e.message);
}

#[test]
fn what_is_not_an_address() {
    assert_eq!(why(""), Reason::Empty);
    assert_eq!(why("   "), Reason::Empty);
    assert_eq!(why("MAIN.nCounter"), Reason::Form);
    assert_eq!(why("asm:"), Reason::Number);
    assert_eq!(why("asm:abc"), Reason::Number);
    assert_eq!(why("asm:-1"), Reason::Number);
    assert_eq!(why("asm:100+"), Reason::Number);
    assert_eq!(why("asm:100.x"), Reason::Number);
    assert_eq!(why("attr:1/1"), Reason::Form, "an attribute needs class, instance and attribute");
    assert_eq!(why("attr:1/1/7/2"), Reason::Form);
    assert_eq!(why("all:1/1/7"), Reason::Form, "Get_Attributes_All has no attribute number");
    assert_eq!(why("asm:100:float"), Reason::Form, "unknown text form");
    assert_eq!(why("asm:100+4+4"), Reason::Form);
    assert_eq!(why("asm:100.3+4"), Reason::Form, "the offset comes before the bit");
}

#[test]
fn numbers_out_of_range() {
    assert_eq!(why("attr:0/1/1"), Reason::Range, "class 0 does not exist");
    assert_eq!(why("attr:0x10000/1/1"), Reason::Range, "a class is 16 bits");
    assert_eq!(why("attr:1/1/0"), Reason::Range, "attribute 0 is reserved");
    assert_eq!(why("attr:1/1/65536"), Reason::Range);
    assert_eq!(why("asm:0"), Reason::Range, "assembly instance 0 is the class");
    assert_eq!(why("asm:4294967296"), Reason::Range);
    assert_eq!(why("asm:100+70000"), Reason::Range);
    assert_eq!(why("asm:100.64"), Reason::Range, "a bit is 0 to 63");
}

#[test]
fn the_object_key_is_what_the_planner_groups_by() {
    let a = ok("asm:100+4");
    let b = ok("asm:100+8.1");
    assert_eq!(a.target, b.target);
    assert_ne!(ok("asm:101").target, a.target);
    // an assembly is attribute 3 of class 4, but a tag that names it so is a different spelling of the same object
    assert_eq!(ok("asm:100").target.object(), ok("attr:4/100/3").target.object());
}
