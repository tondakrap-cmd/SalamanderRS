//! Tables as CSV for a Czech Excel: semicolons, decimal commas and UTF-8 with a mark.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use mysql::prelude::Queryable;
use mysql::{Conn, Value};

use super::{columns, expression, quote, text, ColumnKind};

pub enum Failure {
    Server(mysql::Error),
    Disk(io::Error),
}

impl From<mysql::Error> for Failure {
    fn from(error: mysql::Error) -> Failure {
        Failure::Server(error)
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Failure {
        Failure::Disk(error)
    }
}

/// Excel would run a text like `=1+1` as a formula, so it gets an apostrophe. A sign followed only
/// by digits, e.g. of a phone number, is harmless.
pub(super) fn without_formula(text: String) -> String {
    let is_number = |text: &str| text.chars().all(|ch| ch.is_ascii_digit() || matches!(ch, ' ' | ',' | '.'));
    let is_risky = match text.chars().next() {
        Some('+' | '-') => !is_number(&text[1..]),
        Some(first) => matches!(first, '=' | '@' | '\t' | '\r' | '\n' | '＝' | '＋' | '－' | '＠'),
        None => false,
    };
    if is_risky { format!("'{text}") } else { text }
}

/// `NULL` is an empty field, an empty text has quotes.
fn field(value: Option<&str>) -> String {
    match value {
        None => String::new(),
        Some(text) if text.is_empty() || text.contains([';', '"', '\n', '\r']) || text.trim() != text => {
            format!("\"{}\"", text.replace('"', "\"\""))
        }
        Some(text) => text.to_owned(),
    }
}

fn value_text(value: Value, kind: ColumnKind) -> Option<String> {
    match (kind, value) {
        (ColumnKind::Binary, Value::Bytes(bytes)) => {
            let mut output = String::with_capacity(2 + 2 * bytes.len());
            output.push_str("0x");
            output.extend(bytes.iter().flat_map(|byte| [byte >> 4, byte & 15]).filter_map(|digit| char::from_digit(digit.into(), 16)));
            Some(output)
        }
        (ColumnKind::Decimal, value) => text(value).map(|text| text.replace('.', ",")),
        (ColumnKind::Text, value) => text(value).map(without_formula),
        (_, value) => text(value),
    }
}

/// Makes the session see all tables as they are now.
pub fn begin_snapshot(session: &mut Conn) -> mysql::Result<()> {
    session.query_drop("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
    session.query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT")
}

/// Writes the whole table; `progress` gets the number of bytes written so far. When the disk
/// fails, `stop` is set and the rest of the table is not waited for, see [`super::conn::Connection::stoppable`].
pub fn write(
    session: &mut Conn,
    (database, table): (&str, &str),
    output: &mut impl Write,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> Result<(), Failure> {
    let columns = columns(session, database, table)?;
    if columns.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "tabulka neexistuje nebo ji uživatel nesmí číst").into());
    }
    let list: Vec<String> = columns.iter().map(|column| expression(column, None)).collect();
    let names: Vec<String> = columns.iter().map(|column| field(Some(&without_formula(column.name.clone())))).collect();
    let heading = format!("\u{feff}{}\r\n", names.join(";"));
    // Before the server begins to send, so that nobody waits for the table after a failure.
    output.write_all(heading.as_bytes())?;
    let mut result = session.query_iter(format!("SELECT {} FROM {}.{}", list.join(", "), quote(database), quote(table)))?;
    let mut size = heading.len() as u64;
    for row in result.by_ref() {
        let values = row?.unwrap_raw().into_iter().zip(&columns);
        let fields: Vec<String> = values
            .map(|(value, column)| field(value.and_then(|value| value_text(value, column.kind)).as_deref()))
            .collect();
        let line = fields.join(";") + "\r\n";
        output.write_all(line.as_bytes()).inspect_err(|_| stop.store(true, Ordering::Relaxed))?;
        size += line.len() as u64;
        progress(size);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_for_excel() {
        let fields = [None, Some(""), Some("a b"), Some("a;b"), Some("say \"x\""), Some("1\n2"), Some(" a")];
        assert_eq!(fields.map(field), ["", "\"\"", "a b", "\"a;b\"", "\"say \"\"x\"\"\"", "\"1\n2\"", "\" a\""]);
        let bytes = |text: &str| Value::Bytes(text.into());
        assert_eq!(value_text(bytes("-12.50"), ColumnKind::Decimal).unwrap(), "-12,50");
        assert_eq!(value_text(bytes("1.5"), ColumnKind::Text).unwrap(), "1.5");
        assert_eq!(value_text(bytes("\u{1}z"), ColumnKind::Binary).unwrap(), "0x017a");
        assert_eq!(value_text(Value::NULL, ColumnKind::Binary), None);
    }

    #[test]
    fn texts_are_not_formulas() {
        let shown = |text: &str, kind| value_text(Value::Bytes(text.into()), kind).unwrap();
        for text in ["=1+1", "+1+1", "-2+3", "@SUM(A1)", "\t=1", "\r=1", "\n=1", "-A1", "＝1"] {
            assert_eq!(shown(text, ColumnKind::Text), format!("'{text}"));
        }
        for text in ["", "-", "-5", "+420 123 456 789", "-1,5", "1=1", "'=1", "a"] {
            assert_eq!(shown(text, ColumnKind::Text), text);
        }
        assert_eq!(shown("-3.5", ColumnKind::Decimal), "-3,5");
        assert_eq!(shown("-3", ColumnKind::Integer), "-3");
        assert_eq!(shown("-01:00:00", ColumnKind::Other), "-01:00:00");
    }
}
