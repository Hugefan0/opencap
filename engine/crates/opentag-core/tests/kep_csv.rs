//! The KEPServerEX tag CSV (`opentag-core::config::kep_csv`): what a row becomes, what is refused and why, and the
//! round trip.

use std::path::{Path, PathBuf};

use opentag_core::config::kep_csv::{dtype_to_kep, parse_kep_csv, render_kep_csv, COLUMNS};
use opentag_core::config::{DType, Scale, ScaleType, Tag};

const EXPECTED_HEADER: &str = "Tag Name,Address,Data Type,Respect Data Type,Client Access,Scan Rate,Scaling,Raw Low,Raw High,Scaled Low,Scaled High,Scaled Data Type,Clamp Low,Clamp High,Eng Units,Description,Negate Value";

fn fixture() -> String {
    let p: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/fixtures/kep_tags_sample.csv");
    std::fs::read_to_string(p).unwrap()
}

fn no_check(_: &str, _: &Tag) -> Option<String> {
    None
}

fn parse(text: &str) -> opentag_core::config::kep_csv::Reading {
    parse_kep_csv(text, "modbus_tcp", None, &no_check)
}

fn rows(rows: &[&str]) -> String {
    let mut v = vec![EXPECTED_HEADER];
    v.extend_from_slice(rows);
    format!("{}\r\n", v.join("\r\n"))
}

fn one(row: &str) -> Tag {
    let r = parse(&rows(&[row]));
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    r.tags.into_iter().next().unwrap()
}

fn errors(row: &str) -> Vec<String> {
    parse(&rows(&[row])).errors.iter().map(ToString::to_string).collect()
}

#[test]
fn the_header_is_kepserverex_spelling() {
    assert_eq!(COLUMNS.join(","), EXPECTED_HEADER);
    assert_eq!(render_kep_csv(&[]).split("\r\n").next().unwrap(), EXPECTED_HEADER);
}

#[test]
fn the_sample_file_reads_fully() {
    let r = parse(&fixture());
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    let names: Vec<&str> = r.tags.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names,
        ["FLOW_1", "PUMP_1_RUN", "TOTAL", "LEVEL_1", "LEVEL_2", "Tank1.Temp", "Tank1.Mode", "Meter.Raw", "Label"]
    );
    let by = |n: &str| r.tags.iter().find(|t| t.name == n).unwrap();
    assert_eq!((by("FLOW_1").dtype, by("FLOW_1").scan_ms), (DType::Float32, None));
    assert_eq!(by("PUMP_1_RUN").scan_ms, Some(500));
    assert_eq!(by("TOTAL").description.as_deref(), Some("Totalizer, resettable"));
    assert_eq!(
        by("LEVEL_1").scale,
        Some(Box::new(Scale {
            kind: ScaleType::Linear,
            raw_lo: 0.0,
            raw_hi: 32767.0,
            eng_lo: 0.0,
            eng_hi: 10.0,
            clamp_lo: true,
            clamp_hi: true,
            negate: false,
            units: Some("m".into()),
            dtype: None
        }))
    );
    assert_eq!(by("LEVEL_2").scale.as_ref().map(|s| (s.kind, s.negate)), Some((ScaleType::Sqrt, true)));
    assert_eq!((by("Tank1.Temp").dtype, by("Tank1.Mode").dtype), (DType::Int16, DType::Uint16));
    // D-470: Modbus reads BCD, so the tag is a real bcd16 tag; a register has no 8-bit read, so Char and Byte widen
    assert_eq!(by("Meter.Raw").dtype, DType::Bcd16);
    assert!(r.tags.iter().all(|t| t.enabled));
    assert_eq!(r.warnings.len(), 3, "{:?}", r.warnings);
    assert!(r.warnings.iter().any(|w| w.starts_with("line 6:") && w.contains("R/W")));
    assert!(r.warnings.iter().any(|w| w.starts_with("line 7:") && w.contains("Char") && w.contains("int16")));
    assert!(r.warnings.iter().any(|w| w.starts_with("line 8:") && w.contains("Byte")));
}

/// D-470: Char, Byte, BCD, LBCD and Date become the real dtype where the target driver reads it; where it does not, the
/// 8-bit types widen and the others are imported disabled, and the report says so either way.
#[test]
fn the_types_of_d470_follow_the_target_driver() {
    let lines = rows(&["C,DB1.B0,Char", "B,DB1.B1,Byte", "W,DB1.W2,BCD", "L,DB1.D4,LBCD", "D,DB1.DT8,Date"]);
    let s7 = parse_kep_csv(&lines, "s7", None, &no_check);
    assert!(s7.errors.is_empty() && s7.warnings.is_empty(), "{:?} {:?}", s7.errors, s7.warnings);
    assert_eq!(
        s7.tags.iter().map(|t| (t.dtype, t.enabled)).collect::<Vec<_>>(),
        [(DType::Int8, true), (DType::Uint8, true), (DType::Bcd16, true), (DType::Bcd32, true), (DType::Date, true)]
    );
    let snmp = parse_kep_csv(&lines, "snmp", None, &no_check);
    assert_eq!(
        snmp.tags.iter().map(|t| (t.dtype, t.enabled)).collect::<Vec<_>>(),
        [(DType::Int8, true), (DType::Uint8, true), (DType::Bcd16, false), (DType::Bcd32, false), (DType::Date, false)]
    );
    assert_eq!(snmp.warnings.len(), 3, "{:?}", snmp.warnings);
    assert!(snmp.warnings.iter().all(|w| w.contains("not read by the snmp driver") && w.contains("disabled")));
    let modbus = parse_kep_csv(&lines, "modbus_tcp", None, &no_check);
    assert_eq!(
        modbus.tags.iter().map(|t| (t.dtype, t.enabled)).collect::<Vec<_>>(),
        [(DType::Int16, true), (DType::Uint16, true), (DType::Bcd16, true), (DType::Bcd32, true), (DType::Date, false)]
    );
    assert_eq!(modbus.warnings.len(), 3, "{:?}", modbus.warnings);
    // and they are written back under the KEPServerEX names
    let text = render_kep_csv(&s7.tags);
    for name in ["Char", "Byte", "BCD", "LBCD", "Date"] {
        assert!(text.lines().any(|l| l.split(',').nth(2) == Some(name)), "{name}: {text}");
    }
}

#[test]
fn data_types() {
    for d in [
        DType::Bool,
        DType::Int16,
        DType::Uint16,
        DType::Int32,
        DType::Uint32,
        DType::Int64,
        DType::Uint64,
        DType::Float32,
        DType::Float64,
        DType::String,
    ] {
        assert_eq!(one(&format!("T,400001,{}", dtype_to_kep(d))).dtype, d);
    }
    assert_eq!(one("T,400001, dword ").dtype, DType::Uint32);
    assert_eq!(errors("T,400001,Default"), ["line 2: tag 'T': Data Type 'Default' and no device default type to use"]);
    let r = parse_kep_csv(&rows(&["T,400001,Default"]), "modbus_tcp", Some("float32"), &no_check);
    assert_eq!(r.tags[0].dtype, DType::Float32);
    let r = parse_kep_csv(&rows(&["T,400001,"]), "modbus_tcp", Some("int16"), &no_check);
    assert_eq!(r.tags[0].dtype, DType::Int16, "an empty type is Default");
    assert!(parse_kep_csv(&rows(&["T,400001,Word"]), "modbus_tcp", Some("int7"), &no_check).errors[0]
        .message
        .contains("unknown default type"));
    let bad = parse_kep_csv(&rows(&["T,400001,Word"]), "profibus", None, &no_check);
    assert_eq!((bad.errors[0].line, bad.errors[0].message.contains("unknown driver")), (0, true));
    for t in ["Word Array", "Boolean Array", "Word[4]", "Quad", "Float64"] {
        assert_eq!(errors(&format!("T,400001,{t}")).len(), 1, "{t}");
    }
    let r = parse(&rows(&["T,400001,Date"]));
    assert!(!r.tags[0].enabled, "Modbus has no date: imported disabled");
}

#[test]
fn other_columns() {
    assert!(parse(&rows(&["T,400001,Word,1,Read Only"])).warnings.is_empty());
    let rw = parse(&rows(&["T,400001,Word,1,Read/Write"]));
    assert_eq!(rw.warnings.len(), 1);
    assert!(rw.warnings[0].contains("read-only"), "an import never creates a write: {:?}", rw.warnings);
    assert_eq!(parse(&rows(&["T,400001,Word,1,Sometimes"])).warnings.len(), 1);
    assert_eq!(one("T,400001,Word,1,Read Only,250").scan_ms, Some(250));
    assert_eq!(one("T,400001,Word,1,Read Only,0").scan_ms, None);
    assert_eq!(one("T,400001,Word,1,Read Only,250.0").scan_ms, Some(250));
    assert!(!errors("T,400001,Word,1,Read Only,fast").is_empty() && !errors("T,400001,Word,1,Read Only,-5").is_empty());
    let s = one("T,400001,Word,1,Read Only,0,Linear,0,100,-10,10,Double,1,0,degC,,1").scale.unwrap();
    assert_eq!(
        (s.raw_hi, s.eng_lo, s.clamp_lo, s.clamp_hi, s.negate, s.units.as_deref()),
        (100.0, -10.0, true, false, true, Some("degC"))
    );
    assert_eq!(one("T,400001,Word,1,Read Only,0,Square Root,0,10,0,1").scale.unwrap().kind, ScaleType::Sqrt);
    assert!(one("T,400001,Word,1,Read Only,0,None,0,100,0,1").scale.is_none());
    assert_eq!(one("T,400001,Word,1,Read Only,0,Linear").scale, Some(Box::new(Scale::default())));
    assert!(one("T,400001,Word,1,Read Only,0,linear,,,,,,yes,TRUE,,,0").scale.unwrap().clamp_lo);
    assert!(errors("T,400001,Word,1,Read Only,0,Cubic")[0].contains("unknown Scaling"));
    for bad in ["abc,1,0,1", "0,nan,0,1", "0,1,0,1,Double,maybe"] {
        assert!(!errors(&format!("T,400001,Word,1,Read Only,0,Linear,{bad}")).is_empty(), "{bad}");
    }
    let eq = parse(&rows(&["T,400001,Word,1,Read Only,0,Linear,5,5,0,1"]));
    assert!(eq.tags.len() == 1 && eq.warnings[0].contains("bad_decode"));
}

#[test]
fn names_required_fields_and_duplicates() {
    assert_eq!(one("Group.Sub.Tag,400001,Word").name, "Group.Sub.Tag");
    for bad in [".Tag", "Group.", "A..B", "_System.Tag", "_system.x"] {
        assert!(!errors(&format!("{bad},400001,Word")).is_empty(), "{bad}");
    }
    assert!(errors(",400001,Word")[0].contains("empty Tag Name"));
    assert!(errors("T,,Word")[0].contains("no Address"));
    let dup = parse(&rows(&["A,400001,Word", "A,400002,Word"]));
    assert_eq!((dup.errors.iter().map(|e| e.line).collect::<Vec<_>>(), dup.tags.len()), (vec![3], 1));
    assert!(dup.errors[0].message.contains("line 2"));
}

#[test]
fn the_driver_judges_the_address() {
    let check = |driver: &str, tag: &Tag| (tag.address == "bad").then(|| format!("{driver} says no"));
    let r = parse_kep_csv(&rows(&["T,400001,Word", "U,bad,Word"]), "modbus_tcp", None, &check);
    assert_eq!((r.tags.len(), r.warnings.len()), (2, 1));
    assert!(r.warnings[0].contains("not valid for driver modbus_tcp: modbus_tcp says no"));
}

#[test]
fn the_file_format_is_tolerant() {
    let text = "\u{feff}description , ADDRESS,tag name,Data Type,Extra\r\nHello,400001,T,Word,zzz\r\n\r\n";
    let r = parse(text);
    assert!(r.errors.is_empty());
    assert_eq!(r.tags, vec![Tag { description: Some("Hello".into()), ..Tag::new("T", "400001", DType::Uint16) }]);
    let r = parse("Tag Name,Address,Data Type\nA,400001,Word\nB,400002,Float\n");
    assert_eq!((r.tags.len(), r.errors.len()), (2, 0));
    assert!(parse("Tag Name,Data Type\nA,Word\n").errors[0].message.contains("lacks required column(s): Address"));
    assert!(parse("Tag Name,Address,Data Type,Address\n").errors[0].message.contains("repeats"));
    assert!(parse("").errors[0].message.starts_with("empty file"));
    assert_eq!(parse("\r\n\r\n").errors[0].line, 1);
    let r = parse(&rows(&["A,400001,Word,1,Read Only,0,None,,,,,,,,,,,extra,more"]));
    assert!(r.errors[0].message.contains("fields"));
}

#[test]
fn error_lines_count_physical_lines_including_quoted_line_breaks() {
    let text =
        format!("{EXPECTED_HEADER}\r\nA,400001,Word,1,Read Only,0,None,,,,,,,,,\"two\r\nlines\",\r\nB,400002,Quad\r\n");
    let r = parse(&text);
    assert_eq!(r.tags.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["A"]);
    assert_eq!(r.tags[0].description.as_deref(), Some("two\r\nlines"));
    assert_eq!(r.errors.iter().map(|e| e.line).collect::<Vec<_>>(), [4]);
}

#[test]
fn every_failing_row_is_reported_and_the_warnings_kept() {
    let r = parse(&rows(&["A,400001,Char", "B,400002,Quad", "C,,Word", "D,400004,Word"]));
    assert_eq!(r.errors.iter().map(|e| e.line).collect::<Vec<_>>(), [3, 4]);
    assert!(r.warnings.len() == 1 && r.warnings[0].contains("line 2"));
}

#[test]
fn the_written_text_is_exact() {
    let tags = vec![
        Tag { description: Some("say \"hi\", ok".into()), ..Tag::new("FLOW", "400001", DType::Float32) },
        Tag {
            scan_ms: Some(500),
            scale: Some(Box::new(Scale {
                raw_hi: 32767.0,
                eng_hi: 2.5,
                clamp_hi: true,
                units: Some("m".into()),
                ..Scale::default()
            })),
            ..Tag::new("G.LVL", "400003", DType::Uint16)
        },
    ];
    assert_eq!(
        render_kep_csv(&tags),
        format!(
            "{EXPECTED_HEADER}\r\nFLOW,400001,Float,1,RO,,,,,,,,,,,\"say \"\"hi\"\", ok\",\r\nG.LVL,400003,Word,1,RO,500,Linear,0,32767,0,2.5,Double,0,1,m,,0\r\n"
        )
    );
}

#[test]
fn disabled_tags_add_an_enabled_column() {
    let tags =
        vec![Tag::new("A", "400001", DType::Uint16), Tag { enabled: false, ..Tag::new("B", "400002", DType::Uint16) }];
    let text = render_kep_csv(&tags);
    assert!(text.split("\r\n").next().unwrap().ends_with(",Negate Value,Enabled"));
    assert_eq!(parse(&text).tags, tags);
    assert!(!render_kep_csv(&tags[..1]).contains("Enabled"));
}

/// A small deterministic generator, so no dependency is needed for the round-trip cases.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[(self.next() as usize) % items.len()]
    }
}

#[test]
fn write_then_read_gives_the_same_tags_for_many_shapes() {
    let words = ["Pump", "Tank", "°C", "ü", "a,b", "q\"t", "x y", "A.B", "M3/h", "line\nbreak", ""];
    let dtypes = [
        DType::Bool,
        DType::Int16,
        DType::Uint16,
        DType::Int32,
        DType::Uint32,
        DType::Int64,
        DType::Uint64,
        DType::Float32,
        DType::Float64,
        DType::String,
    ];
    for seed in 0..40u64 {
        let mut g = Lcg(seed + 1);
        let n = 1 + (g.next() % 25) as usize;
        let tags: Vec<Tag> = (0..n)
            .map(|i| {
                let text = {
                    let k = (g.next() % 4) as usize;
                    let t = (0..k).map(|_| *g.pick(&words)).collect::<Vec<_>>().join(" ").trim().to_string();
                    Some(t).filter(|t| !t.is_empty())
                };
                let scale = (g.next() % 10 < 6).then(|| Scale {
                    kind: if g.next() % 2 == 0 { ScaleType::Linear } else { ScaleType::Sqrt },
                    raw_lo: *g.pick(&[0.0, -1.0, 0.1, 1e-7, 4095.0, 1e20]),
                    raw_hi: *g.pick(&[100.0, 32767.0, 0.3, 1e300, 65535.5]),
                    eng_lo: *g.pick(&[0.0, -273.15, 1.0 / 3.0]),
                    eng_hi: *g.pick(&[10.0, 1e6, 99.99, 9007199254740992.0]),
                    clamp_lo: g.next() % 2 == 0,
                    clamp_hi: g.next() % 2 == 0,
                    negate: g.next() % 2 == 0,
                    units: g.pick(&[None, Some("m".to_string()), Some("%".into()), Some("°C".into())]).clone(),
                    dtype: None,
                });
                let group = *g.pick(&["", "G1.", "G1.Sub."]);
                let dtype = *g.pick(&dtypes);
                // D-780: the scaled type of a number goes through the file too
                let scaled = *g.pick(&[None, Some(DType::Float32), Some(DType::Int32), Some(DType::Uint64)]);
                let scale = scale.map(|s| Scale { dtype: scaled.filter(|_| dtype.is_number()), ..s });
                Tag {
                    name: format!("{group}T{i}"),
                    address: (400_001 + i).to_string(),
                    dtype,
                    scan_ms: *g.pick(&[None, Some(100), Some(5000)]),
                    scale: scale.map(Box::new),
                    enabled: g.next() % 10 < 8,
                    description: text,
                    write: None,
                    array: None,
                }
            })
            .collect();
        let text = render_kep_csv(&tags);
        let back = parse(&text);
        assert!(back.errors.is_empty(), "seed {seed}: {:?}", back.errors);
        assert_eq!(back.tags, tags, "seed {seed}");
        assert_eq!(render_kep_csv(&back.tags), text, "seed {seed}: the written text is stable");
    }
}

#[test]
fn read_then_write_is_stable_and_utf8_crlf_without_a_bom() {
    let tags = parse(&fixture()).tags;
    let text = render_kep_csv(&tags);
    let again = parse(&text);
    assert_eq!(again.tags, tags);
    assert!(again.warnings.is_empty(), "{:?}", again.warnings);
    assert_eq!(render_kep_csv(&again.tags), text);
    let t = render_kep_csv(&[Tag { description: Some("°C ü".into()), ..Tag::new("Temp", "400001", DType::Int16) }]);
    assert!(!t.starts_with('\u{feff}') && t.contains("\r\n") && t.contains("°C ü"));
}

#[test]
fn an_import_creates_no_write_grant() {
    assert!(parse(&fixture()).tags.iter().all(|t| t.write.is_none()));
}

/// The shape of the files KEPServerEX writes: a byte order mark, name, address and description in quotes, `RO` and
/// `R/W`, a scan rate, and nothing in the columns of the scaling (#168).
#[test]
fn a_file_as_kepserverex_writes_it_is_read_without_a_doubt_but_the_writes() {
    let text = format!(
        "\u{feff}{EXPECTED_HEADER}\r\n\"G.A\",\"400001\",Word,1,RO,100,,,,,,,,,,\"\",\r\n\"G.B\",\"400002\",Float,1,R/W,100,,,,,,,,,,\"\",\r\n"
    );
    let r = parse(&text);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(
        r.tags.iter().map(|t| (t.name.as_str(), t.scan_ms)).collect::<Vec<_>>(),
        [("G.A", Some(100)), ("G.B", Some(100))]
    );
    assert!(r.tags.iter().all(|t| t.scale.is_none() && t.write.is_none()));
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
    assert!(r.warnings[0].contains("'R/W' imported as read-only"), "{:?}", r.warnings);
    // and what is written has the same spellings
    let out = render_kep_csv(&r.tags[..1]);
    assert_eq!(out.lines().nth(1), Some("G.A,400001,Word,1,RO,100,,,,,,,,,,,"));
}

#[test]
fn the_addresses_of_an_iec104_device_become_opentags() {
    let text = "Tag Name,Address,Data Type\r\nU,M_ME_FV.700.Value,Default\r\nOpen,C_SC.2100.DirectValue,Boolean\r\nOwn,3.1001,Float\r\n";
    let r = opentag_core::config::kep_csv::parse_kep_csv(text, "iec104", None, &|_, _| None);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    let tags: Vec<_> = r.tags.iter().map(|t| (t.address.as_str(), t.dtype.as_str(), t.enabled)).collect();
    assert_eq!(
        tags,
        [("700.NC", "float32", true), ("C_SC.2100.DirectValue", "bool", false), ("3.1001", "float32", true)]
    );
    assert!(r.warnings.iter().any(|w| w.contains("Open") && w.contains("never sends")), "{:?}", r.warnings);
}
