//! `scale.dtype` in a project, in the KEPServerEX import and in the tag CSV (#115, D-780).

use opentag_core::config::kep_csv::{parse_kep_csv, render_kep_csv};
use opentag_core::config::{DType, Scale, Tag};
use opentag_core::value::Value;

#[test]
fn the_edges_of_the_wide_types_do_not_wrap() {
    let typed = |dtype, x: f64| Scale { dtype: Some(dtype), ..Default::default() }.typed(x);
    assert!(typed(DType::Int64, 9_223_372_036_854_775_808.0).is_err(), "2^63 is one more than int64 holds");
    assert_eq!(typed(DType::Int64, -9_223_372_036_854_775_808.0), Ok(Value::Int(i64::MIN)));
    assert_eq!(typed(DType::Uint64, 9_223_372_036_854_775_808.0), Ok(Value::UInt(1 << 63)));
    assert!(typed(DType::Uint64, 18_446_744_073_709_551_616.0).is_err());
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(typed(DType::Int32, bad).is_err(), "{bad}");
    }
    assert!(typed(DType::Float32, 1e39).is_err());
    assert_eq!(typed(DType::Float32, 0.1), Ok(Value::Float(f64::from(0.1_f32))));
}

#[test]
fn a_scaled_type_must_be_a_number_on_a_number() {
    use opentag_core::config::Device;
    let device = |dtype, scaled| {
        let mut tag = Tag::new("T", "40001", dtype);
        tag.scale = Some(Box::new(Scale { dtype: Some(scaled), ..Default::default() }));
        Device::new("c/d", "c", "d", "modbus_tcp", "192.0.2.1", 502, vec![tag]).validate()
    };
    assert_eq!(device(DType::Uint16, DType::Int32), Ok(()));
    for (tag, scaled) in [(DType::Uint16, DType::String), (DType::Uint16, DType::Bool), (DType::Bool, DType::Int16)] {
        let why = device(tag, scaled).unwrap_err();
        assert!(why.contains("scale.dtype"), "{why}");
    }
}

#[test]
fn the_tag_csv_keeps_the_scaled_data_type() {
    let head = "Tag Name,Address,Data Type,Scaling,Raw Low,Raw High,Scaled Low,Scaled High,Scaled Data Type";
    let text = format!(
        "{head}\nW,400001,Short,Linear,0,100,0,10,Word\nD,400002,Short,Linear,0,100,0,10,Double\n\
         S,400003,Short,Linear,0,100,0,10,String\n"
    );
    let got = parse_kep_csv(&text, "modbus_tcp", None, &|_, _| None);
    assert!(got.errors.is_empty(), "{:?}", got.errors);
    let types: Vec<Option<DType>> = got.tags.iter().map(Tag::scale_dtype).collect();
    assert_eq!(types, [Some(DType::Uint16), None, None]);
    assert!(got.warnings.iter().any(|w| w.contains("Scaled Data Type")), "{:?}", got.warnings);
    let back = parse_kep_csv(&render_kep_csv(&got.tags), "modbus_tcp", None, &|_, _| None);
    assert_eq!(back.tags, got.tags);
}
