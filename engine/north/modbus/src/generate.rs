//! The map generator (D-681): a register map for the Modbus server made from a project's tags, so nobody builds it by
//! hand. Pure: channels in, a [`ModbusServerCfg`] and the tags it left out (with the reason) out.
//!
//! Rules, in the order they apply:
//! - Only enabled channels, devices and tags; `channels` and `devices` of [`Options`] narrow the choice.
//! - Order: channel name, device name, tag name (byte order). The same project always gives the same map, whatever
//!   order the files list things in; a new tag changes the addresses after it, so generate once and keep the map.
//! - Types: `bool` to a bit table (`discrete` by default); `int8`/`int16` to `int16`; `uint8`/`uint16`/`bcd16` to
//!   `uint16`; `int32` to `int32`; `uint32`/`bcd32` to `uint32`; 64-bit and float types as they are. A tag with a scale
//!   holds an engineering value (a float) and is mapped as `float32` (`float64` for a `float64` tag).
//! - Left out, with a reason: text and date tags, array tags, disabled tags, a tag whose path would be ambiguous, and a
//!   tag that no longer fits below address 65535.
//! - Addresses: each table counts up from `start`, in the order above, without gaps.

use std::collections::BTreeSet;

use opentag_core::config::arrays::tag_dims;
use opentag_core::config::modbus_server::{
    ModbusMapEntry, ModbusQualityBlock, ModbusServerCfg, ModbusTable, ModbusType, WordOrder,
};
use opentag_core::config::{Channel, DType, Device, Tag};
use opentag_north::server::resolve_tag;

#[derive(Debug, Clone)]
pub struct Options {
    /// Only these channels (empty: all).
    pub channels: Vec<String>,
    /// Only these devices, by id `<channel>/<device>` (empty: all).
    pub devices: Vec<String>,
    /// The unit id the map is for (`unit_ids` of the server).
    pub unit: i64,
    /// First address of every table.
    pub start: u32,
    /// `input` or `holding`.
    pub numbers: ModbusTable,
    /// `discrete` or `coils`.
    pub bools: ModbusTable,
    pub word_order: WordOrder,
    /// Switch the quality block on, here.
    pub quality: Option<ModbusQualityBlock>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            channels: Vec::new(),
            devices: Vec::new(),
            unit: 1,
            start: 0,
            numbers: ModbusTable::Input,
            bools: ModbusTable::Discrete,
            word_order: WordOrder::Big,
            quality: None,
        }
    }
}

/// A tag that is not in the map, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skip {
    pub tag: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct Generated {
    /// `enabled: true`, the unit id, the map and the quality block; the rest is the server's defaults.
    pub cfg: ModbusServerCfg,
    pub skipped: Vec<Skip>,
}

/// What a tag becomes, or why it does not.
pub fn type_for(tag: &Tag, driver: &str) -> Result<ModbusType, String> {
    match tag_dims(driver, tag) {
        Ok(None) => {}
        Ok(Some(_)) => return Err("array tag (the map holds single values)".into()),
        Err(_) => return Err("array tag (the map holds single values)".into()),
    }
    // D-780: a scale that names its type gives that type, else a float
    let scaled = tag.scale.is_some() && tag.scale_dtype().is_none();
    let dtype = tag.scale_dtype().unwrap_or(tag.dtype);
    let kind = match dtype {
        DType::String => return Err("text tag (a register holds a number)".into()),
        DType::Date => return Err("date tag (a register holds a number)".into()),
        DType::Bool => return Ok(ModbusType::Bool),
        _ if scaled => {
            if dtype == DType::Float64 {
                ModbusType::Float64
            } else {
                ModbusType::Float32
            }
        }
        DType::Int8 | DType::Int16 => ModbusType::Int16,
        DType::Uint8 | DType::Uint16 | DType::Bcd16 => ModbusType::Uint16,
        DType::Int32 => ModbusType::Int32,
        DType::Uint32 | DType::Bcd32 => ModbusType::Uint32,
        DType::Int64 => ModbusType::Int64,
        DType::Uint64 => ModbusType::Uint64,
        DType::Float32 => ModbusType::Float32,
        DType::Float64 => ModbusType::Float64,
    };
    Ok(kind)
}

pub fn generate(channels: &[Channel], opts: &Options) -> Result<Generated, String> {
    if !(0..=255).contains(&opts.unit) {
        return Err(format!("unit must be between 0 and 255 (got {})", opts.unit));
    }
    if opts.start > 65535 {
        return Err(format!("start must be between 0 and 65535 (got {})", opts.start));
    }
    if opts.numbers.is_bits() {
        return Err("the number table must be input or holding".into());
    }
    if !opts.bools.is_bits() {
        return Err("the bool table must be discrete or coils".into());
    }
    for c in &opts.channels {
        if !channels.iter().any(|ch| ch.name == *c) {
            return Err(format!("the project has no channel {c:?}"));
        }
    }
    for d in &opts.devices {
        if !channels.iter().flat_map(|c| &c.devices).any(|dev| dev.id == *d) {
            return Err(format!("the project has no device {d:?} (ids look like '<channel>/<device>')"));
        }
    }
    // what the server will resolve paths against: every enabled device
    let live: Vec<Device> =
        channels.iter().filter(|c| c.enabled).flat_map(|c| &c.devices).filter(|d| d.enabled).cloned().collect();
    let mut chosen: Vec<&Device> = live
        .iter()
        .filter(|d| opts.channels.is_empty() || opts.channels.contains(&d.channel))
        .filter(|d| opts.devices.is_empty() || opts.devices.contains(&d.id))
        .collect();
    chosen.sort_by(|a, b| (&a.channel, &a.name).cmp(&(&b.channel, &b.name)));

    // the quality block keeps its registers out of the number table it sits in
    let number_limit = match &opts.quality {
        Some(q) if q.table == opts.numbers && (q.address as u32) >= opts.start => q.address as u32,
        _ => 65536,
    };
    let mut next = [opts.start; 4]; // by table: holding, input, coils, discrete
    let slot = |t: ModbusTable| match t {
        ModbusTable::Holding => 0,
        ModbusTable::Input => 1,
        ModbusTable::Coils => 2,
        ModbusTable::Discrete => 3,
    };
    let mut map = Vec::new();
    let mut skipped = Vec::new();
    let mut seen = BTreeSet::new();
    for dev in chosen {
        let mut tags: Vec<&Tag> = dev.tags.iter().collect();
        tags.sort_by(|a, b| a.name.cmp(&b.name));
        for tag in tags {
            let path = format!("{}.{}.{}", dev.channel, dev.name, tag.name);
            let mut skip = |reason: &str| skipped.push(Skip { tag: path.clone(), reason: reason.into() });
            if !tag.enabled {
                skip("tag is disabled");
                continue;
            }
            let kind = match type_for(tag, &dev.driver) {
                Ok(k) => k,
                Err(why) => {
                    skip(&why);
                    continue;
                }
            };
            if path.split('.').any(str::is_empty) {
                skip("a part of the name is empty");
                continue;
            }
            // the server finds a tag by its path: it must lead back to this device and tag
            match resolve_tag(&live, &path) {
                Some((d, t)) if d.id == dev.id && t.name == tag.name => {}
                _ => {
                    skip("the path is ambiguous (another device or tag has the same name)");
                    continue;
                }
            }
            if !seen.insert(path.clone()) {
                skip("the path appears twice");
                continue;
            }
            let table = if kind == ModbusType::Bool { opts.bools } else { opts.numbers };
            let limit = if table == opts.numbers { number_limit } else { 65536 };
            let address = next[slot(table)];
            if address + kind.registers() > limit {
                skip(&format!("the {table:?} table is full (addresses run to {})", limit - 1).to_lowercase());
                continue;
            }
            next[slot(table)] += kind.registers();
            map.push(ModbusMapEntry {
                tag: path.clone(),
                table,
                address: i64::from(address),
                kind,
                word_order: if kind.registers() > 1 { opts.word_order } else { WordOrder::Big },
            });
        }
    }
    let cfg = ModbusServerCfg {
        enabled: true,
        unit_ids: vec![opts.unit],
        map,
        quality_block: opts.quality.clone().unwrap_or_default(),
        ..ModbusServerCfg::default()
    };
    cfg.validate().map_err(|e| format!("the generated map is not valid: {e}"))?;
    Ok(Generated { cfg, skipped })
}

fn table_name(t: ModbusTable) -> &'static str {
    match t {
        ModbusTable::Holding => "holding",
        ModbusTable::Input => "input",
        ModbusTable::Coils => "coils",
        ModbusTable::Discrete => "discrete",
    }
}

fn type_name(t: ModbusType) -> &'static str {
    match t {
        ModbusType::Bool => "bool",
        ModbusType::Int16 => "int16",
        ModbusType::Uint16 => "uint16",
        ModbusType::Int32 => "int32",
        ModbusType::Uint32 => "uint32",
        ModbusType::Int64 => "int64",
        ModbusType::Uint64 => "uint64",
        ModbusType::Float32 => "float32",
        ModbusType::Float64 => "float64",
    }
}

/// The `modbus_server:` block of `node.yaml`. Tag paths are written as JSON strings (valid YAML), so a name with a space
/// or a colon needs no care.
pub fn render_yaml(g: &Generated) -> String {
    let c = &g.cfg;
    let mut out = String::from("modbus_server:\n  enabled: true\n");
    let units: Vec<String> = c.unit_ids.iter().map(i64::to_string).collect();
    out.push_str(&format!("  unit_ids: [{}]\n", units.join(", ")));
    if c.quality_block.enabled {
        out.push_str(&format!(
            "  quality_block: {{enabled: true, table: {}, address: {}}}\n",
            table_name(c.quality_block.table),
            c.quality_block.address
        ));
    }
    if c.map.is_empty() {
        out.push_str("  map: []\n");
        return out;
    }
    out.push_str("  map:\n");
    for e in &c.map {
        let tag = serde_json::to_string(&e.tag).unwrap_or_default();
        out.push_str(&format!(
            "    - {{tag: {tag}, table: {}, address: {}, type: {}",
            table_name(e.table),
            e.address,
            type_name(e.kind)
        ));
        if e.word_order == WordOrder::Little {
            out.push_str(", word_order: little");
        }
        out.push_str("}\n");
    }
    out
}

/// One line per mapped point, for the person who sets up the master: where the value is and, with the quality block on,
/// which register and bit say whether it is usable.
pub fn render_csv(g: &Generated) -> String {
    let q = &g.cfg.quality_block;
    let mut out = String::from("tag,table,address,type,word_order,quality_table,quality_register,quality_bit\n");
    for (n, e) in g.cfg.map.iter().enumerate() {
        let order = if e.word_order == WordOrder::Little { "little" } else { "big" };
        let tag = format!("\"{}\"", e.tag.replace('"', "\"\""));
        out.push_str(&format!("{tag},{},{},{},{order}", table_name(e.table), e.address, type_name(e.kind)));
        if q.enabled {
            out.push_str(&format!(",{},{},{}\n", table_name(q.table), q.address + (n as i64) / 16, n % 16));
        } else {
            out.push_str(",,,\n");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(channel: &str, name: &str, tags: Vec<Tag>) -> Device {
        Device::new(&format!("{channel}/{name}"), channel, name, "modbus_tcp", "192.0.2.1", 502, tags)
    }
    fn ch(name: &str, devices: Vec<Device>) -> Channel {
        Channel { name: name.into(), enabled: true, description: None, devices }
    }
    fn t(name: &str, dt: DType) -> Tag {
        Tag::new(name, "40001", dt)
    }
    fn project() -> Vec<Channel> {
        vec![
            ch(
                "Plant",
                vec![
                    dev("Plant", "B", vec![t("Run", DType::Bool), t("Flow", DType::Float32)]),
                    dev(
                        "Plant",
                        "A",
                        vec![
                            t("Zed", DType::Uint16),
                            t("Level", DType::Int32),
                            t("Total", DType::Uint64),
                            t("Name", DType::String),
                            t("Alarm", DType::Bool),
                        ],
                    ),
                ],
            ),
            ch("Lab", vec![dev("Lab", "X", vec![t("Temp", DType::Float64), t("Code", DType::Bcd16)])]),
        ]
    }
    fn entries(g: &Generated) -> Vec<(String, &'static str, i64, &'static str)> {
        g.cfg.map.iter().map(|e| (e.tag.clone(), table_name(e.table), e.address, type_name(e.kind))).collect()
    }

    #[test]
    fn types_tables_and_addresses_follow_the_rules() {
        let g = generate(&project(), &Options::default()).unwrap();
        let got = entries(&g);
        let want = [
            ("Lab.X.Code", "input", 0, "uint16"),
            ("Lab.X.Temp", "input", 1, "float64"),
            ("Plant.A.Alarm", "discrete", 0, "bool"),
            ("Plant.A.Level", "input", 5, "int32"),
            ("Plant.A.Total", "input", 7, "uint64"),
            ("Plant.A.Zed", "input", 11, "uint16"),
            ("Plant.B.Flow", "input", 12, "float32"),
            ("Plant.B.Run", "discrete", 1, "bool"),
        ];
        assert_eq!(got, want.map(|(a, b, c, d)| (a.to_string(), b, c, d)));
        assert_eq!(
            g.skipped,
            vec![Skip { tag: "Plant.A.Name".into(), reason: "text tag (a register holds a number)".into() }]
        );
        assert!(g.cfg.enabled && g.cfg.unit_ids == [1]);
    }

    #[test]
    fn the_order_does_not_depend_on_the_order_in_the_project() {
        let a = generate(&project(), &Options::default()).unwrap();
        let mut rev = project();
        rev.reverse();
        for c in &mut rev {
            c.devices.reverse();
            for d in &mut c.devices {
                d.tags.reverse();
            }
        }
        let b = generate(&rev, &Options::default()).unwrap();
        assert_eq!(render_yaml(&a), render_yaml(&b));
    }

    #[test]
    fn options_choose_tables_start_unit_word_order_and_what_is_included() {
        let o = Options {
            channels: vec!["Plant".into()],
            devices: vec!["Plant/A".into()],
            unit: 7,
            start: 100,
            numbers: ModbusTable::Holding,
            bools: ModbusTable::Coils,
            word_order: WordOrder::Little,
            quality: None,
        };
        let g = generate(&project(), &o).unwrap();
        assert_eq!(
            entries(&g).iter().map(|e| (e.0.as_str(), e.1, e.2)).collect::<Vec<_>>(),
            [
                ("Plant.A.Alarm", "coils", 100),
                ("Plant.A.Level", "holding", 100),
                ("Plant.A.Total", "holding", 102),
                ("Plant.A.Zed", "holding", 106)
            ]
        );
        assert_eq!(g.cfg.unit_ids, [7]);
        assert_eq!(g.cfg.map[1].word_order, WordOrder::Little, "a two-register value");
        assert_eq!(g.cfg.map[3].word_order, WordOrder::Big, "one register has no word order");
        assert!(generate(&project(), &Options { channels: vec!["Nope".into()], ..Options::default() }).is_err());
        assert!(generate(&project(), &Options { devices: vec!["Plant/Z".into()], ..Options::default() }).is_err());
        assert!(generate(&project(), &Options { numbers: ModbusTable::Coils, ..Options::default() }).is_err());
        assert!(generate(&project(), &Options { unit: 300, ..Options::default() }).is_err());
    }

    #[test]
    fn small_types_scaled_tags_and_the_things_that_are_left_out() {
        let mut scaled = t("Press", DType::Int16);
        scaled.scale = Some(Box::new(
            serde_json::from_value(serde_json::json!({"raw_lo": 0, "raw_hi": 1000, "eng_lo": 0, "eng_hi": 10}))
                .unwrap(),
        ));
        // D-780
        let mut counts = scaled.clone();
        counts.name = "Counts".into();
        counts.scale.as_mut().unwrap().dtype = Some(DType::Uint32);
        assert_eq!(type_for(&counts, "modbus_tcp"), Ok(ModbusType::Uint32));
        let mut off = t("Off", DType::Int16);
        off.enabled = false;
        let mut arr = t("Arr", DType::Int16);
        arr.address = "400001[4]".into();
        let mut disabled_dev = dev("Plant", "Dead", vec![t("X", DType::Int16)]);
        disabled_dev.enabled = false;
        let p = vec![ch(
            "Plant",
            vec![
                dev(
                    "Plant",
                    "A",
                    vec![
                        t("I8", DType::Int8),
                        t("U8", DType::Uint8),
                        t("B32", DType::Bcd32),
                        t("When", DType::Date),
                        scaled,
                        off,
                        arr,
                    ],
                ),
                disabled_dev,
            ],
        )];
        let g = generate(&p, &Options::default()).unwrap();
        let kinds: Vec<_> = g.cfg.map.iter().map(|e| (e.tag.rsplit('.').next().unwrap(), type_name(e.kind))).collect();
        assert_eq!(kinds, [("B32", "uint32"), ("I8", "int16"), ("Press", "float32"), ("U8", "uint16")]);
        let why: Vec<_> = g.skipped.iter().map(|s| (s.tag.as_str(), s.reason.as_str())).collect();
        assert_eq!(
            why,
            [
                ("Plant.A.Arr", "array tag (the map holds single values)"),
                ("Plant.A.Off", "tag is disabled"),
                ("Plant.A.When", "date tag (a register holds a number)")
            ]
        );
    }

    #[test]
    fn an_ambiguous_path_is_left_out_and_a_full_table_says_so() {
        // `A.B` as a device and `A` with a tag `B.T`: both give the path Ch.A.B.T
        let p = vec![ch(
            "Ch",
            vec![dev("Ch", "A.B", vec![t("T", DType::Int16)]), dev("Ch", "A", vec![t("B.T", DType::Int16)])],
        )];
        let g = generate(&p, &Options::default()).unwrap();
        assert_eq!(g.cfg.map.len(), 1);
        assert!(g.skipped.iter().all(|s| s.reason.starts_with("the path is ambiguous") || s.tag == "Ch.A.B.T"));
        assert_eq!(g.skipped.len(), 1);

        let p = vec![ch(
            "Ch",
            vec![dev("Ch", "D", vec![t("A", DType::Float64), t("B", DType::Float64), t("C", DType::Uint16)])],
        )];
        let g = generate(&p, &Options { start: 65530, ..Options::default() }).unwrap();
        assert_eq!(
            entries(&g).iter().map(|e| (e.0.as_str(), e.2)).collect::<Vec<_>>(),
            [("Ch.D.A", 65530), ("Ch.D.C", 65534)]
        );
        assert_eq!(g.skipped[0].tag, "Ch.D.B");
        assert!(g.skipped[0].reason.contains("table is full"), "{:?}", g.skipped);
    }

    #[test]
    fn the_quality_block_is_switched_on_and_kept_out_of_the_numbers() {
        let q = Some(ModbusQualityBlock { enabled: true, table: ModbusTable::Input, address: 8 });
        let g = generate(&project(), &Options { quality: q, ..Options::default() }).unwrap();
        // 8 registers (0..=7) before the block at 8: Code(1) Temp(4) leave Level(2) to be the last that fits? 1+4+2 = 7, Total(4) does not
        assert!(g.cfg.quality_block.enabled);
        assert!(g.cfg.map.iter().all(|e| e.table != ModbusTable::Input || e.address + e.kind.registers() as i64 <= 8));
        assert!(g.skipped.iter().any(|s| s.reason.contains("table is full")), "{:?}", g.skipped);
        let yaml = render_yaml(&g);
        assert!(yaml.contains("quality_block: {enabled: true, table: input, address: 8}"), "{yaml}");
        let csv = render_csv(&g);
        assert!(csv.lines().nth(1).unwrap().ends_with(",input,8,0"), "{csv}");
    }

    #[test]
    fn an_empty_selection_is_an_empty_valid_map() {
        let g = generate(&[], &Options::default()).unwrap();
        assert!(g.cfg.map.is_empty());
        assert!(render_yaml(&g).ends_with("map: []\n"));
    }
}
