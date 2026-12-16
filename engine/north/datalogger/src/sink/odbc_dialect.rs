//! What differs between databases for the ODBC destination (`docs/spec/data-logger.md` section 1a): the types of the
//! columns, the quoting of names, the statement that makes a missing table, and how a value is written so that the
//! database takes it. Pure text: nothing here needs an ODBC driver, so it is tested everywhere; the writer that uses it is
//! in `odbc.rs` (feature `odbc`).
//!
//! Every value goes to the driver as text. Where a database would not convert a text parameter by itself (PostgreSQL,
//! for a time) the statement says how (`CAST(? AS ...)`), as the PostgreSQL destination does.

use std::borrow::Cow;

use opencap_core::config::logger::{OdbcDialect, OdbcTextEncoding, STATE_TABLE};

use crate::record::{ColType, Record};

/// A text column of a dialect without an unbounded text type holds this many bytes at most.
const BOUNDED_TEXT: usize = 4000;
/// The type of the `writer` column of the state table, a key: bounded in every dialect.
const WRITER_LEN: usize = 190;

/// The dialect for the name a driver gives its database (`SQL_DBMS_NAME`).
pub fn detect(dbms_name: &str) -> OdbcDialect {
    let n = dbms_name.to_ascii_lowercase();
    if n.contains("postgres") {
        OdbcDialect::Postgres
    } else if n.contains("microsoft sql server") || n.contains("sql server") {
        OdbcDialect::Sqlserver
    } else if n.contains("mysql") || n.contains("mariadb") {
        OdbcDialect::Mysql
    } else if n.contains("oracle") {
        OdbcDialect::Oracle
    } else if n.contains("sqlite") {
        OdbcDialect::Sqlite
    } else {
        OdbcDialect::Generic
    }
}

/// `name` in the quotes of the dialect, a quote inside it doubled. Names are checked when the configuration loads and
/// a queued record is still not trusted.
pub fn quote(d: OdbcDialect, name: &str) -> String {
    let q = if d == OdbcDialect::Mysql { '`' } else { '"' };
    let doubled: String = name.chars().flat_map(|c| if c == q { vec![c, c] } else { vec![c] }).collect();
    format!("{q}{doubled}{q}")
}

/// `schema.table` or `table`, each part quoted.
pub fn quote_table(d: OdbcDialect, table: &str) -> String {
    table.split('.').map(|p| quote(d, p)).collect::<Vec<_>>().join(".")
}

fn big(d: OdbcDialect) -> &'static str {
    match d {
        OdbcDialect::Oracle => "number(19)",
        OdbcDialect::Sqlite => "INTEGER",
        _ => "bigint",
    }
}

/// The type of a column.
pub fn sql_type(d: OdbcDialect, kind: ColType) -> &'static str {
    use OdbcDialect as D;
    match (d, kind) {
        (D::Sqlite, ColType::Time | ColType::Text | ColType::Numeric) => "TEXT",
        (D::Sqlite, ColType::Float) => "REAL",
        (D::Sqlite, ColType::Bool | ColType::Int) => "INTEGER",
        (D::Postgres, ColType::Time) => "timestamptz",
        (D::Postgres, ColType::Text) => "text",
        (D::Postgres, ColType::Float) => "double precision",
        (D::Postgres, ColType::Bool) => "boolean",
        (D::Postgres, ColType::Numeric) => "numeric(20,0)",
        (D::Sqlserver, ColType::Time) => "datetime2(6)",
        (D::Sqlserver, ColType::Text) => "nvarchar(max)",
        (D::Sqlserver, ColType::Float) => "float",
        (D::Sqlserver, ColType::Bool) => "bit",
        (D::Sqlserver, ColType::Numeric) => "decimal(20,0)",
        (D::Mysql, ColType::Time) => "datetime(6)",
        (D::Mysql, ColType::Text) => "longtext",
        (D::Mysql, ColType::Float) => "double",
        (D::Mysql, ColType::Bool) => "tinyint(1)",
        (D::Mysql, ColType::Numeric) => "decimal(20,0)",
        (D::Oracle, ColType::Time) => "timestamp(6)",
        (D::Oracle, ColType::Text) => "varchar2(4000)",
        (D::Oracle, ColType::Float) => "binary_double",
        (D::Oracle, ColType::Bool) => "number(1)",
        (D::Oracle, ColType::Numeric) => "number(20)",
        // `Auto` is resolved when the connection is made; it never gets here, and if it did the ANSI types are right
        (D::Generic | D::Auto, ColType::Time) => "timestamp",
        (D::Generic | D::Auto, ColType::Text) => "varchar(4000)",
        (D::Generic | D::Auto, ColType::Float) => "double precision",
        (D::Generic | D::Auto, ColType::Bool) => "smallint",
        (D::Generic | D::Auto, ColType::Numeric) => "decimal(20,0)",
        (_, ColType::Int) => big(d),
    }
}

/// The most bytes a text cell may have; a dialect whose text type is bounded refuses a longer one as a refused row
/// instead of failing the write in a way that is retried for ever.
pub fn max_text_bytes(d: OdbcDialect) -> Option<usize> {
    matches!(d, OdbcDialect::Oracle | OdbcDialect::Generic | OdbcDialect::Auto).then_some(BOUNDED_TEXT)
}

/// How a table is made when it is missing.
#[derive(Debug, PartialEq, Eq)]
pub enum Create {
    /// One statement that does nothing when the table exists.
    IfMissing(String),
    /// A database without that statement: look first (the probe fails with SQLSTATE 42S02 when there is no table),
    /// then make it.
    Probe { probe: String, create: String },
}

fn table_ddl(d: OdbcDialect, table: &str, columns: &str) -> Create {
    let qualified = quote_table(d, table);
    match d {
        OdbcDialect::Postgres | OdbcDialect::Mysql | OdbcDialect::Sqlite => {
            Create::IfMissing(format!("CREATE TABLE IF NOT EXISTS {qualified} ({columns})"))
        }
        OdbcDialect::Sqlserver => {
            let literal = qualified.replace('\'', "''");
            Create::IfMissing(format!("IF OBJECT_ID(N'{literal}', N'U') IS NULL CREATE TABLE {qualified} ({columns})"))
        }
        OdbcDialect::Oracle | OdbcDialect::Generic | OdbcDialect::Auto => Create::Probe {
            probe: format!("SELECT * FROM {qualified} WHERE 1 = 0"),
            create: format!("CREATE TABLE {qualified} ({columns})"),
        },
    }
}

/// The statement that makes the table of a record.
pub fn create_table(d: OdbcDialect, r: &Record) -> Create {
    let columns: Vec<String> =
        r.columns.iter().map(|c| format!("{} {}", quote(d, &c.name), sql_type(d, c.kind))).collect();
    table_ddl(d, &r.table, &columns.join(", "))
}

/// The statement that makes the table in which the destination keeps the last outbox row it wrote.
pub fn create_state(d: OdbcDialect) -> Create {
    let key = match d {
        OdbcDialect::Sqlserver => format!("nvarchar({WRITER_LEN})"),
        OdbcDialect::Oracle => format!("varchar2({WRITER_LEN})"),
        OdbcDialect::Postgres | OdbcDialect::Sqlite => "text".to_string(),
        _ => format!("varchar({WRITER_LEN})"),
    };
    table_ddl(
        d,
        STATE_TABLE,
        &format!("{} {key} PRIMARY KEY, {} {} NOT NULL", quote(d, "writer"), quote(d, "last_id"), big(d)),
    )
}

pub fn select_state(d: OdbcDialect) -> String {
    format!("SELECT {} FROM {} WHERE {} = ?", quote(d, "last_id"), quote(d, STATE_TABLE), quote(d, "writer"))
}

pub fn insert_state(d: OdbcDialect) -> String {
    format!("INSERT INTO {} ({}, {}) VALUES (?, ?)", quote(d, STATE_TABLE), quote(d, "writer"), quote(d, "last_id"))
}

pub fn update_state(d: OdbcDialect) -> String {
    format!("UPDATE {} SET {} = ? WHERE {} = ?", quote(d, STATE_TABLE), quote(d, "last_id"), quote(d, "writer"))
}

/// The placeholder of a column in an INSERT.
fn placeholder(d: OdbcDialect, kind: ColType) -> &'static str {
    use OdbcDialect as D;
    match (d, kind) {
        (D::Postgres, ColType::Time) => "CAST(? AS timestamptz)",
        (D::Postgres, ColType::Float) => "CAST(? AS double precision)",
        (D::Postgres, ColType::Bool) => "CAST(? AS boolean)",
        (D::Postgres, ColType::Int) => "CAST(? AS bigint)",
        (D::Postgres, ColType::Numeric) => "CAST(? AS numeric(20,0))",
        (D::Oracle, ColType::Time) => "TO_TIMESTAMP(?, 'YYYY-MM-DD HH24:MI:SS.FF6')",
        _ => "?",
    }
}

/// `INSERT INTO t (a, b) VALUES (?, ?)`, one row; the rows of a firing go through it as an array of parameters.
pub fn insert_sql(d: OdbcDialect, r: &Record) -> String {
    let names: Vec<String> = r.columns.iter().map(|c| quote(d, &c.name)).collect();
    let marks: Vec<&str> = r.columns.iter().map(|c| placeholder(d, c.kind)).collect();
    format!("INSERT INTO {} ({}) VALUES ({})", quote_table(d, &r.table), names.join(", "), marks.join(", "))
}

/// The text a cell is sent as. The record holds an ISO-8601 UTC time with microseconds and `Z`, and `true` or `false`.
pub fn value<'a>(d: OdbcDialect, kind: ColType, cell: &'a str) -> Cow<'a, str> {
    match kind {
        // SQLite keeps the time as text, as the SQLite destination does
        ColType::Time if d == OdbcDialect::Sqlite => Cow::Borrowed(cell),
        ColType::Time => {
            let plain = cell.trim_end_matches('Z').replace('T', " ");
            // a zone-aware column needs the zone, a plain one must not get it
            Cow::Owned(if d == OdbcDialect::Postgres { format!("{plain}+00") } else { plain })
        }
        ColType::Bool => Cow::Borrowed(if cell == "true" { "1" } else { "0" }),
        _ => Cow::Borrowed(cell),
    }
}

/// The rows themselves are refused, trying again cannot help: SQLSTATE class 22 (data) or 23 (constraint). A driver that
/// reports everything as `HY000` is told apart by its own error code: the SQLite driver gives the result code of SQLite
/// (CONSTRAINT 19, TOOBIG 18, MISMATCH 20, in the low byte of an extended code).
pub fn refuses_rows(d: OdbcDialect, sqlstate: &str, native: i32) -> bool {
    if sqlstate.starts_with("22") || sqlstate.starts_with("23") {
        return true;
    }
    d == OdbcDialect::Sqlite && sqlstate == "HY000" && matches!(native & 0xff, 18..=20)
}

/// Rows in one array insert when the node settings do not say. An ODBC driver may carry on past a parameter set that
/// failed and still report success, marking the failed sets only in a status array that odbc-api does not bind and
/// this crate cannot (no `unsafe`): the rows would be missing and the position would move on. The drivers of PostgreSQL
/// and SQLite are tested to fail the whole array; for every other database one row a statement is the only
/// safe default until the status array is read.
pub fn default_batch_rows(d: OdbcDialect) -> usize {
    match d {
        OdbcDialect::Postgres | OdbcDialect::Sqlite => 500,
        _ => 1,
    }
}

/// Whether text is sent as UTF-16. `auto`: on Windows, where a narrow value is read in the client's ANSI code page, and for
/// SQL Server, whose driver reads a narrow value in the locale (not UTF-8 in a container without one); elsewhere UTF-8,
/// which the PostgreSQL driver needs: it converts wide text with the C library's locale, and a process that never set
/// one fails on the first character beyond ASCII.
pub fn wide_text(d: OdbcDialect, encoding: OdbcTextEncoding) -> bool {
    match encoding {
        OdbcTextEncoding::Utf16 => true,
        OdbcTextEncoding::Utf8 => false,
        OdbcTextEncoding::Auto => cfg!(windows) || d == OdbcDialect::Sqlserver,
    }
}

/// Statements run once after connecting, to make the session read the text the node sends the way the node writes it.
pub fn session_setup(d: OdbcDialect) -> &'static [&'static str] {
    match d {
        // an implicit text-to-number conversion follows NLS_NUMERIC_CHARACTERS: with a comma for the decimal point
        // '12.5' is ORA-01722 (SQLSTATE 22018, a "refused" firing) on a session of a German locale
        OdbcDialect::Oracle => &["ALTER SESSION SET NLS_NUMERIC_CHARACTERS = '.,'"],
        _ => &[],
    }
}

/// SQLSTATE of a table that is not there (ODBC 3).
pub const NO_TABLE: &str = "42S02";

/// What deletes the rows of a table older than a cutoff (`retain_days`).
#[derive(Debug, PartialEq, Eq)]
pub struct PruneSql {
    /// One statement with one `?`: the cutoff, as [`cutoff`] writes it.
    pub sql: String,
    /// At most the chunk of rows is deleted per run, so the statement is run again until it deletes none; `false`: the
    /// dialect has no way to say so and one run deletes all of them.
    pub bounded: bool,
}

/// The placeholder of the cutoff in a DELETE: the same conversion as the column gets when it is written, spelled out so
/// that no driver has to guess how a text compares with a time.
fn cutoff_placeholder(d: OdbcDialect) -> &'static str {
    use OdbcDialect as D;
    match d {
        D::Postgres => "CAST(? AS timestamptz)",
        D::Sqlserver => "CAST(? AS datetime2(6))",
        D::Mysql => "CAST(? AS DATETIME(6))",
        D::Oracle => "TO_TIMESTAMP(?, 'YYYY-MM-DD HH24:MI:SS.FF6')",
        D::Generic | D::Auto => "CAST(? AS timestamp)",
        // the time is ISO-8601 text there, and so is the cutoff
        D::Sqlite => "?",
    }
}

/// `DELETE` of the rows of `table` whose `time_column` is older than the cutoff, at most `chunk` rows at a time where the
/// dialect can say so (`LIMIT`, `TOP`, `ROWNUM`; PostgreSQL and SQLite through a subselect of the row's own address).
pub fn prune_sql(d: OdbcDialect, table: &str, time_column: &str, chunk: i64) -> PruneSql {
    use OdbcDialect as D;
    let (t, c, cut) = (quote_table(d, table), quote(d, time_column), cutoff_placeholder(d));
    let (sql, bounded) = match d {
        D::Postgres => {
            (format!("DELETE FROM {t} WHERE ctid IN (SELECT ctid FROM {t} WHERE {c} < {cut} LIMIT {chunk})"), true)
        }
        D::Sqlite => {
            (format!("DELETE FROM {t} WHERE rowid IN (SELECT rowid FROM {t} WHERE {c} < {cut} LIMIT {chunk})"), true)
        }
        D::Mysql => (format!("DELETE FROM {t} WHERE {c} < {cut} LIMIT {chunk}"), true),
        D::Sqlserver => (format!("DELETE TOP ({chunk}) FROM {t} WHERE {c} < {cut}"), true),
        D::Oracle => (format!("DELETE FROM {t} WHERE {c} < {cut} AND ROWNUM <= {chunk}"), true),
        D::Generic | D::Auto => (format!("DELETE FROM {t} WHERE {c} < {cut}"), false),
    };
    PruneSql { sql, bounded }
}

/// The text the cutoff is sent as: a time in the form the column takes (see [`value`]).
pub fn cutoff(d: OdbcDialect, at: chrono::DateTime<chrono::Utc>) -> String {
    value(d, ColType::Time, &crate::group::time_cell(at)).into_owned()
}

/// A statement that failed because there is no such table or column (yet): nothing to prune. The SQLSTATE is the one of
/// ODBC 3 or of the server (`42P01`, `42703`), and a driver that reports everything as `HY000` is told by its words.
pub fn nothing_to_prune(sqlstate: Option<&str>, message: &str) -> bool {
    if matches!(sqlstate, Some("42S02" | "42S22" | "42P01" | "42703")) {
        return true;
    }
    let m = message.to_ascii_lowercase();
    sqlstate == Some("HY000") && (m.contains("no such table") || m.contains("no such column"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Column;
    use OdbcDialect as D;

    fn record() -> Record {
        Record {
            group: "g".into(),
            table: "plant.tanks".into(),
            create: true,
            columns: vec![
                Column::new("time", ColType::Time),
                Column::new("odd\"name", ColType::Numeric),
                Column::new("on", ColType::Bool),
            ],
            rows: vec![],
        }
    }

    #[test]
    fn names_are_quoted_for_the_dialect_and_a_quote_in_a_name_is_doubled() {
        assert_eq!(quote_table(D::Postgres, "plant.tanks"), r#""plant"."tanks""#);
        assert_eq!(quote(D::Postgres, "odd\"name"), r#""odd""name""#);
        assert_eq!(quote(D::Mysql, "odd`name"), "`odd``name`");
        assert_eq!(quote(D::Mysql, "a\"b"), "`a\"b`");
    }

    #[test]
    fn the_dialect_is_found_from_the_name_of_the_database() {
        for (name, want) in [
            ("PostgreSQL", D::Postgres),
            ("Microsoft SQL Server", D::Sqlserver),
            ("MySQL", D::Mysql),
            ("MariaDB", D::Mysql),
            ("Oracle", D::Oracle),
            ("SQLite", D::Sqlite),
            ("SQLite3", D::Sqlite),
            ("ACCESS", D::Generic),
        ] {
            assert_eq!(detect(name), want, "{name}");
        }
    }

    #[test]
    fn tables_are_made_the_way_the_database_allows() {
        let r = record();
        assert_eq!(
            create_table(D::Postgres, &r),
            Create::IfMissing(
                r#"CREATE TABLE IF NOT EXISTS "plant"."tanks" ("time" timestamptz, "odd""name" numeric(20,0), "on" boolean)"#
                    .into()
            )
        );
        let Create::IfMissing(sql) = create_table(D::Sqlserver, &r) else { panic!("one statement") };
        assert!(sql.starts_with(r#"IF OBJECT_ID(N'"plant"."tanks"', N'U') IS NULL CREATE TABLE"#), "{sql}");
        assert!(sql.contains("datetime2(6)") && sql.contains("bit"), "{sql}");
        let Create::Probe { probe, create } = create_table(D::Oracle, &r) else { panic!("probe") };
        assert_eq!(probe, r#"SELECT * FROM "plant"."tanks" WHERE 1 = 0"#);
        assert!(create.starts_with("CREATE TABLE ") && create.contains("number(20)"), "{create}");
        let Create::IfMissing(sql) = create_table(D::Mysql, &r) else { panic!("one statement") };
        assert!(sql.contains("`plant`.`tanks`") && sql.contains("datetime(6)"), "{sql}");
    }

    #[test]
    fn the_state_table_has_a_bounded_key_everywhere() {
        let Create::IfMissing(sql) = create_state(D::Postgres) else { panic!() };
        assert_eq!(
            sql,
            r#"CREATE TABLE IF NOT EXISTS "opencap_logger_state" ("writer" text PRIMARY KEY, "last_id" bigint NOT NULL)"#
        );
        let Create::IfMissing(sql) = create_state(D::Sqlserver) else { panic!() };
        assert!(sql.contains("nvarchar(190) PRIMARY KEY"), "{sql}");
        let Create::Probe { create, .. } = create_state(D::Oracle) else { panic!() };
        assert!(create.contains("varchar2(190) PRIMARY KEY") && create.contains("number(19) NOT NULL"), "{create}");
        assert_eq!(select_state(D::Mysql), "SELECT `last_id` FROM `opencap_logger_state` WHERE `writer` = ?");
    }

    #[test]
    fn inserts_cast_where_the_database_will_not() {
        let r = record();
        assert_eq!(
            insert_sql(D::Postgres, &r),
            r#"INSERT INTO "plant"."tanks" ("time", "odd""name", "on") VALUES (CAST(? AS timestamptz), CAST(? AS numeric(20,0)), CAST(? AS boolean))"#
        );
        assert_eq!(
            insert_sql(D::Sqlserver, &r),
            r#"INSERT INTO "plant"."tanks" ("time", "odd""name", "on") VALUES (?, ?, ?)"#
        );
        assert!(insert_sql(D::Oracle, &r).contains("TO_TIMESTAMP(?, 'YYYY-MM-DD HH24:MI:SS.FF6')"));
    }

    #[test]
    fn values_are_sent_in_the_form_the_column_takes() {
        let t = "2026-12-03T10:00:00.123456Z";
        assert_eq!(value(D::Postgres, ColType::Time, t), "2026-12-03 10:00:00.123456+00");
        assert_eq!(value(D::Sqlserver, ColType::Time, t), "2026-12-03 10:00:00.123456");
        assert_eq!(value(D::Mysql, ColType::Time, t), "2026-12-03 10:00:00.123456");
        assert_eq!(value(D::Sqlite, ColType::Time, t), t);
        assert_eq!(value(D::Sqlserver, ColType::Bool, "true"), "1");
        assert_eq!(value(D::Postgres, ColType::Bool, "false"), "0");
        assert_eq!(value(D::Oracle, ColType::Numeric, "18446744073709551615"), "18446744073709551615");
    }

    #[test]
    fn arrays_are_long_only_where_the_driver_is_known_to_fail_the_whole_array() {
        assert_eq!((default_batch_rows(D::Postgres), default_batch_rows(D::Sqlite)), (500, 500));
        for d in [D::Sqlserver, D::Mysql, D::Oracle, D::Generic, D::Auto] {
            assert_eq!(default_batch_rows(d), 1, "{d:?}");
        }
    }

    #[test]
    fn text_is_utf16_where_a_narrow_value_is_read_in_a_code_page_or_locale() {
        use OdbcTextEncoding as E;
        assert!(wide_text(D::Sqlserver, E::Auto) && wide_text(D::Postgres, E::Utf16));
        assert!(!wide_text(D::Postgres, E::Utf8) && !wide_text(D::Sqlserver, E::Utf8));
        assert_eq!(wide_text(D::Postgres, E::Auto), cfg!(windows));
    }

    #[test]
    fn an_oracle_session_is_set_to_a_dot_for_the_decimal_point() {
        assert_eq!(session_setup(D::Oracle), ["ALTER SESSION SET NLS_NUMERIC_CHARACTERS = '.,'"]);
        assert!(session_setup(D::Postgres).is_empty() && session_setup(D::Sqlserver).is_empty());
    }

    #[test]
    fn old_rows_are_deleted_in_chunks_where_the_dialect_can_say_so() {
        let at = chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 9, 4, 10, 0, 0).unwrap();
        for (d, want, bounded) in [
            (
                D::Postgres,
                r#"DELETE FROM "plant"."tanks" WHERE ctid IN (SELECT ctid FROM "plant"."tanks" WHERE "ts" < CAST(? AS timestamptz) LIMIT 10000)"#,
                true,
            ),
            (
                D::Sqlite,
                r#"DELETE FROM "plant"."tanks" WHERE rowid IN (SELECT rowid FROM "plant"."tanks" WHERE "ts" < ? LIMIT 10000)"#,
                true,
            ),
            (D::Mysql, "DELETE FROM `plant`.`tanks` WHERE `ts` < CAST(? AS DATETIME(6)) LIMIT 10000", true),
            (D::Sqlserver, r#"DELETE TOP (10000) FROM "plant"."tanks" WHERE "ts" < CAST(? AS datetime2(6))"#, true),
            (
                D::Oracle,
                r#"DELETE FROM "plant"."tanks" WHERE "ts" < TO_TIMESTAMP(?, 'YYYY-MM-DD HH24:MI:SS.FF6') AND ROWNUM <= 10000"#,
                true,
            ),
            (D::Generic, r#"DELETE FROM "plant"."tanks" WHERE "ts" < CAST(? AS timestamp)"#, false),
        ] {
            let p = prune_sql(d, "plant.tanks", "ts", 10_000);
            assert_eq!((p.sql.as_str(), p.bounded), (want, bounded), "{d:?}");
            // one placeholder, the cutoff, and nothing a name could add to the statement
            assert_eq!(p.sql.matches('?').count(), 1, "{d:?}");
        }
        assert_eq!(prune_sql(D::Postgres, "t", "a\"b", 5).sql.matches("\"a\"\"b\"").count(), 2, "names are quoted");
        // the cutoff is written the way a time is written into the column
        assert_eq!(cutoff(D::Postgres, at), "2026-09-04 10:00:00.000000+00");
        assert_eq!(cutoff(D::Sqlserver, at), "2026-09-04 10:00:00.000000");
        assert_eq!(cutoff(D::Sqlite, at), "2026-09-04T10:00:00.000000Z");
    }

    #[test]
    fn a_missing_table_or_column_is_nothing_to_prune_and_any_other_error_is_not() {
        for (state, message) in [
            (Some("42S02"), "Base table or view not found"),
            (Some("42S22"), "Column not found"),
            (Some("42P01"), "relation does not exist"),
            (Some("HY000"), "no such table: tanks"),
            (Some("HY000"), "No such column: ts"),
        ] {
            assert!(nothing_to_prune(state, message), "{state:?} {message}");
        }
        for (state, message) in [
            (Some("08S01"), "communication link failure"),
            (Some("28000"), "login failed"),
            (Some("HY000"), "database is locked"),
            (Some("42000"), "syntax error"),
            (None, "no such table: x"),
        ] {
            assert!(!nothing_to_prune(state, message), "{state:?} {message}");
        }
    }

    #[test]
    fn bounded_text_is_known_and_rows_are_refused_by_class() {
        assert_eq!(max_text_bytes(D::Oracle), Some(4000));
        assert_eq!(max_text_bytes(D::Postgres), None);
        assert!(refuses_rows(D::Postgres, "23505", 7) && refuses_rows(D::Postgres, "22P02", 7));
        assert!(refuses_rows(D::Sqlserver, "23000", 547) && refuses_rows(D::Sqlserver, "22001", 8152));
        for state in ["42S02", "08001", "HY000", "40001", "28000", "HYT00"] {
            assert!(!refuses_rows(D::Postgres, state, 19), "{state}");
        }
        // SQLite's driver says HY000 for a constraint, with the SQLite result code (275 is CHECK, 19 plus 1 << 8)
        assert!(refuses_rows(D::Sqlite, "HY000", 19) && refuses_rows(D::Sqlite, "HY000", 275));
        assert!(!refuses_rows(D::Sqlite, "HY000", 5), "SQLITE_BUSY is a wait, not a refusal");
        assert!(!refuses_rows(D::Sqlite, "HY000", 1), "a SQL error is not a refusal");
    }
}
