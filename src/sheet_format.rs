//! Numbers of a spreadsheet as its cells show them. Only what is common is understood: dates,
//! times, percents, decimal places, thousands and units. Other formats show the plain number.

use chrono::{Duration, NaiveDate, NaiveDateTime};

/// A number in a cell; dates and times are numbers of days.
pub struct SheetNumber {
    pub value: f64,
    /// Days count from 1904 instead of 1900.
    pub date_1904: bool,
}

/// What a format code says about the number.
#[derive(Default)]
struct Code {
    date: bool,
    time: bool,
    seconds: bool,
    minutes: bool,
    /// The unit that shows the whole duration, `h`, `m` or `s`: hours can go over a day.
    elapsed: Option<char>,
    percent: bool,
    thousands: bool,
    /// Digits after the decimal point that are always shown, and the most of them.
    decimals: Option<(usize, usize)>,
    /// Text before and after the number.
    prefix: String,
    suffix: String,
    /// Exponents, fractions and scaling.
    unknown: bool,
}

impl Code {
    fn parse(format: &str) -> Code {
        let mut code = Code::default();
        let mut characters = format.chars().peekable();
        let (mut digits, mut after_point, mut months) = (false, false, false);
        let (mut comma, mut shown, mut most) = (false, 0, 0);
        while let Some(character) = characters.next() {
            let mut literal = String::new();
            match character {
                // Other sections are for negative numbers, zero and text.
                ';' => break,
                '"' => literal.extend(characters.by_ref().take_while(|character| *character != '"')),
                '\\' => literal.extend(characters.next()),
                // A space as wide as the next character, or that character repeated.
                '_' | '*' => {
                    characters.next();
                }
                '[' => {
                    let inside: String = characters.by_ref().take_while(|character| *character != ']').collect();
                    if let Some(currency) = inside.strip_prefix('$') {
                        literal.push_str(currency.split('-').next().unwrap_or_default());
                    } else if let Some(unit) = elapsed_unit(&inside) {
                        (code.time, code.elapsed) = (true, Some(unit));
                    }
                }
                '0' | '#' | '?' => {
                    if after_point {
                        most += 1;
                        if character == '0' {
                            shown = most;
                        }
                    }
                    code.thousands |= std::mem::take(&mut comma);
                    digits = true;
                }
                '.' if digits => after_point = true,
                ',' if digits => comma = true,
                '%' => code.percent = true,
                'y' | 'Y' | 'd' | 'D' => code.date = true,
                'm' | 'M' => months = true,
                'h' | 'H' => code.time = true,
                's' | 'S' => (code.time, code.seconds) = (true, true),
                'E' | 'e' | '/' if digits => code.unknown = true,
                ' ' | '-' | '+' | '(' | ')' | '$' | '€' | '£' => literal.push(character),
                _ => {}
            }
            if digits { code.suffix.push_str(&literal) } else { code.prefix.push_str(&literal) }
        }
        // A comma after the last digit divides by a thousand.
        code.unknown |= comma;
        // Minutes, when there are hours or seconds.
        code.date |= months && !code.time;
        code.minutes = months && code.time;
        if digits {
            code.decimals = Some((shown, most));
        }
        code
    }
}

/// `[h]`, `[mm]` and the like; other brackets have colours, as `[Magenta]`, and conditions.
fn elapsed_unit(inside: &str) -> Option<char> {
    let unit = inside.chars().next()?.to_ascii_lowercase();
    let same = inside.chars().all(|character| character.eq_ignore_ascii_case(&unit));
    (same && matches!(unit, 'h' | 'm' | 's')).then_some(unit)
}

impl SheetNumber {
    pub fn show(&self, format: &str) -> String {
        if format.is_empty() || format.eq_ignore_ascii_case("general") {
            return plain(self.value);
        }
        let code = Code::parse(format);
        if code.date || code.time {
            return self.show_time(&code).unwrap_or_else(|| plain(self.value));
        }
        let Some((shown, most)) = code.decimals.filter(|_| !code.unknown) else {
            return plain(self.value);
        };
        let value = if code.percent { self.value * 100.0 } else { self.value };
        let mut number = rounded(value.abs(), most.min(15));
        while most > shown && number.ends_with('0') && number.len() - number.find('.').unwrap_or_default() > shown + 1 {
            number.pop();
        }
        let number = number.trim_end_matches('.');
        let (whole, decimals) = number.split_once('.').unwrap_or((number, ""));
        let mut output = String::new();
        // A rounded zero has no sign.
        if value < 0.0 && number.contains(|character: char| matches!(character, '1'..='9')) {
            output.push('-');
        }
        output.push_str(code.prefix.trim_start_matches(['-', '(']));
        for (index, digit) in whole.chars().enumerate() {
            if code.thousands && index > 0 && (whole.len() - index) % 3 == 0 {
                output.push('\u{a0}');
            }
            output.push(digit);
        }
        if !decimals.is_empty() {
            output.push(',');
            output.push_str(decimals);
        }
        if code.percent {
            output.push_str(" %");
        }
        output.push_str(code.suffix.trim_end_matches([')', '-', ' ']));
        output
    }

    fn show_time(&self, code: &Code) -> Option<String> {
        // A day without its time does not become the next one before midnight.
        let only_date = code.date && !code.time;
        let seconds = if only_date { self.value.floor() * 86_400.0 } else { (self.value * 86_400.0).round() };
        if let Some(unit) = code.elapsed {
            let total = seconds.abs();
            if total > 1e12 {
                return None;
            }
            let total = total as u64;
            let sign = if seconds < 0.0 { "-" } else { "" };
            let (hours, minutes, rest) = (total / 3600, total / 60, total % 60);
            return Some(match unit {
                'h' if code.seconds => format!("{sign}{hours}:{:02}:{rest:02}", minutes % 60),
                'h' if code.minutes => format!("{sign}{hours}:{:02}", minutes % 60),
                'h' => format!("{sign}{hours}"),
                'm' if code.seconds => format!("{sign}{minutes}:{rest:02}"),
                'm' => format!("{sign}{minutes}"),
                _ => format!("{sign}{total}"),
            });
        }
        // The last day is in the year 9999.
        if !(0.0..2_958_466.0 * 86_400.0).contains(&seconds) {
            return None;
        }
        let time: NaiveDateTime = self.first_day()?.and_hms_opt(0, 0, 0)?.checked_add_signed(Duration::seconds(seconds as i64))?;
        let pattern = match (code.date, code.time, code.seconds) {
            (true, false, _) => "%d.%m.%Y",
            (true, true, false) => "%d.%m.%Y %H:%M",
            (true, true, true) => "%d.%m.%Y %H:%M:%S",
            (false, _, false) => "%H:%M",
            (false, _, true) => "%H:%M:%S",
        };
        Some(time.format(pattern).to_string())
    }

    fn first_day(&self) -> Option<NaiveDate> {
        if self.date_1904 {
            NaiveDate::from_ymd_opt(1904, 1, 1)
        } else if self.value < 60.0 {
            NaiveDate::from_ymd_opt(1899, 12, 31)
        } else {
            // Excel counts 29 February 1900, which was not.
            NaiveDate::from_ymd_opt(1899, 12, 30)
        }
    }
}

/// A number that is not negative with this many decimal places. As Excel does it, the 15 digits
/// it keeps are rounded, and a half goes up; `format!` would round it to an even digit.
fn rounded(value: f64, decimals: usize) -> String {
    let scientific = format!("{value:.14e}");
    let (digits, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let digits: u64 = digits.replace('.', "").parse().unwrap_or_default();
    // Digits after the last one that is shown.
    let extra = 14 - exponent.parse::<i64>().unwrap_or_default() - decimals as i64;
    let mut number = match u32::try_from(extra) {
        Ok(extra) => 10u64.checked_pow(extra).map_or(0, |unit| (digits + unit / 2) / unit).to_string(),
        Err(_) if digits == 0 => "0".to_owned(),
        Err(_) => format!("{digits}{}", "0".repeat(extra.unsigned_abs() as usize)),
    };
    if decimals > 0 {
        number = format!("{number:0>width$}", width = decimals + 1);
        number.insert(number.len() - decimals, '.');
    }
    number
}

/// The number with at most 15 significant digits, as many as Excel keeps.
fn plain(value: f64) -> String {
    let magnitude = value.abs();
    if magnitude != 0.0 && !(1e-9..1e15).contains(&magnitude) {
        return format!("{value:E}").replace('.', ",");
    }
    let whole_digits = if magnitude >= 1.0 { magnitude.log10().floor() as usize + 1 } else { 1 };
    let text = format!("{:.*}", 15usize.saturating_sub(whole_digits), value);
    let text = if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.') } else { &text };
    text.replace('.', ",")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(value: f64, format: &str) -> String {
        SheetNumber { value, date_1904: false }.show(format)
    }

    #[test]
    fn plain_numbers() {
        for (value, expected) in [
            (0.0, "0"), (12.5, "12,5"), (-3.0, "-3"), (0.1 + 0.2, "0,3"), (1_234_567.0, "1234567"), (100.0, "100"),
            (1e20, "1E20"), (0.000_12, "0,00012"),
        ] {
            assert_eq!(show(value, "General"), expected);
        }
        // Not understood, so as it is.
        assert_eq!(show(1234.5, "0.00E+00"), "1234,5");
        assert_eq!(show(0.5, "# ?/?"), "0,5");
        assert_eq!(show(5000.0, "#,##0,"), "5000");
        assert_eq!(show(5.0, "@"), "5");
    }

    #[test]
    fn decimals_percents_and_units() {
        for (value, format, expected) in [
            (12.5, "0.00", "12,50"),
            (12.0, "0", "12"),
            (12.0, "0.##", "12"),
            (12.345, "0.0#", "12,35"),
            (0.215, "0.0%", "21,5 %"),
            (1_234_567.891, "#,##0.00", "1\u{a0}234\u{a0}567,89"),
            (-1234.0, "#,##0 \"Kč\";[Red]-#,##0 \"Kč\"", "-1\u{a0}234 Kč"),
            (99.9, "#,##0.00\\ [$Kč-405]", "99,90 Kč"),
            (5.0, "$#,##0", "$5"),
            (5.0, "_-* #,##0.00_-", "5,00"),
            (-0.001, "0.00", "0,00"),
            (5.0, "[Magenta]0.00", "5,00"),
            // Halves go away from zero, also those a binary number has a little less of.
            (2.5, "0", "3"),
            (-2.5, "0", "-3"),
            (0.125, "0%", "13 %"),
            (0.285, "0%", "29 %"),
            (1.005, "0.00", "1,01"),
            (999.995, "#,##0.00", "1\u{a0}000,00"),
            (0.5, "0", "1"),
            (0.05, "0", "0"),
            (0.0, "0.00", "0,00"),
            (1e17, "0.0", "100000000000000000,0"),
        ] {
            assert_eq!(show(value, format), expected, "{format}");
        }
    }

    #[test]
    fn dates_and_times() {
        for (value, format, expected) in [
            (46380.0, "dd.mm.yyyy", "24.12.2026"),
            (46380.0, "mm-dd-yy", "24.12.2026"),
            (46380.999_999, "dd.mm.yyyy", "24.12.2026"),
            (46380.999_999, "dd.mm.yyyy hh:mm", "25.12.2026 00:00"),
            (59.999_999, "dd.mm.yyyy", "28.02.1900"),
            (46380.0, "[$-405]d\\. mmmm yyyy;@", "24.12.2026"),
            (46380.604_166_666_7, "m/d/yy h:mm", "24.12.2026 14:30"),
            (0.604_166_666_7, "h:mm", "14:30"),
            (0.5, "h:mm:ss", "12:00:00"),
            (1.5, "[h]:mm", "36:00"),
            (1.5, "[h]:mm:ss", "36:00:00"),
            (1.52, "[h]", "36"),
            (0.5, "[mm]:ss", "720:00"),
            (0.5, "[m]", "720"),
            (0.5, "[ss]", "43200"),
            (-0.5, "[mm]:ss", "-720:00"),
            (1.0, "yyyy-mm-dd", "01.01.1900"),
            (61.0, "yyyy-mm-dd", "01.03.1900"),
            (-5.0, "yyyy-mm-dd", "-5"),
            (1e300, "[h]:mm:ss", "1E300"),
        ] {
            assert_eq!(show(value, format), expected, "{format}");
        }
        assert_eq!(SheetNumber { value: 0.0, date_1904: true }.show("d.m.yyyy"), "01.01.1904");
    }
}
