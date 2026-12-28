//! The shape of a statement: its text without the values. A log repeats few
//! statements many times, and those of one shape only have to be read once.

use crate::origin;
use crate::rules::Rules;
use std::hash::{DefaultHasher, Hasher};

/// What one pass over a statement finds.
#[derive(Default)]
pub struct Shape<'a> {
    pub text: String,
    /// Tells two lists of values apart.
    pub values: u64,
    /// Comments that a library added. Each run can have others.
    pub tags: Vec<&'a str>,
}

/// A hash over the values of a statement.
#[derive(Default)]
pub struct Values(DefaultHasher);

impl Values {
    pub fn number(&mut self, text: &str) {
        self.0.write(text.as_bytes());
        self.0.write_u8(0);
    }

    pub fn text(&mut self, text: &str) {
        self.0.write(text.as_bytes());
        self.0.write_u8(1);
    }

    pub fn finish(&self) -> u64 {
        self.0.finish()
    }
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$' | b'@') || !byte.is_ascii()
}

/// Reads the shape of `sql`, or gives up where databases differ on what is a value.
///
/// Two texts of one shape have the same tokens apart from values, so anything
/// in doubt stays in the shape as it is.
pub fn shape<'a>(sql: &'a str, rules: &Rules) -> Option<Shape<'a>> {
    let bytes = sql.as_bytes();
    let mut shape = Shape {
        text: String::with_capacity(sql.len()),
        ..Shape::default()
    };
    let mut values = Values::default();
    // `ORDER BY 1` is a column position, not a value.
    let mut positions = false;
    // Up to here the text is in the shape.
    let mut done = 0;
    let mut i = 0;
    while let Some(&byte) = bytes.get(i) {
        let start = i;
        match byte {
            b'0'..=b'9' => {
                let digits = |from: usize| {
                    let rest = bytes[from..].iter();
                    from + rest.take_while(|b| b.is_ascii_digit()).count()
                };
                i = digits(i);
                if bytes.get(i) == Some(&b'.') {
                    let end = digits(i + 1);
                    if end == i + 1 {
                        return None;
                    }
                    i = end;
                }
                let next = bytes.get(i).copied().unwrap_or(b' ');
                if is_word(next) || matches!(next, b'.' | b'\'' | b'"') {
                    return None;
                }
                values.number(&sql[start..i]);
                if !positions {
                    shape.text.push_str(&sql[done..start]);
                    shape.text.push('0');
                    done = i;
                }
            }
            _ if is_word(byte) => {
                i += bytes[i..].iter().take_while(|b| is_word(**b)).count();
                let word = &sql[start..i];
                // A text such as `$tag$ ... $tag$`
                if rules.is_postgres() && word.contains('$') {
                    let number = &word[1..];
                    if !word.starts_with('$') || !number.bytes().all(|b| b.is_ascii_digit()) {
                        return None;
                    }
                    if number.is_empty() {
                        return None;
                    }
                }
                match bytes.get(i) {
                    // Another kind of text, except for N'...'
                    Some(b'\'') if !word.eq_ignore_ascii_case("n") => return None,
                    Some(b'"') => return None,
                    _ => {}
                }
                if word.eq_ignore_ascii_case("by") {
                    positions = true;
                } else if positions {
                    let ends = ["limit", "having", "order", "union"];
                    positions = !ends.iter().any(|e| word.eq_ignore_ascii_case(e));
                }
            }
            b'\'' | b'"' | b'`' => {
                let mut end = i + 1;
                loop {
                    match bytes.get(end)? {
                        b'\\' => return None,
                        b if *b == byte && bytes.get(end + 1) == Some(&byte) => end += 2,
                        b if *b == byte => break,
                        _ => end += 1,
                    }
                }
                i = end + 1;
                let inside = &sql[start + 1..end];
                if byte == b'\'' || byte == b'"' && rules.is_mysql() {
                    values.text(inside);
                    shape.text.push_str(&sql[done..=start]);
                    // Decides if an index helps with LIKE.
                    if inside.starts_with(['%', '_']) {
                        shape.text.push('%');
                    }
                    shape.text.push(byte as char);
                    done = i;
                } else {
                    positions |= inside.eq_ignore_ascii_case("by");
                }
            }
            b'[' if rules.is_sqlserver() || rules.is_sqlite() => {
                let end = i + bytes[i..].iter().position(|b| *b == b']')?;
                positions |= sql[start + 1..end].eq_ignore_ascii_case("by");
                i = end + 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let inside = &sql[i + 2..];
                let inside = &inside[..inside.find("*/")?];
                // Comments in comments, and code for some versions only
                if inside.contains("/*") || inside.starts_with('!') {
                    return None;
                }
                i += inside.len() + 4;
                if origin::is_tags(inside) {
                    shape.text.push_str(&sql[done..start]);
                    shape.text.push_str("/**/");
                    shape.tags.push(inside);
                    done = i;
                }
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => return None,
            b'#' if rules.is_mysql() => return None,
            b'\\' => return None,
            b'.' if bytes.get(i + 1).is_some_and(u8::is_ascii_digit) => return None,
            // `?1` and `:1`
            b'?' | b':' | b'#' => {
                i += 1;
                i += bytes[i..].iter().take_while(|b| is_word(**b)).count();
            }
            _ => i += 1,
        }
    }
    shape.text.push_str(&sql[done..]);
    shape.values = values.finish();
    Some(shape)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{MYSQL, POSTGRESQL, SQLSERVER};

    fn text(sql: &str, rules: &Rules) -> Option<String> {
        shape(sql, rules).map(|s| s.text)
    }

    #[test]
    fn leaves_out_values() {
        for (sql, expected) in [
            ("a = 12 and b in (1.5, 'x')", "a = 0 and b in (0, '')"),
            ("s = 'it''s' or s = ''", "s = '' or s = ''"),
            ("s like '%x' or s like 'x%'", "s like '%' or s like ''"),
            // Names, positions, and parameters stay.
            ("t1.c2 = ?1 or a = :1", "t1.c2 = ?1 or a = :1"),
            ("order by 2 limit 5", "order by 2 limit 0"),
            ("`it's 5` = 5", "`it's 5` = 0"),
            ("a /* it's 5 */ = 5", "a /* it's 5 */ = 0"),
            ("a = 5 /*controller:users,line:3*/", "a = 0 /**/"),
        ] {
            assert_eq!(text(sql, &MYSQL).as_deref(), Some(expected), "{sql}");
        }
        let quoted = "\"5\" = 5";
        assert_eq!(text(quoted, &MYSQL).unwrap(), "\"\" = 0");
        assert_eq!(text(quoted, &POSTGRESQL).unwrap(), "\"5\" = 0");
        assert_eq!(text("[it's] = N'a'", &SQLSERVER).unwrap(), "[it's] = N''");
    }

    #[test]
    fn gives_up_when_in_doubt() {
        for sql in [
            r"s = 'it\'s'",
            "s = 'open",
            "a = 5e3",
            "a = 0x1F",
            "s = x'1F'",
            "a = 1 -- it's",
            "a = 1 # it's",
            "a /*! 80000 = 1 */",
            "a /* /* */ = 1",
        ] {
            assert_eq!(text(sql, &MYSQL), None, "{sql}");
        }
        assert_eq!(text("s = $$it's$$", &POSTGRESQL), None);
        assert_eq!(text("s = $a$it's$a$", &POSTGRESQL), None);
    }

    #[test]
    fn tells_values_apart() {
        let values = |sql: &str| shape(sql, &MYSQL).unwrap().values;
        assert_eq!(values("a = 1 and b = 'x'"), values("a = 1  and b = 'x'"));
        assert_ne!(values("a = 1 and b = 2"), values("a = 12 and b = ''"));
        assert_ne!(values("a in (1, 23)"), values("a in (12, 3)"));
    }
}
