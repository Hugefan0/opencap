//! The formats of the `date` filter of a template: strftime with the signs that chrono 0.4 had. They are part of the
//! configuration of a node, so the signs, their widths and what is refused stay as they were (D-785). `jiff` has most of
//! them, some with another meaning (`%f`, `%c`, `%x`).

use super::{push, push_digits, push_fraction, Civil, Timestamp, SECOND_NS};

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

#[derive(Clone, Copy, PartialEq)]
enum Pad {
    None,
    Space,
    Zero,
}

impl Timestamp {
    /// The time in UTC in a strftime format; `None` for a format with a sign that does not exist.
    pub fn strftime(self, format: &str) -> Option<String> {
        let mut out = String::with_capacity(format.len() * 2);
        write(&mut out, self, &self.civil(), format)?;
        Some(out)
    }
}

/// `n` in at least `width` places, a minus being one of them.
fn padded(out: &mut String, n: i64, width: usize, pad: Pad) {
    match pad {
        Pad::None => push(out, format_args!("{n}")),
        Pad::Space => push(out, format_args!("{n:width$}")),
        Pad::Zero => push(out, format_args!("{n:0width$}")),
    }
}

/// Four digits, and a sign outside the years 0 to 9999.
fn year(out: &mut String, year: i32, pad: Pad) {
    match (year, pad) {
        (0..=9999, _) => padded(out, year.into(), 4, pad),
        (_, Pad::None) => push(out, format_args!("{year:+}")),
        (_, Pad::Space) => push(out, format_args!("{year:+5}")),
        (_, Pad::Zero) => push(out, format_args!("{year:+05}")),
    }
}

/// The century in two characters. From the year 10000 on they are no longer digits, as it always was.
fn century(out: &mut String, year: i32, pad: Pad) {
    let n = year.div_euclid(100) as u8;
    match (n / 10, pad) {
        (0, Pad::None) => {}
        (0, Pad::Space) => out.push(' '),
        (tens, _) => out.push(char::from(b'0' + tens)),
    }
    out.push(char::from(b'0' + n % 10));
}

fn write(out: &mut String, t: Timestamp, c: &Civil, format: &str) -> Option<()> {
    let mut rest = format;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let asked = match rest.as_bytes().first()? {
            b'-' => Some(Pad::None),
            b'_' => Some(Pad::Space),
            b'0' => Some(Pad::Zero),
            _ => None,
        };
        if asked.is_some() {
            rest = &rest[1..];
        }
        let sign = rest.chars().next()?;
        rest = &rest[sign.len_utf8()..];
        if !number(out, t, c, sign, asked) {
            // only a number can be padded in another way
            if asked.is_some() {
                return None;
            }
            rest = text(out, t, c, sign, rest)?;
        }
    }
    out.push_str(rest);
    Some(())
}

/// Writes the number that `sign` stands for. False when it stands for none.
fn number(out: &mut String, t: Timestamp, c: &Civil, sign: char, asked: Option<Pad>) -> bool {
    let (date, years) = c.date();
    let zero = asked.unwrap_or(Pad::Zero);
    let space = asked.unwrap_or(Pad::Space);
    let hour_12 = (c.hour + 11) % 12 + 1;
    let day_of_year = i64::from(date.day_of_year());
    // the week of the year; the days before the first `first` (1 is Monday) are in week 0
    let week = |first: i64| (day_of_year + 6 - (i64::from(c.weekday()) - first).rem_euclid(7)) / 7;
    let iso = date.iso_week_date();
    let iso_year = i32::from(iso.year()) + years;
    let (n, width, pad): (i64, usize, Pad) = match sign {
        'Y' => {
            year(out, c.year, zero);
            return true;
        }
        'G' => {
            year(out, iso_year, zero);
            return true;
        }
        'C' => {
            century(out, c.year, zero);
            return true;
        }
        'y' => (c.year.rem_euclid(100).into(), 2, zero),
        'g' => (iso_year.rem_euclid(100).into(), 2, zero),
        'm' => (c.month.into(), 2, zero),
        'd' => (c.day.into(), 2, zero),
        'e' => (c.day.into(), 2, space),
        'H' => (c.hour.into(), 2, zero),
        'k' => (c.hour.into(), 2, space),
        'I' => (hour_12.into(), 2, zero),
        'l' => (hour_12.into(), 2, space),
        'M' => (c.minute.into(), 2, zero),
        'S' => (c.shown_second().into(), 2, zero),
        'U' => (week(7), 2, zero),
        'W' => (week(1), 2, zero),
        'V' => (iso.week().into(), 2, zero),
        'j' => (day_of_year, 3, zero),
        'f' => ((c.nanos % SECOND_NS).into(), 9, zero),
        'q' => (c.month.div_ceil(3).into(), 1, Pad::None),
        'u' => (c.weekday().into(), 1, Pad::None),
        'w' => ((c.weekday() % 7).into(), 1, Pad::None),
        's' => (t.unix_secs(), 9, asked.unwrap_or(Pad::None)),
        _ => return false,
    };
    padded(out, n, width, pad);
    true
}

/// Writes what is not a number and returns what follows: a sign can have more than one character.
fn text<'a>(out: &mut String, t: Timestamp, c: &Civil, sign: char, rest: &'a str) -> Option<&'a str> {
    let day = DAYS[usize::from(c.weekday()) - 1];
    let month = MONTHS[usize::from(c.month) - 1];
    let mut same_as = |format: &str| write(out, t, c, format).map(|()| rest);
    let whole = match sign {
        '%' => "%",
        'n' => "\n",
        't' => "\t",
        'A' => day,
        'a' => &day[..3],
        'B' => month,
        'b' | 'h' => &month[..3],
        'p' => ["AM", "PM"][usize::from(c.hour / 12)],
        'P' => ["am", "pm"][usize::from(c.hour / 12)],
        'Z' => "UTC",
        'z' => "+0000",
        'D' | 'x' => return same_as("%m/%d/%y"),
        'F' => return same_as("%Y-%m-%d"),
        'R' => return same_as("%H:%M"),
        'T' | 'X' => return same_as("%H:%M:%S"),
        'r' => return same_as("%I:%M:%S %p"),
        'v' => return same_as("%e-%b-%Y"),
        'c' => return same_as("%a %b %e %H:%M:%S %Y"),
        '+' => return same_as("%Y-%m-%dT%H:%M:%S%.f+00:00"),
        ':' => {
            let forms = [("::z", "+00"), (":z", "+00:00:00"), ("z", "+00:00")];
            let (after, shown) = forms.iter().find_map(|(sign, shown)| Some((rest.strip_prefix(sign)?, shown)))?;
            out.push_str(shown);
            return Some(after);
        }
        '.' => {
            let nanos = c.nanos % SECOND_NS;
            if let Some(after) = rest.strip_prefix('f') {
                match nanos {
                    0 => {}
                    n if n % 1_000_000 == 0 => push_fraction(out, n, 3),
                    n if n % 1000 == 0 => push_fraction(out, n, 6),
                    n => push_fraction(out, n, 9),
                }
                return Some(after);
            }
            let digits = rest.chars().next().filter(|d| matches!(d, '3' | '6' | '9'))?;
            push_fraction(out, nanos, digits as usize - '0' as usize);
            return rest[1..].strip_prefix('f');
        }
        '3' | '6' | '9' => {
            push_digits(out, c.nanos % SECOND_NS, sign as usize - '0' as usize);
            return rest.strip_prefix('f');
        }
        _ => return None,
    };
    out.push_str(whole);
    Some(rest)
}
