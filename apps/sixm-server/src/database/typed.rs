//! Only direct MySQL result columns get typed. SQLite expressions have no
//! declared type, even when they happen to evaluate to 0, 1 or timestamp text.
use super::{DatabaseResult, SqlValue};

pub(super) enum Cell {
    Plain(SqlValue),
    Flag(bool),
}

#[derive(Clone, Copy)]
pub(super) enum Declared {
    Plain,
    Flag,
    Utc,
}

impl Declared {
    pub(super) fn from_type(declaration: Option<&str>) -> Self {
        let Some(kind) = declaration else {
            return Self::Plain;
        };
        let normalized = kind
            .split_ascii_whitespace()
            .collect::<String>()
            .to_ascii_uppercase();
        match normalized.as_str() {
            "BOOLEAN" | "BOOL" | "TINYINT(1)" => Self::Flag,
            "DATETIME" | "TIMESTAMP" | "DATETIMETEXT" | "TIMESTAMPTEXT" => Self::Utc,
            _ => Self::Plain,
        }
    }

    pub(super) fn read(self, value: SqlValue) -> DatabaseResult<Cell> {
        match (self, value) {
            (_, SqlValue::Null) => Ok(Cell::Plain(SqlValue::Null)),
            (Self::Plain, v) => Ok(Cell::Plain(v)),
            (Self::Flag, SqlValue::Integer(n)) => Ok(Cell::Flag(n != 0)),
            (Self::Flag, _) => Err("expected an integer in a boolean column".into()),
            (Self::Utc, SqlValue::Text(text)) => {
                let ms =
                    utc_ms(&text).ok_or("expected a UTC timestamp YYYY-MM-DD HH:MM:SS[.fff]")?;
                Ok(Cell::Plain(SqlValue::Integer(ms)))
            }
            (Self::Utc, _) => Err("expected text in a timestamp column".into()),
        }
    }
}

// Fixed Gregorian dates, without machine timezone or floating point rounding.
// Accept the forms produced by CURRENT_TIMESTAMP and datetime(), plus T/Z.
fn utc_ms(text: &str) -> Option<i64> {
    let text = text.strip_suffix('Z').unwrap_or(text);
    if !text.is_ascii() || text.len() < 10 || &text[4..5] != "-" || &text[7..8] != "-" {
        return None;
    }
    let number = |s: &str| {
        if s.bytes().all(|x| x.is_ascii_digit()) {
            s.parse::<i64>().ok()
        } else {
            None
        }
    };
    let year = number(&text[..4])?;
    let month = number(&text[5..7])?;
    let day = number(&text[8..10])?;
    if year == 0 || !(1..=12).contains(&month) {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let lengths = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let index = (month - 1) as usize;
    if !(1..=lengths[index]).contains(&day) {
        return None;
    }
    let before = |year: i64| {
        let n = year - 1;
        n * 365 + n / 4 - n / 100 + n / 400
    };
    let days = before(year) - before(1970) + lengths[..index].iter().sum::<i64>() + day - 1;
    if text.len() == 10 {
        return Some(days * 86_400_000);
    }
    if text.len() < 19
        || !matches!(&text[10..11], " " | "T")
        || &text[13..14] != ":"
        || &text[16..17] != ":"
    {
        return None;
    }
    let hours = number(&text[11..13])?;
    let minutes = number(&text[14..16])?;
    let seconds = number(&text[17..19])?;
    if hours > 23 || minutes > 59 || seconds > 59 {
        return None;
    }
    let fraction = if text.len() == 19 {
        0
    } else {
        let digits = text[19..].strip_prefix('.')?;
        if !(1..=6).contains(&digits.len()) || !digits.bytes().all(|d| d.is_ascii_digit()) {
            return None;
        }
        let size = digits.len().min(3);
        number(&digits[..size])? * 10i64.pow((3 - size) as u32)
    };
    Some(((days * 24 + hours) * 60 + minutes) * 60_000 + seconds * 1000 + fraction)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn utc_does_not_depend_on_local_settings() {
        assert_eq!(utc_ms("1970-01-01 00:00:00"), Some(0));
        assert_eq!(utc_ms("1969-12-31T23:59:59.999999Z"), Some(-1));
        assert_eq!(utc_ms("2000-02-29 00:00:00.2"), Some(951_782_400_200));
        for bad in [
            "2023-02-29",
            "1900-02-29",
            "0000-00-00",
            "1970-01-01 24:00:00",
            "2000-01-01 00:00:00+01:00",
            "x",
        ] {
            assert_eq!(utc_ms(bad), None);
        }
    }
}
