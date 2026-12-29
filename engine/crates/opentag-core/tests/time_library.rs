//! What time is made of (D-785, #80): one library, in one crate, with the zones compiled in.

use std::process::Command;

use opentag_core::time::{Timestamp, Zone};
use opentag_testkit::guard::Packages;

#[test]
fn no_crate_depends_on_chrono_itself_and_only_core_on_jiff() {
    let packages = Packages::read();
    for unmaintained in ["chrono", "chrono-tz"] {
        assert!(packages.that_name(unmaintained).is_empty(), "{unmaintained}: {:?}", packages.that_name(unmaintained));
    }
    assert_eq!(packages.that_name("jiff"), ["opentag-core"], "the others use opentag_core::time");
}

/// The test starts itself again with a time zone database of the computer that is empty.
#[test]
fn a_zone_needs_nothing_of_the_computer() {
    const EMPTY: &str = "OPENTAG_TEST_EMPTY_ZONEINFO";
    if std::env::var_os(EMPTY).is_none() {
        let folder = std::env::temp_dir().join(format!("opentag-no-zones-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let again = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "a_zone_needs_nothing_of_the_computer", "--nocapture"])
            .env(EMPTY, "1")
            .env("TZDIR", &folder)
            .env("TZ", "Nowhere/Nothing")
            .output()
            .unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&again.stdout), String::from_utf8_lossy(&again.stderr));
        assert!(again.status.success() && said.contains("1 passed"), "{said}");
        return;
    }
    for name in include_str!("time_pins/zones.txt").split_whitespace() {
        assert!(name.parse::<Zone>().is_ok(), "{name}");
    }
    let at = Timestamp::utc(2026, 7, 1, 12, 0, 0).unwrap();
    for (name, offset) in [("Europe/Berlin", 7200), ("Asia/Calcutta", 19_800), ("Pacific/Chatham", 45_900)] {
        assert_eq!(name.parse::<Zone>().unwrap().offset(at), offset, "{name}");
    }
}
