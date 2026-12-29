//! The time column of the data logger, pinned while the engine still used chrono (D-785): the files and tables of existing
//! installations are searched and pruned by this text.

use opentag_core::config::logger::OdbcDialect;
use opentag_core::dtypes::parse_date;
use opentag_datalogger::group::time_cell;
use opentag_datalogger::sink::odbc_dialect::cutoff;

#[test]
fn a_time_cell_has_six_digits_that_are_cut_off() {
    for (at, want) in [
        ("1970-01-01T00:00:00Z", "1970-01-01T00:00:00.000000Z"),
        ("1969-12-31T23:59:59.9999999Z", "1969-12-31T23:59:59.999999Z"),
        ("2026-12-03T10:00:00.0000009Z", "2026-12-03T10:00:00.000000Z"),
        ("2026-12-03T10:00:00.123456789+05:30", "2026-12-03T04:30:00.123456Z"),
        ("2016-12-31T23:59:60.25Z", "2016-12-31T23:59:60.250000Z"),
        ("0000-01-01T00:00:00Z", "0000-01-01T00:00:00.000000Z"),
        ("9999-12-31T23:59:59.999999Z", "9999-12-31T23:59:59.999999Z"),
        ("9999-12-31T23:59:59-00:01", "+10000-01-01T00:00:59.000000Z"),
    ] {
        assert_eq!(time_cell(parse_date(at).unwrap()), want, "{at}");
    }
}

#[test]
fn the_cutoff_of_a_retention_has_the_form_of_its_database() {
    let at = parse_date("2026-09-04T10:00:00.1234567Z").unwrap();
    for (dialect, want) in [
        (OdbcDialect::Sqlserver, "2026-09-04 10:00:00.123456"),
        (OdbcDialect::Mysql, "2026-09-04 10:00:00.123456"),
        (OdbcDialect::Postgres, "2026-09-04 10:00:00.123456+00"),
        (OdbcDialect::Oracle, "2026-09-04 10:00:00.123456"),
        (OdbcDialect::Generic, "2026-09-04 10:00:00.123456"),
    ] {
        assert_eq!(cutoff(dialect, at), want, "{dialect:?}");
    }
}
