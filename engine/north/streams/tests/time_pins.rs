//! What the time filters of a template write and what the windows of the clock begin at, pinned while the engine still used
//! chrono (D-785, #80). The formats of `date` are part of the configuration of a node: every one keeps its text, and one that
//! was refused stays refused. `OPENTAG_BLESS=1` writes the expected file again after a change that is meant.

use std::fmt::Write as _;
use std::path::Path;

use opentag_core::config::streams::ContentType;
use opentag_streams::derived::calendar::Calendar;
use opentag_streams::template::Template;
use serde_json::{json, Value as Json};

fn render(template: &str, at: &Json) -> String {
    let compiled = match Template::compile(template, ContentType::Text) {
        Ok(t) => t,
        Err(e) => return format!("refused: {e}"),
    };
    match compiled.render(&json!({ "at": at }), 10_000) {
        Ok(r) => r.text,
        Err(e) => format!("failed: {e}"),
    }
}

fn pinned(name: &str, got: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/time_pins").join(name);
    if std::env::var_os("OPENTAG_BLESS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, got).unwrap();
    }
    let want = std::fs::read_to_string(&path).unwrap();
    for (n, (got, want)) in got.lines().zip(want.lines()).enumerate() {
        assert_eq!(got, want, "{name}, line {}", n + 1);
    }
    assert_eq!(got.lines().count(), want.lines().count(), "{name}");
}

fn instants() -> Vec<Json> {
    vec![
        json!(0),
        json!(-1),
        json!("2026-11-16T10:15:00Z"),
        json!("2026-11-16T10:15:00.123456789+05:30"),
        json!("2026-11-16T10:15:00.120Z"),
        json!("2026-11-16T10:15:00.000120Z"),
        json!("2024-02-29T00:05:09.007Z"),
        json!("2024-12-30T12:00:00Z"),
        json!("2027-01-01T13:00:00Z"),
        json!("2023-01-01T23:59:59.999999Z"),
        json!("2016-12-31T23:59:60.5Z"),
        json!("0000-01-01T00:00:00Z"),
        json!("0099-07-04T01:02:03Z"),
        json!("9999-12-31T23:59:59Z"),
        json!(253_402_300_800_000i64),
        json!(-62_167_219_200_001i64),
        json!(8_210_266_876_799_999i64),
        json!(8_210_266_876_800_000i64),
        json!(1.5),
        json!("2026-11-16"),
        json!(true),
    ]
}

#[test]
fn the_time_filters_write_the_same_text() {
    let mut out = String::new();
    for at in instants() {
        writeln!(out, "{at} iso {}", render("{{at | iso}}", &at)).unwrap();
        writeln!(out, "{at} epoch_ms {}", render("{{at | epoch_ms}}", &at)).unwrap();
        for zone in ["UTC", "Europe/Berlin", "Asia/Calcutta", "America/St_Johns", "Africa/Monrovia", "Mars/Base"] {
            if at != json!(8_210_266_876_799_999i64) {
                // the local time of the last moment of all was a panic
                writeln!(out, "{at} local {zone} {}", render(&format!("{{{{at | local \"{zone}\"}}}}"), &at)).unwrap();
            }
        }
    }
    // an offset with seconds is written to the nearest minute
    for at in ["1900-01-01T00:00:00Z", "1971-06-01T00:00:00Z"] {
        for zone in ["Africa/Monrovia", "Europe/Amsterdam", "Asia/Kolkata"] {
            writeln!(out, "{at} local {zone} {}", render(&format!("{{{{at | local \"{zone}\"}}}}"), &json!(at)))
                .unwrap();
        }
    }
    pinned("filters.txt", &out);
}

#[test]
fn every_format_of_the_date_filter_writes_the_same_text() {
    let mut formats: Vec<String> = Vec::new();
    // every letter and sign as a specifier, alone and with each modifier
    for c in (b'!'..=b'~').map(char::from).filter(|c| !matches!(c, '"' | '\\')) {
        for modifier in ["", "-", "_", "0", "#", ":", "::", ":::", ".", ".3", ".6", ".9", ".4", "3", "6", "9"] {
            formats.push(format!("%{modifier}{c}"));
        }
    }
    let written = [
        "",
        "%",
        "a%",
        "%-",
        "%.",
        "%.3",
        "%3",
        "%:",
        "% Y",
        "%é",
        "é %Y ü",
        "  %Y\t%m  ",
        "%Y-%m-%dT%H:%M:%S%.fZ",
        "%Y-%m-%d %H:%M:%S%.6f %z",
        "%A, %d %B %Y",
        "Shift %-I %p, week %V of %G",
        "%%Y",
        "%%%Y",
        "%Y%Y",
        "no specifier",
    ];
    formats.extend(written.iter().map(|f| f.to_string()));
    let mut out = String::new();
    let mut refused = Vec::new();
    for format in &formats {
        let template = format!("{{{{at | date \"{format}\"}}}}");
        if let Err(e) = Template::compile(&template, ContentType::Text) {
            assert!(e.message.ends_with("is not a date format (strftime)"), "{e}");
            refused.push(format.as_str());
            continue;
        }
        let shown: Vec<String> = instants().iter().take(17).map(|at| render(&template, at)).collect();
        if shown.iter().all(|s| s == &shown[0]) {
            writeln!(out, "{format:?} {:?}", shown[0]).unwrap();
        } else {
            writeln!(out, "{format:?} {shown:?}").unwrap();
        }
    }
    for some in refused.chunks(16) {
        writeln!(out, "refused {some:?}").unwrap();
    }
    pinned("formats.txt", &out);
}

/// The begins of windows around the changes of the clock, in seconds since 1970.
#[test]
fn the_windows_of_the_clock_begin_at_the_same_moments() {
    const MIN: i64 = 60_000;
    const HOUR: i64 = 60 * MIN;
    const DAY: i64 = 24 * HOUR;
    let spans = [MIN, 15 * MIN, HOUR, 4 * HOUR, 8 * HOUR, DAY, 7 * DAY];
    let zones = ["UTC", "Europe/Berlin", "America/New_York", "Australia/Lord_Howe", "Asia/Kathmandu", "Pacific/Apia"];
    // 2011-12-30 (Apia leaves a day out), and the changes of 2026 of Berlin, New York and Lord Howe; far and early times
    let around = [
        1_325_239_200_000i64,
        1_774_746_000_000,
        1_772_953_200_000,
        1_775_314_800_000,
        1_791_041_400_000,
        1_792_890_000_000,
        1_793_512_800_000,
        -1,
        4_118_083_200_000,
        281_474_976_710_655,
        i64::MAX / 2,
    ];
    let mut out = String::new();
    for zone in zones {
        for span in spans {
            let calendar = Calendar::new(zone.parse().unwrap(), span);
            for middle in around {
                let begins: Vec<i64> = [-DAY, -2 * HOUR, -HOUR, -1, 0, 1, HOUR / 2, HOUR, 2 * HOUR, DAY]
                    .iter()
                    .map(|d| calendar.start_of(middle + d))
                    .collect();
                writeln!(out, "{zone} {span} {middle} {begins:?}").unwrap();
            }
        }
    }
    pinned("windows.txt", &out);
}
