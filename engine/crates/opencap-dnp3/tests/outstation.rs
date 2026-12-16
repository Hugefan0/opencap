//! The outstation side of the codec: CRC, the link frames an outstation sends, requests as an outstation reads them,
//! and the response objects it builds. The expected bytes are worked out from the layouts of IEEE 1815 (and a bit-by-bit
//! CRC written in this file), not from the encoder under test; the decoder of the master side is then made to read what
//! the encoder wrote.

use opencap_dnp3::crc::crc16;
use opencap_dnp3::encode::{
    self, echo_controls, encode_object, flagged_variation, fragment, has_flags, object_size, pack_bits, saturates,
    time_delay_fine, Builder, Control, Iin, Reading, RESPONSE,
};
use opencap_dnp3::link::{self, outstation, secondary, Decoder};
use opencap_dnp3::request::{self, function, no_data, parse_blocks, parse_header, BlockError, Range, Size};
use opencap_dnp3::response::{parse_response, PointKind, PointValue};

fn hex(s: &str) -> Vec<u8> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

/// CRC-16/DNP bit by bit: polynomial 0x3D65 reflected (0xA6BC), init 0, final XOR 0xFFFF. No table, so a mistake in
/// the table of `opencap_dnp3::crc` cannot hide.
fn crc_bitwise(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc ^= u16::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xA6BC } else { crc >> 1 };
        }
    }
    !crc
}

#[test]
fn the_table_crc_is_the_bitwise_crc_for_every_length_and_byte() {
    assert_eq!(crc_bitwise(b"123456789"), 0xEA82);
    let mut data = Vec::new();
    for i in 0..300u32 {
        data.push((i.wrapping_mul(2654435761) >> 13) as u8);
        assert_eq!(crc16(&data), crc_bitwise(&data), "{} bytes", data.len());
    }
    for b in 0..=255u8 {
        assert_eq!(crc16(&[b]), crc_bitwise(&[b]));
    }
}

#[test]
fn an_outstation_replies_with_dir_clear_and_the_addresses_swapped() {
    let wire = |f: &link::Frame| link::encode(f).unwrap();
    assert_eq!(wire(&outstation::reply(1, 10, secondary::ACK)), hex("05 64 05 00 01 00 0A 00 2E DD"));
    assert_eq!(wire(&outstation::reply(1, 10, secondary::LINK_STATUS)), hex("05 64 05 0B 01 00 0A 00 6D ED"));
    assert_eq!(wire(&outstation::reply(1, 10, secondary::NOT_SUPPORTED)), hex("05 64 05 0F 01 00 0A 00 75 61"));
    // a response as UNCONFIRMED_USER_DATA: PRM set, DIR clear, function 4 -> 0x44
    let data = outstation::user_data(1, 10, hex("C0 C0 81 80 00"));
    assert_eq!(data.control, 0x44);
    assert_eq!(wire(&data), hex("05 64 0A 44 01 00 0A 00 6E 25 C0 C0 81 80 00 B3 F3"));
}

#[test]
fn what_an_outstation_sends_decodes_as_a_frame_from_the_outstation() {
    let f = outstation::user_data(3, 4, (0..100).collect());
    let mut dec = Decoder::new();
    dec.push(&link::encode(&f).unwrap());
    let got = dec.next_frame().unwrap();
    assert_eq!(got, f);
    assert!(!got.from_master() && got.is_primary() && got.function() == link::primary::UNCONFIRMED_USER_DATA);
}

#[test]
fn a_request_header_gives_fir_fin_con_uns_sequence_and_function() {
    let request = hex("C7 01 3C 02 06");
    let (h, rest) = parse_header(&request).unwrap();
    assert_eq!((h.fir, h.fin, h.con, h.uns, h.seq, h.function), (true, true, false, false, 7, function::READ));
    assert_eq!(rest, hex("3C 02 06").as_slice());
    let (h, _) = parse_header(&hex("F3 00")).unwrap();
    assert_eq!((h.con, h.uns, h.seq, h.function), (true, true, 3, function::CONFIRM));
    assert!(parse_header(&hex("C0")).is_none() && parse_header(&[]).is_none());
}

#[test]
fn the_function_names_and_the_no_response_functions() {
    assert_eq!(function::name(function::DIRECT_OPERATE_NR), "DIRECT_OPERATE_NR");
    assert_eq!(function::name(0x81), "RESPONSE");
    assert_eq!(function::name(99), "UNKNOWN");
    let silent: Vec<u8> = (0..=33u8).filter(|f| function::is_no_response(*f)).collect();
    assert_eq!(silent, vec![6, 8, 10, 12, 33]);
}

#[test]
fn an_integrity_poll_is_four_class_blocks() {
    let blocks_bytes = hex("3C 02 06 3C 03 06 3C 04 06 3C 01 06");
    let blocks = parse_blocks(&blocks_bytes, no_data).unwrap();
    let got: Vec<(u8, u8, Range)> = blocks.iter().map(|b| (b.group, b.variation, b.range)).collect();
    assert_eq!(got, vec![(60, 2, Range::All), (60, 3, Range::All), (60, 4, Range::All), (60, 1, Range::All)]);
}

#[test]
fn ranges_counts_and_index_lists_of_a_read() {
    let blocks_bytes = hex("1E 00 00 02 09  1E 05 01 00 01 01 02  14 00 07 0A  1E 00 28 02 00 07 00 09 00");
    let blocks = parse_blocks(&blocks_bytes, no_data).unwrap();
    assert_eq!(blocks[0].range, Range::StartStop { start: 2, stop: 9 });
    assert_eq!(blocks[1].range, Range::StartStop { start: 0x0100, stop: 0x0201 });
    assert_eq!((blocks[2].group, blocks[2].variation, blocks[2].range), (20, 0, Range::Count(10)));
    assert_eq!(blocks[3].range, Range::Prefixed { prefix: 2, count: 2 });
    assert_eq!(blocks[3].indexed(0).iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![7, 9]);
    assert_eq!(blocks.len(), 4);
}

#[test]
fn a_crob_is_found_with_its_index_and_cannot_be_mistaken_for_anything_else() {
    // g12v1, qualifier 0x17, one object at index 5: control code 0x41, count 1, on 1000 ms, off 0 ms, status 0
    let data = hex("0C 01 17 01 05 41 01 E8 03 00 00 00 00 00 00 00");
    let blocks = parse_blocks(&data, request::data_sizes).unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].range, Range::Prefixed { prefix: 1, count: 1 });
    let items = blocks[0].indexed(11);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].0, 5);
    assert_eq!(items[0].1, hex("41 01 E8 03 00 00 00 00 00 00 00").as_slice());
}

#[test]
fn an_object_of_unknown_size_stops_the_parse_where_nothing_after_it_can_be_found() {
    assert_eq!(
        parse_blocks(&hex("46 01 07 01 00 00 00 00"), request::data_sizes),
        Err(BlockError::UnknownObject { group: 70, variation: 1 })
    );
    // the same bytes in a READ: the headers of a read carry no data, any group is a header
    assert!(parse_blocks(&hex("46 01 06"), no_data).is_ok());
}

#[test]
fn hostile_counts_and_ranges_fail_without_allocating_or_panicking() {
    // with objects to carry (a WRITE or a control)
    for bytes in [
        "0C 01 17",                         // no count
        "0C 01 17 FF 05 41",                // 255 objects announced, one octet follows
        "0C 01 39 FF FF FF FF 01 00 00 00", // a four-octet count
        "0C 01 00 10 00",                   // start 16, stop 0
        "50 01 01 00 00 FF FF",             // g80v1 bits of 65536 points, no data
        "0C 01 4B 00",                      // an object-size prefix: not decoded
        "0C 01 05 00 00",                   // an absolute address range
        "0C 01 17 01 05 41",                // an object cut short
    ] {
        assert!(parse_blocks(&hex(bytes), request::data_sizes).is_err(), "{bytes}");
    }
    // the headers of a READ
    for bytes in ["1E 01 00 10 00", "1E 01 4B 00", "1E 01 05 00 00", "3C", "3C 02", "1E 01 17"] {
        assert!(parse_blocks(&hex(bytes), no_data).is_err(), "{bytes}");
    }
    // a range of four billion points of a READ is a header, not four billion objects
    let r_bytes = hex("1E 01 02 00 00 00 00 FF FF FF FF");
    let r = parse_blocks(&r_bytes, no_data).unwrap();
    assert_eq!(r[0].range, Range::StartStop { start: 0, stop: u32::MAX });
    assert_eq!(parse_blocks(&hex("50 01 01 00 00 FF FF"), request::data_sizes), Err(BlockError::Truncated));
    assert_eq!(parse_blocks(&hex("3C"), no_data), Err(BlockError::Truncated));
    assert_eq!(
        parse_blocks(&hex("0C 01 00 10 00"), request::data_sizes),
        Err(BlockError::BadRange { group: 12, variation: 1 })
    );
}

#[test]
fn clearing_the_restart_bit_is_a_one_bit_write() {
    // g80v1, start 7, stop 7, one octet of bits: 0
    let b_bytes = hex("50 01 00 07 07 00");
    let b = parse_blocks(&b_bytes, request::data_sizes).unwrap();
    assert_eq!(
        (b[0].group, b[0].variation, b[0].range, b[0].data),
        (80, 1, Range::StartStop { start: 7, stop: 7 }, &[0u8][..])
    );
    assert_eq!(Size::Bits, request::data_sizes(80, 1).unwrap());
}

#[test]
fn the_response_header_carries_the_control_octet_and_both_iin_octets() {
    let c = Control { fir: true, fin: true, con: true, uns: false, seq: 7 };
    assert_eq!(c.octet(), 0xE7);
    let iin = Iin::DEVICE_RESTART.with(Iin::CLASS_1_EVENTS).with(Iin::NO_FUNC_CODE_SUPPORT);
    assert_eq!(iin.octets(), [0x82, 0x01]);
    assert_eq!(fragment(c, RESPONSE, iin, &[1, 2]), hex("E7 81 82 01 01 02"));
    assert!(iin.has(Iin::DEVICE_RESTART) && !iin.has(Iin::NEED_TIME));
    assert_eq!(Iin::class(2), Iin::CLASS_2_EVENTS);
    assert_eq!(Iin::class(0), Iin(0));
    assert_eq!(Iin::class(4), Iin(0));
    let r = parse_response(&fragment(c, RESPONSE, iin, &[])).unwrap();
    assert!(r.con && r.iin.device_restart() && r.iin.class_events(1) && r.iin.no_func_code());
}

#[test]
fn objects_have_the_layouts_of_the_standard() {
    let t = 1_700_000_000_000u64;
    let on = 0x01u8;
    let obj = |g, v, r, f| encode_object(g, v, r, f, t).unwrap();
    // binary: the state is bit 7 of the flags octet
    assert_eq!(obj(1, 2, Reading::State(true), on), hex("81"));
    assert_eq!(obj(1, 2, Reading::State(false), on | 0x04), hex("05"));
    assert_eq!(obj(2, 1, Reading::State(true), on), hex("81"));
    assert_eq!(obj(2, 2, Reading::State(true), on), hex("81 00 68 E5 CF 8B 01"));
    // analog: flags, then the value little endian
    assert_eq!(obj(30, 1, Reading::Analog(-2.0), on), hex("01 FE FF FF FF"));
    assert_eq!(obj(30, 2, Reading::Analog(300.0), on), hex("01 2C 01"));
    assert_eq!(obj(30, 3, Reading::Analog(7.0), on), hex("07 00 00 00"));
    assert_eq!(obj(30, 4, Reading::Analog(-1.0), on), hex("FF FF"));
    assert_eq!(obj(30, 5, Reading::Analog(12.5), on), hex("01 00 00 48 41"));
    assert_eq!(obj(30, 6, Reading::Analog(12.5), on), hex("01 00 00 00 00 00 00 29 40"));
    assert_eq!(obj(32, 3, Reading::Analog(-2.0), on), hex("01 FE FF FF FF 00 68 E5 CF 8B 01"));
    assert_eq!(obj(32, 7, Reading::Analog(-1.5), on), hex("01 00 00 C0 BF 00 68 E5 CF 8B 01"));
    assert_eq!(obj(32, 1, Reading::Analog(5.0), on), hex("01 05 00 00 00"));
    assert_eq!(obj(32, 4, Reading::Analog(5.0), on), hex("01 05 00 00 68 E5 CF 8B 01"));
    // counters
    assert_eq!(obj(20, 1, Reading::Count(0x0102_0304), on), hex("01 04 03 02 01"));
    assert_eq!(obj(20, 2, Reading::Count(0x0102), on), hex("01 02 01"));
    assert_eq!(obj(20, 5, Reading::Count(1), on), hex("01 00 00 00"));
    assert_eq!(obj(20, 6, Reading::Count(1), on), hex("01 00"));
    assert_eq!(obj(21, 1, Reading::Count(9), on), hex("01 09 00 00 00"));
    assert_eq!(obj(21, 5, Reading::Count(9), on), hex("01 09 00 00 00 00 68 E5 CF 8B 01"));
    assert_eq!(obj(21, 9, Reading::Count(9), on), hex("09 00 00 00"));
    assert_eq!(obj(22, 5, Reading::Count(9), on), hex("01 09 00 00 00 00 68 E5 CF 8B 01"));
}

#[test]
fn object_sizes_agree_with_what_is_encoded_and_the_flag_tables() {
    for (g, v) in [
        (1, 2),
        (2, 1),
        (2, 2),
        (20, 1),
        (20, 2),
        (20, 5),
        (20, 6),
        (21, 1),
        (21, 2),
        (21, 5),
        (21, 6),
        (21, 9),
        (21, 10),
        (22, 1),
        (22, 2),
        (22, 5),
        (22, 6),
        (30, 1),
        (30, 2),
        (30, 3),
        (30, 4),
        (30, 5),
        (30, 6),
        (32, 1),
        (32, 2),
        (32, 3),
        (32, 4),
        (32, 5),
        (32, 6),
        (32, 7),
        (32, 8),
    ] {
        let reading = match g {
            1 | 2 => Reading::State(true),
            20..=22 => Reading::Count(5),
            _ => Reading::Analog(5.0),
        };
        let bytes = encode_object(g, v, reading, 1, 0).unwrap_or_else(|| panic!("g{g}v{v}"));
        assert_eq!(bytes.len(), object_size(g, v).unwrap(), "g{g}v{v}");
    }
    assert_eq!(object_size(1, 1), None, "packed bits have no object size");
    assert!(encode::is_known(1, 1) && !encode::is_known(1, 3) && !encode::is_known(40, 1));
    // the variations without a flags octet, and the one that has it
    for (g, v, with) in [(1, 1, 2), (20, 5, 1), (20, 6, 2), (21, 9, 1), (21, 10, 2), (30, 3, 1), (30, 4, 2)] {
        assert!(!has_flags(g, v), "g{g}v{v}");
        assert_eq!(flagged_variation(g, v), with);
        assert!(has_flags(g, with));
    }
    assert_eq!(flagged_variation(30, 5), 5);
}

#[test]
fn a_reading_of_the_wrong_kind_is_not_encoded() {
    assert!(encode_object(30, 1, Reading::Count(1), 1, 0).is_none());
    assert!(encode_object(20, 1, Reading::Analog(1.0), 1, 0).is_none());
    assert!(encode_object(1, 2, Reading::Analog(1.0), 1, 0).is_none());
    assert!(encode_object(40, 1, Reading::Analog(1.0), 1, 0).is_none());
}

#[test]
fn a_value_beyond_its_variation_saturates_and_says_so() {
    assert!(saturates(30, 2, Reading::Analog(40000.0)) && saturates(30, 2, Reading::Analog(-40000.0)));
    assert!(!saturates(30, 2, Reading::Analog(32767.4)) && saturates(30, 2, Reading::Analog(32767.6)));
    assert!(saturates(30, 1, Reading::Analog(3.0e9)) && !saturates(30, 1, Reading::Analog(2.0e9)));
    assert!(saturates(30, 5, Reading::Analog(1.0e300)) && !saturates(30, 6, Reading::Analog(1.0e300)));
    assert!(saturates(20, 2, Reading::Count(70000)) && saturates(20, 1, Reading::Count(1 << 33)));
    assert!(!saturates(30, 1, Reading::Analog(f64::NAN)), "NaN is not over range: the caller makes it off-line");
    assert_eq!(encode_object(30, 2, Reading::Analog(40000.0), 1, 0).unwrap(), hex("01 FF 7F"));
    assert_eq!(encode_object(30, 2, Reading::Analog(-40000.0), 1, 0).unwrap(), hex("01 00 80"));
    assert_eq!(encode_object(30, 1, Reading::Analog(f64::NAN), 1, 0).unwrap(), hex("01 00 00 00 00"));
    assert_eq!(encode_object(20, 2, Reading::Count(70000), 1, 0).unwrap(), hex("01 FF FF"));
    assert_eq!(encode_object(30, 1, Reading::Analog(2.5), 1, 0).unwrap(), hex("01 03 00 00 00"), "rounded to nearest");
    // too big for a float32: the largest one, not infinity
    let f = encode_object(30, 5, Reading::Analog(1.0e300), 1, 0).unwrap();
    assert_eq!(f32::from_le_bytes([f[1], f[2], f[3], f[4]]), f32::MAX);
}

#[test]
fn bits_are_packed_least_significant_first() {
    assert_eq!(pack_bits(&[true, false, true, false, false, false, false, false, false, true]), hex("05 02"));
    assert_eq!(pack_bits(&[]), Vec::<u8>::new());
}

#[test]
fn a_run_of_points_has_one_header_with_start_and_stop() {
    let mut b = Builder::new(2048);
    let objects: Vec<u8> =
        [1u8, 2, 3].iter().flat_map(|n| encode_object(30, 3, Reading::Analog(f64::from(*n)), 1, 0).unwrap()).collect();
    b.range(30, 3, 4, 4, &objects);
    let parts = b.finish();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].objects, hex("1E 03 00 04 06 01 00 00 00 02 00 00 00 03 00 00 00"));
    // indices past 255 take the two-octet qualifier
    let mut b = Builder::new(2048);
    b.range(30, 3, 300, 4, &objects);
    assert_eq!(&b.finish()[0].objects[..7], hex("1E 03 01 2C 01 2E 01").as_slice());
    // packed bits
    let mut b = Builder::new(2048);
    b.packed(1, 1, 0, &[true, false, true]);
    assert_eq!(b.finish()[0].objects, hex("01 01 00 00 02 05"));
}

#[test]
fn events_have_an_index_in_front_of_each_object() {
    let mut b = Builder::new(2048);
    let one = encode_object(2, 2, Reading::State(true), 1, 1_700_000_000_000).unwrap();
    let two = encode_object(2, 2, Reading::State(false), 1, 1_700_000_000_000).unwrap();
    b.prefixed(2, 2, 7, &[3, 4], &[10, 11], &[one.clone(), two.clone()].concat());
    let parts = b.finish();
    assert_eq!(parts[0].tags, vec![10, 11]);
    assert_eq!(
        parts[0].objects,
        [hex("02 02 17 02 03"), one.clone(), hex("04"), two.clone()].concat(),
        "qualifier 0x17: a one-octet count and a one-octet index"
    );
    let mut b = Builder::new(2048);
    b.prefixed(2, 2, 7, &[3, 400], &[1, 2], &[one.clone(), two.clone()].concat());
    assert_eq!(&b.finish()[0].objects[..5], hex("02 02 28 02 00").as_slice(), "an index above 255: qualifier 0x28");
}

#[test]
fn a_long_run_continues_in_the_next_fragment_and_every_fragment_fits() {
    for max in [249usize, 250, 300, 2048] {
        let mut b = Builder::new(max);
        let objects: Vec<u8> =
            (0..500u32).flat_map(|n| encode_object(30, 1, Reading::Analog(f64::from(n)), 1, 0).unwrap()).collect();
        b.range(30, 1, 0, 5, &objects);
        let parts = b.finish();
        assert!(parts.len() > 1, "{max}");
        let mut next = 0u32;
        for (k, p) in parts.iter().enumerate() {
            assert!(encode::HEADER + p.objects.len() <= max, "fragment {k} of {max}: {} octets", p.objects.len());
            let r = parse_response(&fragment(
                Control { fir: k == 0, fin: k + 1 == parts.len(), con: false, uns: false, seq: 0 },
                RESPONSE,
                Iin(0),
                &p.objects,
            ))
            .unwrap();
            for m in &r.measurements {
                assert_eq!(m.index, next, "{max}: points in order, none lost or repeated");
                assert_eq!(m.value, PointValue::Int(next as i32));
                next += 1;
            }
        }
        assert_eq!(next, 500, "{max}");
    }
}

#[test]
fn a_run_that_crosses_index_255_is_cut_or_widened_but_never_wrong() {
    let mut b = Builder::new(2048);
    let objects: Vec<u8> =
        (0..20u32).flat_map(|n| encode_object(30, 3, Reading::Analog(f64::from(n)), 1, 0).unwrap()).collect();
    b.range(30, 3, 250, 4, &objects);
    let parts = b.finish();
    let r = parse_response(&fragment(
        Control { fir: true, fin: true, con: false, uns: false, seq: 0 },
        RESPONSE,
        Iin(0),
        &parts[0].objects,
    ))
    .unwrap();
    let got: Vec<u32> = r.measurements.iter().map(|m| m.index).collect();
    assert_eq!(got, (250..270).collect::<Vec<u32>>());
}

#[test]
fn packed_bits_and_events_are_cut_to_fit_too() {
    let mut b = Builder::new(249);
    let bits: Vec<bool> = (0..3000).map(|i| i % 3 == 0).collect();
    b.packed(1, 1, 0, &bits);
    let parts = b.finish();
    assert!(parts.len() > 1);
    let mut seen = 0usize;
    for p in &parts {
        assert!(encode::HEADER + p.objects.len() <= 249);
        let r = parse_response(&fragment(
            Control { fir: true, fin: true, con: false, uns: false, seq: 0 },
            RESPONSE,
            Iin(0),
            &p.objects,
        ))
        .unwrap();
        for m in &r.measurements {
            assert_eq!(m.index as usize, seen);
            assert_eq!(m.value, PointValue::Binary(seen % 3 == 0), "{seen}");
            seen += 1;
        }
    }
    assert_eq!(seen, 3000);

    let mut b = Builder::new(249);
    let one = encode_object(32, 3, Reading::Analog(1.0), 1, 1_700_000_000_000).unwrap();
    let indices: Vec<u32> = (0..100).collect();
    let tags: Vec<u64> = (0..100).collect();
    b.prefixed(32, 3, one.len(), &indices, &tags, &one.repeat(100));
    let parts = b.finish();
    assert!(parts.len() > 1);
    assert_eq!(parts.iter().map(|p| p.tags.len()).sum::<usize>(), 100);
    assert_eq!(parts.iter().flat_map(|p| p.tags.iter().copied()).collect::<Vec<_>>(), tags);
    for p in &parts {
        assert!(encode::HEADER + p.objects.len() <= 249);
    }
}

#[test]
fn an_object_that_cannot_fit_a_fragment_is_dropped_and_the_builder_does_not_loop() {
    // a fragment of 10 octets has room for 16 (the least the builder allows); an event of 15 octets with a two-octet index
    // and a five-octet header is 22
    let mut b = Builder::new(10);
    let big = encode_object(32, 8, Reading::Analog(1.0), 1, 1_700_000_000_000).unwrap();
    assert_eq!(big.len(), 15);
    b.prefixed(32, 8, 15, &[400], &[1], &big);
    b.range(30, 6, 0, 9, &[0u8; 9].repeat(3));
    b.packed(1, 1, 0, &[true; 400]);
    let parts = b.finish();
    assert!(parts.iter().all(|p| encode::HEADER + p.objects.len() <= 20), "{parts:?}");
}

#[test]
fn a_builder_with_nothing_in_it_makes_one_empty_fragment() {
    let b = Builder::new(2048);
    assert!(b.is_empty());
    let parts = b.finish();
    assert_eq!(parts.len(), 1);
    assert!(parts[0].objects.is_empty() && parts[0].tags.is_empty());
}

#[test]
fn what_the_encoder_writes_the_master_side_decoder_reads_back() {
    let t = 1_700_000_000_000u64;
    let mut b = Builder::new(2048);
    let s = |g, v, r, f| encode_object(g, v, r, f, t).unwrap();
    b.range(30, 5, 0, 5, &[s(30, 5, Reading::Analog(12.5), 1), s(30, 5, Reading::Analog(-3.25), 1 | 0x20)].concat());
    b.range(20, 1, 3, 5, &s(20, 1, Reading::Count(4_000_000_000), 1));
    b.packed(1, 1, 0, &[true, false]);
    b.prefixed(32, 3, 11, &[9], &[1], &s(32, 3, Reading::Analog(-7.0), 1));
    b.prefixed(2, 2, 7, &[2], &[2], &s(2, 2, Reading::State(true), 1));
    let parts = b.finish();
    let r = parse_response(&fragment(
        Control { fir: true, fin: true, con: false, uns: false, seq: 1 },
        RESPONSE,
        Iin(0),
        &parts[0].objects,
    ))
    .unwrap();
    type Seen = (PointKind, u32, PointValue, Option<u8>, bool, Option<u64>);
    let got: Vec<Seen> =
        r.measurements.iter().map(|m| (m.kind, m.index, m.value, m.flags, m.event, m.time.map(|t| t.ms))).collect();
    assert_eq!(
        got,
        vec![
            (PointKind::AnalogInput, 0, PointValue::Float(12.5), Some(1), false, None),
            (PointKind::AnalogInput, 1, PointValue::Float(-3.25), Some(0x21), false, None),
            (PointKind::Counter, 3, PointValue::Count(4_000_000_000), Some(1), false, None),
            (PointKind::BinaryInput, 0, PointValue::Binary(true), None, false, None),
            (PointKind::BinaryInput, 1, PointValue::Binary(false), None, false, None),
            (PointKind::AnalogInput, 9, PointValue::Int(-7), Some(1), true, Some(t)),
            (PointKind::BinaryInput, 2, PointValue::Binary(true), Some(1), true, Some(t)),
        ]
    );
}

#[test]
fn a_refused_control_is_echoed_with_status_not_supported() {
    // g12v1 at indices 5 and 6, 0x17; then g41v2 (16-bit analog output) at index 300, 0x28
    let request = hex("0C 01 17 02 05 41 01 E8 03 00 00 00 00 00 00 00 06 03 01 0A 00 00 00 14 00 00 00 00 \
                      29 02 28 01 00 2C 01 64 00 00");
    let blocks = parse_blocks(&request, request::data_sizes).unwrap();
    assert_eq!(blocks.len(), 2);
    let echo = echo_controls(&blocks, encode::control_status::NOT_SUPPORTED).unwrap();
    assert_eq!(
        echo,
        hex("0C 01 17 02 05 41 01 E8 03 00 00 00 00 00 00 04 06 03 01 0A 00 00 00 14 00 00 00 04 \
             29 02 28 01 00 2C 01 64 00 04")
    );
    assert_eq!(encode::control_status::NOT_SUPPORTED, 4);
    // g41v1, g41v3, g41v4 have their status octet in the last place of 5, 5 and 9 octets
    for (v, size) in [(1u8, 5usize), (3, 5), (4, 9)] {
        let mut req = vec![41, v, 0x17, 1, 0];
        req.extend(vec![0xAA; size - 1]);
        req.push(0);
        let blocks = parse_blocks(&req, request::data_sizes).unwrap();
        let echo = echo_controls(&blocks, 4).unwrap();
        assert_eq!(*echo.last().unwrap(), 4, "v{v}");
        assert_eq!(echo.len(), req.len());
        assert_eq!(&echo[..echo.len() - 1], &req[..req.len() - 1]);
    }
    // not a control, or no index prefix: nothing to echo
    let range_bytes = hex("0C 01 00 00 00 41 01 E8 03 00 00 00 00 00 00 00");
    let range = parse_blocks(&range_bytes, request::data_sizes).unwrap();
    assert!(echo_controls(&range, 4).is_none());
    let other_bytes = hex("32 01 07 01 00 00 00 00 00 00");
    let other = parse_blocks(&other_bytes, request::data_sizes).unwrap();
    assert!(echo_controls(&other, 4).is_none());
}

#[test]
fn a_time_delay_response_is_g52v2_with_one_count() {
    assert_eq!(time_delay_fine(0x0102), hex("34 02 07 01 02 01"));
}
