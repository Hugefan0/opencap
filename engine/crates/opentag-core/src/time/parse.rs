//! Reading a time. The two grammars are the ones the engine had with chrono 0.4 (D-785): what a configuration, a state file or
//! a client was allowed to write is still read, and nothing more. `jiff` reads much more in both (no seconds, no colons,
//! `CET` as UTC).

use super::{Civil, Span, Timestamp, SECOND_NS};

/// Why a text is no time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("premature end of input")]
    TooShort,
    #[error("trailing input")]
    TooLong,
    #[error("input contains invalid characters")]
    Invalid,
    #[error("input is out of range")]
    OutOfRange,
}

use ParseError::{Invalid, OutOfRange, TooLong, TooShort};

/// The number that `digits` spells.
fn number(digits: &[u8]) -> Result<u32, ParseError> {
    digits.iter().try_fold(0, |n, d| if d.is_ascii_digit() { Ok(n * 10 + u32::from(d - b'0')) } else { Err(Invalid) })
}

/// Takes the first two bytes, which must be digits.
fn two(rest: &mut &[u8]) -> Result<u8, ParseError> {
    let (digits, after) = rest.split_at_checked(2).ok_or(TooShort)?;
    let n = number(digits)?;
    *rest = after;
    Ok(n as u8)
}

fn byte(rest: &mut &[u8], want: u8) -> Result<(), ParseError> {
    match rest.split_first() {
        Some((b, after)) if *b == want => {
            *rest = after;
            Ok(())
        }
        Some(_) => Err(Invalid),
        None => Err(TooShort),
    }
}

/// `+05:30` or, without a colon, `+0530`, in seconds.
fn offset(rest: &mut &[u8], colon: bool) -> Result<i64, ParseError> {
    let sign = match rest.split_first() {
        Some((b'+', after)) => {
            *rest = after;
            1
        }
        Some((b'-', after)) => {
            *rest = after;
            -1
        }
        // RFC 3339 also has the minus sign of typography
        Some(_) if colon && rest.starts_with("\u{2212}".as_bytes()) => {
            *rest = &rest["\u{2212}".len()..];
            -1
        }
        Some(_) => return Err(Invalid),
        None => return Err(TooShort),
    };
    let hours = two(rest)?;
    if colon {
        byte(rest, b':')?;
    }
    let minutes = two(rest)?;
    if minutes > 59 {
        return Err(OutOfRange);
    }
    Ok(sign * (i64::from(hours) * 3600 + i64::from(minutes) * 60))
}

/// The moment of a local time `offset` seconds ahead of UTC. The second 60 is a leap second, in any minute.
fn moment(
    date: (i32, u8, u8),
    (hour, minute, second): (u8, u8, u8),
    nanos: u32,
    offset: i64,
) -> Result<Timestamp, ParseError> {
    let (second, nanos) = if second == 60 { (59, nanos + SECOND_NS) } else { (second, nanos) };
    let local = Civil::new(date, (hour, minute, second), nanos).ok_or(OutOfRange)?.as_utc();
    if offset.abs() >= 86_400 {
        return Err(OutOfRange);
    }
    // the offset is whole minutes: a leap second stays one
    let whole = Timestamp::exact(local.secs, 0) - Span::from_secs(offset);
    Ok(Timestamp::exact(whole.secs, local.nanos()))
}

pub(super) fn rfc3339(text: &str) -> Result<Timestamp, ParseError> {
    let (head, mut rest) = text.as_bytes().split_at_checked(19).ok_or(TooShort)?;
    let field = |from: usize| number(&head[from..from + 2]).map(|n| n as u8);
    let sign = |at: usize, wanted: &[u8]| if wanted.contains(&head[at]) { Ok(()) } else { Err(Invalid) };
    let year = number(&head[..4])? as i32;
    sign(4, b"-")?;
    let month = field(5)?;
    sign(7, b"-")?;
    let date = (year, month, field(8)?);
    Civil::new(date, (0, 0, 0), 0).ok_or(OutOfRange)?;
    sign(10, b"Tt ")?;
    let hour = field(11)?;
    sign(13, b":")?;
    let minute = field(14)?;
    sign(16, b":")?;
    let time = (hour, minute, field(17)?);
    let mut nanos = 0;
    if let Some(fraction) = rest.strip_prefix(b".") {
        let length = fraction.iter().take_while(|b| b.is_ascii_digit()).count();
        if length == 0 {
            return Err(if fraction.is_empty() { TooShort } else { Invalid });
        }
        // the digits after the ninth are cut off
        let known = length.min(9);
        nanos = number(&fraction[..known])? * 10u32.pow(9 - known as u32);
        rest = &fraction[length..];
    }
    if time.0 > 23 || time.1 > 59 || time.2 > 60 {
        return Err(OutOfRange);
    }
    let offset = match rest.split_first() {
        Some((b'Z' | b'z', after)) => {
            rest = after;
            0
        }
        _ => offset(&mut rest, true)?,
    };
    if !rest.is_empty() {
        return Err(TooLong);
    }
    moment(date, time, nanos, offset)
}

const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];

/// Which of `names` a text begins with, from 1.
fn name(rest: &mut &str, names: &[&str]) -> Option<u8> {
    let head = rest.get(..3)?;
    let at = names.iter().position(|n| head.eq_ignore_ascii_case(n))?;
    *rest = &rest[3..];
    Some(at as u8 + 1)
}

/// Takes one space or more.
fn space(rest: &mut &str) -> Result<(), ParseError> {
    let after = rest.trim_start();
    if after.len() == rest.len() {
        return Err(if rest.is_empty() { TooShort } else { Invalid });
    }
    *rest = after;
    Ok(())
}

/// Takes the digits a text begins with, at most `most`.
fn digits<'a>(rest: &mut &'a str, least: usize, most: usize) -> Result<&'a [u8], ParseError> {
    let length = rest.bytes().take(most).take_while(u8::is_ascii_digit).count();
    if length < least {
        return Err(if rest.len() < least { TooShort } else { Invalid });
    }
    let (digits, after) = rest.split_at(length);
    *rest = after;
    Ok(digits.as_bytes())
}

/// Takes a comment in brackets, which may hold others.
fn comment(text: &str) -> Option<&str> {
    let text = text.trim_start();
    let (mut depth, mut escaped) = (0u32, false);
    for (i, b) in text.bytes().enumerate() {
        match b {
            _ if escaped => escaped = false,
            b'(' => depth += 1,
            _ if depth == 0 => return None,
            b'\\' => escaped = true,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[i + 1..]);
                }
            }
            _ => {}
        }
    }
    None
}

/// The zone of RFC 2822: an offset, or one of the old names. The letters of the military mean UTC, as the RFC says; any other
/// name is refused, not taken for UTC.
fn header_zone(rest: &mut &str) -> Result<i64, ParseError> {
    let length = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
    if length == 0 {
        let mut bytes = rest.as_bytes();
        let offset = offset(&mut bytes, false)?;
        *rest = &rest[rest.len() - bytes.len()..];
        return Ok(offset);
    }
    let (zone, after) = rest.split_at(length);
    *rest = after;
    let hours = match zone.to_ascii_lowercase().as_str() {
        "gmt" | "ut" => 0,
        "edt" => -4,
        "est" | "cdt" => -5,
        "cst" | "mdt" => -6,
        "mst" | "pdt" => -7,
        "pst" => -8,
        letter if letter.len() == 1 && letter != "j" => 0,
        _ => return Err(Invalid),
    };
    Ok(hours * 3600)
}

pub(super) fn rfc2822(text: &str) -> Result<Timestamp, ParseError> {
    let mut rest = text.trim_start();
    let weekday = name(&mut rest, &WEEKDAYS);
    if weekday.is_some() {
        rest = rest.strip_prefix(',').ok_or(Invalid)?.trim_start();
    }
    let day = number(digits(&mut rest, 1, 2)?)? as u8;
    space(&mut rest)?;
    let month = name(&mut rest, &MONTHS).ok_or(Invalid)?;
    space(&mut rest)?;
    let year = digits(&mut rest, 2, usize::MAX)?;
    let length = year.len();
    // more digits than any year has, zeros in front apart
    let year = std::str::from_utf8(year).ok().and_then(|y| y.parse::<i32>().ok()).ok_or(OutOfRange)?;
    let year = match (length, year) {
        (2, 0..=49) => year + 2000,
        (2 | 3, _) => year + 1900,
        _ => year,
    };
    space(&mut rest)?;
    let hour = number(digits(&mut rest, 2, 2)?)? as u8;
    rest = rest.trim_start().strip_prefix(':').ok_or(Invalid)?.trim_start();
    let minute = number(digits(&mut rest, 2, 2)?)? as u8;
    let mut second = 0;
    if let Some(after) = rest.trim_start().strip_prefix(':') {
        rest = after;
        second = number(digits(&mut rest, 2, 2)?)? as u8;
    }
    space(&mut rest)?;
    let offset = header_zone(&mut rest)?;
    while let Some(after) = comment(rest) {
        rest = after;
    }
    if !rest.is_empty() {
        return Err(TooLong);
    }
    let date = (year, month, day);
    let named = Civil::new(date, (0, 0, 0), 0).ok_or(OutOfRange)?;
    if weekday.is_some_and(|w| w != named.weekday()) {
        return Err(Invalid);
    }
    moment(date, (hour, minute, second), 0, offset)
}
