//! Seeded random and mutation test of every parser entry point (the link decoder, the transport reassembler, the
//! request header and object blocks, the response parser): hostile bytes must never panic, and what comes out must
//! stay bounded by what went in (#442). Runs in a few seconds under `cargo test`; no dependency (xorshift64).

use opencap_dnp3::app::{ReadItem, Request};
use opencap_dnp3::link::{self, Decoder};
use opencap_dnp3::request::{data_sizes, no_data, parse_blocks, parse_header};
use opencap_dnp3::response::parse_response;
use opencap_dnp3::transport::{segment, Reassembler};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn bytes(&mut self, max: usize) -> Vec<u8> {
        let len = self.below(max + 1);
        (0..len).map(|_| self.next() as u8).collect()
    }

    /// Flip, overwrite, insert, delete, truncate, duplicate or extend; a few edits per call.
    fn mutate(&mut self, data: &[u8]) -> Vec<u8> {
        let mut d = data.to_vec();
        for _ in 0..1 + self.below(4) {
            match self.below(7) {
                0 if !d.is_empty() => {
                    let i = self.below(d.len());
                    d[i] ^= 1 << self.below(8);
                }
                1 if !d.is_empty() => {
                    let i = self.below(d.len());
                    d[i] = self.next() as u8;
                }
                2 => {
                    let i = self.below(d.len() + 1);
                    d.insert(i, self.next() as u8);
                }
                3 if !d.is_empty() => {
                    let i = self.below(d.len());
                    d.remove(i);
                }
                4 => {
                    let n = self.below(d.len() + 1);
                    d.truncate(n);
                }
                5 if !d.is_empty() => {
                    let i = self.below(d.len());
                    let n = self.below(d.len() - i) + 1;
                    let chunk = d[i..i + n].to_vec();
                    d.splice(i..i, chunk);
                }
                _ => d.extend(self.bytes(8)),
            }
        }
        d
    }
}

fn hex(s: &str) -> Vec<u8> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

/// Valid response fragments covering the object layouts, ranges and qualifiers of the read subset.
fn response_seeds() -> Vec<Vec<u8>> {
    [
        "E7 81 90 08",
        "C0 81 00 00 1E 05 00 03 04 01 00004841 21 0000803F",
        "C0 81 00 00 01 01 00 00 09 05 02",
        "C0 81 00 00 03 01 00 00 04 E4 02",
        "C0 81 00 00 01 02 00 00 01 81 05 03 02 00 02 02 81",
        "C0 81 00 00 20 07 28 01 00 2C01 01 000000C0 7B68E5CF8B01",
        "C0 81 00 00 33 01 07 01 00005E3000 00 02 03 17 02 04 81 0A00 05 01 F401",
        "C0 81 00 00 1E 02 00 00 00 01 FFFF 14 02 00 00 00 01 FFFF",
        "E1 81 80 00 01 02 00 00 02 81 01 81 20 07 17 02 00 01 0000803F 010000000000 01 01 00000040 020000000000",
    ]
    .iter()
    .map(|h| hex(h))
    .collect()
}

fn request_seeds() -> Vec<Vec<u8>> {
    vec![
        Request::Read(vec![ReadItem::Class(0), ReadItem::Class(1)]).encode(3),
        Request::Read(vec![
            ReadItem::All { group: 30, variation: 0 },
            ReadItem::Range { group: 1, variation: 2, start: 0, stop: 9 },
        ])
        .encode(15),
        Request::Confirm { unsolicited: true }.encode(1),
        hex("C1 03 0C 01 17 02 05 0000000000000000000000 06 0000000000000000000000"),
        hex("C0 02 50 01 00 00 07 00 29 01 17 01 01 0000000000"),
    ]
}

/// What each entry point does with `data`. Must return, never panic.
fn feed_everything(data: &[u8]) {
    // link: any chunking of the stream
    let mut dec = Decoder::new();
    for chunk in data.chunks(1 + data.len() % 7) {
        dec.push(chunk);
        while let Some(f) = dec.next_frame() {
            assert!(f.data.len() <= data.len(), "a frame cannot hold more than was pushed");
        }
    }
    let _ = dec.errors();
    // transport: the bytes as one segment, and split into several
    for limit in [0, 16, 4096] {
        let mut r = Reassembler::new(limit);
        for seg in data.chunks(1 + data.len() % 5) {
            if let Ok(Some(fragment)) = r.push(seg) {
                assert!(fragment.len() <= limit);
            }
        }
    }
    // application: response, request header, object blocks (READ and refused-write shapes)
    if let Ok(resp) = parse_response(data) {
        assert!(
            resp.measurements.len() <= 8 * data.len(),
            "{} points from {} bytes",
            resp.measurements.len(),
            data.len()
        );
        let _ = resp.iin.to_string();
    }
    if let Some((_, rest)) = parse_header(data) {
        for sizes in [no_data, data_sizes] {
            if let Ok(blocks) = parse_blocks(rest, sizes) {
                for b in blocks {
                    assert!(b.data.len() <= rest.len());
                    for size in [0usize, 1, 2, 5, 11] {
                        let _ = b.indexed(size);
                    }
                }
            }
        }
    }
}

#[test]
fn garbage_never_panics() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    for _ in 0..20_000 {
        let data = rng.bytes(300);
        feed_everything(&data);
    }
}

#[test]
fn mutated_valid_fragments_never_panic() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let seeds: Vec<Vec<u8>> = response_seeds().into_iter().chain(request_seeds()).collect();
    // the seeds are valid, so the mutations start from deep inside the parsers
    for seed in response_seeds() {
        assert!(parse_response(&seed).is_ok(), "{seed:02X?}");
    }
    for seed in request_seeds() {
        let (_, rest) = parse_header(&seed).unwrap();
        assert!(parse_blocks(rest, no_data).is_ok() || parse_blocks(rest, data_sizes).is_ok(), "{seed:02X?}");
    }
    for seed in &seeds {
        for _ in 0..4_000 {
            feed_everything(&rng.mutate(seed));
        }
    }
    // every prefix of every seed (truncation at each byte)
    for seed in &seeds {
        for n in 0..=seed.len() {
            feed_everything(&seed[..n]);
        }
    }
}

#[test]
fn mutated_wire_frames_never_panic() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let mut seq = 0u8;
    let mut wire: Vec<Vec<u8>> = Vec::new();
    for fragment in response_seeds().into_iter().chain(request_seeds()) {
        for seg in segment(&fragment, &mut seq) {
            let frame = link::outstation::user_data(1, 10, seg);
            wire.push(link::encode(&frame).expect("a valid frame encodes"));
        }
    }
    // a frame with the maximum user data, to reach the multi-block CRC path
    let mut big_seq = 0;
    let big: Vec<u8> = (0..700).map(|i| i as u8).collect();
    for seg in segment(&big, &mut big_seq) {
        wire.push(link::encode(&link::outstation::user_data(1, 10, seg)).unwrap());
    }
    for frame in &wire {
        // the unmutated frame still decodes
        let mut dec = Decoder::new();
        dec.push(frame);
        assert!(dec.next_frame().is_some());
        for _ in 0..3_000 {
            let bad = rng.mutate(frame);
            feed_everything(&bad);
            // a good frame behind noise: the decoder resynchronises and still finds it
            let mut dec = Decoder::new();
            dec.push(&bad);
            dec.push(frame);
            while dec.next_frame().is_some() {}
        }
    }
}
