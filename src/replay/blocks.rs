//! Follows `DO` blocks of PostgreSQL, and procedures and prepared statements of MySQL,
//! which scripts use to change something only if it is needed. A loop is followed as long
//! as it is clear when it ends. One over rows is not, so a change inside of it is an error.

use super::asked::{Asked, Row, Value, Variables};
use super::{IGNORED, Kind, Replay, is_conflict, last_part, schema_part, text};
use crate::words::{Words, is};
use sqlparser::tokenizer::{Token, Tokenizer};

type Done = Result<Flow, String>;

#[derive(Clone, PartialEq)]
enum Flow {
    On,
    /// The next turn of a loop.
    Next,
    /// Out of a loop or a block, which can have a name.
    Leave(Option<String>),
    /// RETURN ends everything.
    Out,
}

/// A procedure, or a function of PostgreSQL.
#[derive(Clone)]
pub(super) struct Procedure {
    /// Names, and what holds without a value.
    parameters: Vec<(String, Option<Vec<Token>>)>,
    body: Vec<Token>,
    changes: bool,
}

/// What a block of MySQL does about a mistake.
#[derive(Clone)]
pub(super) struct Catch {
    /// Whether it goes on behind the statement, and does not leave the block.
    on: bool,
    of: String,
    then: Vec<Token>,
}

/// The value that a name had before a block declared it again.
pub(super) type Hidden = (String, Option<Option<Value>>);

const NOT_KNOWN: &str = "not understood, so the schema after it is not known";
const LOOPS: [&str; 5] = ["LOOP", "WHILE", "FOR", "FOREACH", "REPEAT"];
/// No script needs more turns to change tables.
const TURNS: usize = 1000;

/// Whether it could change a table, or runs a text that could.
fn changes(tokens: &[Token]) -> bool {
    (0..tokens.len()).any(|i| {
        // Words such as DROP can also be names, or belong to a statement.
        if i > 0 && tokens[i - 1] == Token::Period {
            return false;
        }
        let mut words = Words { left: &tokens[i..] };
        if words.eat("CREATE") {
            words.eat("OR REPLACE");
            return !words.eat_any(&["TEMP", "TEMPORARY", "FUNCTION", "EXTENSION", "ROLE"]);
        }
        let own = ["ALTER", "DROP", "RENAME", "EXECUTE", "CALL"];
        words.eat_any(&own) && !words.eat_any(&["PREPARE", "TEMPORARY", "FUNCTION", "PROCEDURE"])
    })
}

/// Splits off what stands before the next semicolon.
fn statement<'a>(words: &mut Words<'a>) -> Words<'a> {
    let end = words.left.iter().position(|t| *t == Token::SemiColon);
    let end = end.unwrap_or(words.left.len());
    let own = Words {
        left: &words.left[..end],
    };
    words.left = &words.left[(end + 1).min(words.left.len())..];
    own
}

/// What stands before a word, which is taken along.
fn before<'a>(words: &mut Words<'a>, ends: &[&str]) -> Result<Words<'a>, String> {
    let mut depth = 0;
    let end = words.left.iter().position(|t| {
        // `CASE WHEN ... THEN ... END` has the word as well.
        if is(t, "CASE") {
            depth += 1;
        } else if is(t, "END") && depth > 0 {
            depth -= 1;
        }
        depth == 0 && ends.iter().any(|w| is(t, w))
    });
    let end = end.ok_or(format!("{NOT_KNOWN}: there is no {}", ends[0]))?;
    let own = Words {
        left: &words.left[..end],
    };
    words.left = &words.left[end + 1..];
    Ok(own)
}

/// Whether a list of statements ends here.
fn at_end(words: &Words) -> bool {
    let ends = [
        "END",
        "ELSE",
        "ELSIF",
        "ELSEIF",
        "EXCEPTION",
        "WHEN",
        "UNTIL",
    ];
    words.left.is_empty() || ends.iter().any(|w| words.clone().eat(w))
}

/// `name:` of MySQL, or `<<name>>`
fn label(words: &mut Words) -> Option<String> {
    if words.eat_sign(&Token::ShiftLeft) {
        let name = words.name();
        words.eat_sign(&Token::ShiftRight);
        return name;
    }
    match words.left {
        [Token::Word(w), Token::Colon, rest @ ..] => {
            words.left = rest;
            Some(w.value.to_lowercase())
        }
        _ => None,
    }
}

/// Skips statements up to the end of their list, and returns them.
fn list<'a>(words: &mut Words<'a>) -> Result<&'a [Token], String> {
    let start = words.left;
    while !at_end(words) {
        skip(words)?;
    }
    Ok(&start[..start.len() - words.left.len()])
}

/// `WHEN ... THEN ...`, and ELSE
fn skip_cases(words: &mut Words, starts: &[&str]) -> Result<(), String> {
    while words.eat_any(starts) {
        before(words, &["THEN"])?;
        list(words)?;
    }
    if words.eat("ELSE") {
        list(words)?;
    }
    Ok(())
}

/// Skips one statement with all that is inside of it.
fn skip(words: &mut Words) -> Result<(), String> {
    label(words);
    if words.eat("DECLARE") {
        // In MySQL, what to do about mistakes is a statement of its own.
        if catches(words).is_some() {
            return skip(words);
        }
        statement(words);
        return Ok(());
    }
    if words.eat("BEGIN") {
        list(words)?;
        if words.eat("EXCEPTION") {
            skip_cases(words, &["WHEN"])?;
        }
    } else if words.eat("IF") {
        before(words, &["THEN"])?;
        list(words)?;
        skip_cases(words, &["ELSIF", "ELSEIF"])?;
    } else if words.eat("CASE") {
        while !words.left.is_empty() && !words.clone().eat("WHEN") {
            words.left = &words.left[1..];
        }
        skip_cases(words, &["WHEN"])?;
    } else if words.eat("REPEAT") {
        list(words)?;
        before(words, &["END"])?;
        statement(words);
        return Ok(());
    } else if LOOPS.iter().any(|w| words.clone().eat(w)) {
        before(words, &["LOOP", "DO"])?;
        list(words)?;
    } else {
        statement(words);
        return Ok(());
    }
    if !words.eat("END") {
        return Err(format!("{NOT_KNOWN}: a block has no end"));
    }
    statement(words);
    Ok(())
}

/// `DECLARE CONTINUE ... FOR 1060, SQLSTATE '42S21'` of MySQL: whether it goes on after a
/// mistake, and for which ones. The statement to run then is left.
fn catches<'a>(words: &mut Words<'a>) -> Option<(bool, &'a [Token])> {
    let mut rest = words.clone();
    rest.eat("DECLARE");
    let on = rest.eat("CONTINUE");
    if !on && !rest.eat("EXIT") {
        return None;
    }
    rest.name()?;
    if !rest.eat("FOR") {
        return None;
    }
    let start = rest.left;
    loop {
        if rest.eat("NOT") {
            rest.eat("FOUND");
        } else {
            rest.eat("SQLSTATE");
            rest.eat("VALUE");
            rest.left = rest.left.get(1..)?;
        }
        if !rest.eat_sign(&Token::Comma) {
            break;
        }
    }
    words.left = rest.left;
    Some((on, &start[..start.len() - rest.left.len()]))
}

/// Whether a mistake is one of those, which are names of PostgreSQL or numbers of MySQL.
fn fits(of: &str, mistake: &str) -> bool {
    let of = of.to_lowercase();
    let there = [
        "duplicate_",
        "42701",
        "42p07",
        "42710",
        "1050",
        "1060",
        "1061",
        "1826",
        "42s01",
        "42s21",
    ];
    let gone = [
        "undefined_",
        "42703",
        "42p01",
        "42704",
        "1051",
        "1054",
        "1091",
        "1146",
        "42s02",
        "42s22",
    ];
    let own = ["raise_exception", "p0001", "45000"];
    let any = |names: &[&str]| names.iter().any(|n| of.contains(n));
    if any(&["others", "sqlexception"]) {
        return true;
    }
    if mistake.contains("is there already") {
        return any(&there);
    }
    if mistake.contains("is needed") {
        return any(&["dependent_objects", "2bp01"]);
    }
    match mistake.contains("is not known") {
        true => any(&gone),
        false => any(&own),
    }
}

impl Replay {
    fn asked<T>(&self, ask: impl Fn(&Asked) -> Option<T>) -> Option<T> {
        ask(&Asked {
            rules: self.rules,
            rows: &|name| self.system_rows(name),
            variables: &self.variables,
            schema: self.current.as_deref(),
            assumed: &self.assumed,
        })
    }

    /// The answer to a query about the schema, as text.
    pub(super) fn asked_for(&self, sql: &str) -> Option<String> {
        self.asked(|a| a.query(sql)).and_then(|v| v.shown())
    }

    /// Runs the text of a `DO` statement.
    pub(super) fn block(&mut self, words: &Words) -> Result<(), String> {
        let body = words.left.iter().find_map(|t| match t {
            Token::DollarQuotedString(s) => Some(s.value.clone()),
            Token::SingleQuotedString(s) => Some(s.replace("''", "'")),
            _ => None,
        });
        let body = body.ok_or(NOT_KNOWN)?;
        let tokens = Tokenizer::new(self.rules.dialect, &body)
            .with_unescape(false)
            .tokenize();
        let mut tokens = tokens.map_err(|e| format!("{NOT_KNOWN}: {e}"))?;
        tokens.retain(|t| !matches!(t, Token::Whitespace(_)));
        if !self.changes(&tokens) {
            return Ok(());
        }
        self.inside = true;
        let outer = std::mem::take(&mut self.variables);
        let done = self.run(&tokens);
        self.variables = outer;
        done.map(|_| ())
    }

    /// Whether it could change a table, also by a function that it calls.
    fn changes(&self, tokens: &[Token]) -> bool {
        changes(tokens) || self.called(tokens).is_some()
    }

    /// A function that changes tables and is called there.
    fn called(&self, tokens: &[Token]) -> Option<String> {
        tokens.windows(2).find_map(|pair| match pair {
            [Token::Word(w), Token::LParen] => {
                let name = w.value.to_lowercase();
                self.procedures.get(&name)?.changes.then_some(name)
            }
            _ => None,
        })
    }

    fn run(&mut self, tokens: &[Token]) -> Done {
        let mark = self.hidden.len();
        let done = self.run_all(tokens, mark);
        self.unhide(mark);
        done
    }

    /// Ends the scope of what was declared since then.
    fn unhide(&mut self, mark: usize) {
        while self.hidden.len() > mark {
            match self.hidden.pop() {
                Some((name, Some(value))) => self.variables.insert(name, value),
                Some((name, None)) => self.variables.remove(&name),
                None => None,
            };
        }
    }

    fn run_all(&mut self, tokens: &[Token], mark: usize) -> Done {
        let postgres = self.rules.is_postgres();
        let mut words = Words { left: tokens };
        while !words.left.is_empty() {
            let start = words.left;
            skip(&mut words)?;
            if words.left.len() == start.len() {
                return Err(format!("{NOT_KNOWN}: {}", head(start)));
            }
            let own = &start[..start.len() - words.left.len()];
            let state = (!self.catching.is_empty() && is(&own[0], "ALTER"))
                .then(|| (self.tables.clone(), self.indexes.clone()));
            let flow = match self.step(Words { left: own }) {
                Err(e) if is_conflict(&e) => {
                    if let Some(state) = state {
                        (self.tables, self.indexes) = state;
                    }
                    // The nearest one that is for this mistake counts.
                    let catch = self.catching.iter().find(|c| fits(&c.of, &e)).cloned();
                    let Some(catch) = catch.filter(|c| c.on) else {
                        return Err(e);
                    };
                    let outer = std::mem::take(&mut self.catching);
                    let done = self.run(&catch.then);
                    self.catching = outer;
                    done?
                }
                other => other?,
            };
            let mut first = Words { left: own };
            label(&mut first);
            // In PostgreSQL, DECLARE stands in front of all variables, and of the block
            // that they are for.
            if postgres && first.eat("DECLARE") {
                while !words.left.is_empty() && !words.clone().eat("BEGIN") {
                    self.declare(statement(&mut words));
                }
            } else if postgres && first.eat("BEGIN") {
                self.unhide(mark);
            }
            if flow != Flow::On {
                return Ok(flow);
            }
        }
        Ok(Flow::On)
    }

    fn step(&mut self, mut words: Words) -> Done {
        let name = label(&mut words);
        let done = if words.eat("DECLARE") {
            if catches(&mut words.clone()).is_none() {
                self.declare(statement(&mut words));
            }
            Flow::On
        } else if words.eat("BEGIN") {
            self.begin(words)?
        } else if words.eat("IF") {
            self.branch(words)?
        } else if LOOPS.iter().any(|w| words.clone().eat(w)) {
            self.repeat(words, name.as_deref())?
        } else if words.eat("CASE") {
            self.cases(words)?
        } else {
            self.simple(statement(&mut words))?
        };
        Ok(match done {
            Flow::Leave(to) if to.is_some() && to == name => Flow::On,
            other => other,
        })
    }

    fn declare(&mut self, mut own: Words) {
        // The first one of PostgreSQL stands behind the word itself.
        own.eat("DECLARE");
        let mut names = vec![];
        loop {
            names.extend(own.name());
            if !own.eat_sign(&Token::Comma) {
                break;
            }
        }
        let starts = [Token::Assignment, Token::Eq];
        let mut left = own.left.iter();
        let value = match left.position(|t| starts.contains(t) || is(t, "DEFAULT")) {
            Some(at) => self.expression(&own.left[at + 1..]),
            None => Some(Value::Null),
        };
        for name in names {
            let old = self.variables.insert(name.clone(), value.clone());
            self.hidden.push((name, old));
        }
    }

    fn begin(&mut self, mut words: Words) -> Done {
        let body = list(&mut words)?;
        let mut own: Vec<Catch> = vec![];
        let mut left = Words { left: body };
        while !left.left.is_empty() {
            let start = left.left;
            skip(&mut left)?;
            let mut one = Words {
                left: &start[..start.len() - left.left.len()],
            };
            if one.clone().eat("DECLARE")
                && let Some((on, of)) = catches(&mut one)
            {
                own.push(Catch {
                    on,
                    of: text(of),
                    then: one.left.to_vec(),
                });
            }
        }
        if !words.eat("EXCEPTION") {
            let outer = self.catching.clone();
            self.catching.splice(0..0, own.iter().cloned());
            let done = self.run(body);
            self.catching = outer;
            return done.or_else(|e| {
                let mut near = own.into_iter().filter(|c| fits(&c.of, &e));
                match near.next().filter(|c| !c.on && is_conflict(&e)) {
                    Some(catch) => self.run(&catch.then).map(|_| Flow::On),
                    None => Err(e),
                }
            });
        }
        // In PostgreSQL, a mistake undoes what the block did to tables, but not its variables.
        let state = self.clone();
        let e = match self.run(body) {
            Err(e) if is_conflict(&e) => e,
            other => return other,
        };
        let variables = std::mem::take(&mut self.variables);
        let hidden = std::mem::take(&mut self.hidden);
        *self = state;
        (self.variables, self.hidden) = (variables, hidden);
        while words.eat("WHEN") {
            let of = before(&mut words, &["THEN"])?;
            let then = list(&mut words)?;
            if fits(&of.text(), &e) {
                return self.run(then);
            }
        }
        Err(e)
    }

    fn repeat(&mut self, mut words: Words, name: Option<&str>) -> Done {
        let whole = words.left;
        let first = words.eat("REPEAT");
        let endless = words.clone().eat("LOOP");
        let mut head = match first {
            true => Words { left: &[] },
            false => before(&mut words, &["LOOP", "DO"])?,
        };
        let body = list(&mut words)?;
        let until = match words.eat("UNTIL") {
            true => before(&mut words, &["END"])?,
            false => Words { left: &[] },
        };
        if !self.changes(whole) {
            self.forget(whole);
            return Ok(Flow::On);
        }
        let unclear = || Err(format!("{NOT_KNOWN}: a change in a loop"));
        // The values of each turn, if the loop goes over some.
        let turns = match head.eat_any(&["FOREACH", "FOR"]) {
            true => match self.turns(head.clone()) {
                Some(turns) => Some(turns),
                None => return unclear(),
            },
            false => None,
        };
        head.eat("WHILE");
        for turn in 0..TURNS {
            match &turns {
                Some(turns) => match turns.get(turn) {
                    Some(values) => self.variables.extend(values.clone()),
                    None => return Ok(Flow::On),
                },
                None if endless || first => {}
                None => match self.expression(head.left) {
                    Some(value) if value.is_true() => {}
                    Some(_) => return Ok(Flow::On),
                    None => return unclear(),
                },
            }
            match self.run(body)? {
                Flow::On | Flow::Next => {}
                Flow::Leave(to) if to.is_none() || to.as_deref() == name => return Ok(Flow::On),
                other => return Ok(other),
            }
            if first {
                match self.expression(until.left) {
                    Some(value) if value.is_true() => return Ok(Flow::On),
                    Some(_) => {}
                    None => return unclear(),
                }
            }
        }
        unclear()
    }

    /// What a loop over numbers, an array or rows sets each time.
    fn turns(&self, mut words: Words) -> Option<Vec<Variables>> {
        let name = words.name()?;
        if !words.eat("IN") {
            return None;
        }
        let one = |value: Value| Variables::from([(name.clone(), Some(value))]);
        if words.eat("ARRAY") {
            let Value::List(values) = self.expression(words.left)? else {
                return None;
            };
            return Some(values.into_iter().map(one).collect());
        }
        if words.clone().eat("SELECT") {
            let rows = self.asked(|a| a.table(&words.text()))?;
            let turns = rows.into_iter().map(|row| {
                let mut values = Variables::new();
                values.extend(row.first().map(|(_, v)| (name.clone(), Some(v.clone()))));
                let row = row.into_iter();
                values.extend(row.map(|(n, v)| (format!("{name}.{n}"), Some(v))));
                values
            });
            return Some(turns.collect());
        }
        // `1..3` has other tokens than its numbers.
        let back = words.eat("REVERSE");
        let range: String = words.left.iter().map(|t| t.to_string() + " ").collect();
        let range = range.replace(". .", "..").replace(" .", ".");
        let (from, to) = range.split_once("..")?;
        let number = |sql: &str| match self.asked(|a| a.expression(sql))? {
            Value::Number(n) => Some(n as i64),
            _ => None,
        };
        let (from, to) = (number(from)?, number(to.trim_start_matches('.'))?);
        if (to - from).unsigned_abs() as usize > TURNS {
            return None;
        }
        Some(match back {
            true => (to..=from)
                .rev()
                .map(|n| one(Value::Number(n as f64)))
                .collect(),
            false => (from..=to).map(|n| one(Value::Number(n as f64))).collect(),
        })
    }

    /// A statement without others inside of it.
    fn simple(&mut self, mut own: Words) -> Done {
        if own.eat("RETURN") {
            return Ok(Flow::Out);
        }
        let leave = own.clone().eat_any(&["EXIT", "LEAVE"]);
        if own.eat_any(&["EXIT", "LEAVE", "CONTINUE", "ITERATE"]) {
            let to = match own.clone().eat("WHEN") {
                true => None,
                false => own.name(),
            };
            if own.eat("WHEN") {
                let answer = self.expression(own.left);
                let answer = answer.ok_or(format!("{NOT_KNOWN}: when a loop ends"))?;
                if !answer.is_true() {
                    return Ok(Flow::On);
                }
            }
            return Ok(match leave {
                true => Flow::Leave(to),
                false => Flow::Next,
            });
        }
        let mysql = self.rules.is_mysql();
        if let Some(e) = stops(&own) {
            return Err(e);
        }
        if !mysql && own.eat("EXECUTE") {
            let end = own.position(&["USING", "INTO"]).unwrap_or(own.left.len());
            // A name with the month in it, for a partition
            self.guessed |= own.left.iter().any(|t| is(t, "to_char"));
            return match self.expression(&own.left[..end]) {
                Some(Value::Text(sql)) => self.read(&sql).map(|()| Flow::On),
                _ => Err(format!("{NOT_KNOWN}: {}", head(own.left))),
            };
        }
        if mysql && own.clone().eat("SET") {
            self.set(&own, true);
            return Ok(Flow::On);
        }
        if !mysql && self.call_functions(&own)? {
            return Ok(Flow::On);
        }
        let mut target = own.clone();
        if let Some(name) = target.name()
            && [Token::Assignment, Token::Eq]
                .iter()
                .any(|t| target.eat_sign(t))
        {
            let value = self.expression(target.left);
            self.variables.insert(name, value);
            return Ok(Flow::On);
        }
        if own.clone().eat("SELECT")
            && let Some(at) = own.position(&["INTO"])
        {
            self.select_into(&own, at);
            return Ok(Flow::On);
        }
        let quiet = [
            "PERFORM", "RAISE", "NULL", "OPEN", "FETCH", "CLOSE", "GET", "MOVE", "ASSERT",
            "SIGNAL", "DO",
        ];
        let other = IGNORED.iter().filter(|w| !mysql || **w != "CALL");
        if own.left.is_empty() || quiet.iter().chain(other).any(|w| own.clone().eat(w)) {
            // `UPDATE ... RETURNING ... INTO`
            if own.has("INTO") || own.clone().eat_any(&["FETCH", "GET"]) {
                self.forget(own.left);
            }
            return Ok(Flow::On);
        }
        self.read(&own.text()).map(|()| Flow::On)
    }

    fn branch(&mut self, mut words: Words) -> Done {
        let mut arms = vec![];
        loop {
            let condition = before(&mut words, &["THEN"])?;
            arms.push((condition.left.to_vec(), list(&mut words)?));
            if !words.eat_any(&["ELSIF", "ELSEIF"]) {
                break;
            }
        }
        let other = match words.eat("ELSE") {
            true => list(&mut words)?,
            false => &[],
        };
        self.decide(&arms, other)
    }

    fn cases(&mut self, mut words: Words) -> Done {
        let end = words.left.iter().position(|t| is(t, "WHEN"));
        let (operand, rest) = words.left.split_at(end.ok_or(NOT_KNOWN)?);
        words.left = rest;
        let mut arms = vec![];
        while words.eat("WHEN") {
            let own = before(&mut words, &["THEN"])?;
            let mut condition = own.left.to_vec();
            if !operand.is_empty() {
                // `CASE x WHEN 1, 2`
                condition = [Token::LParen]
                    .into_iter()
                    .chain(operand.to_vec())
                    .collect();
                condition.extend([Token::RParen, super::word("IN"), Token::LParen]);
                condition.extend_from_slice(own.left);
                condition.push(Token::RParen);
            }
            arms.push((condition, list(&mut words)?));
        }
        let other = match words.eat("ELSE") {
            true => list(&mut words)?,
            false => &[],
        };
        self.decide(&arms, other)
    }

    /// Runs the first part whose condition holds.
    fn decide(&mut self, arms: &[(Vec<Token>, &[Token])], other: &[Token]) -> Done {
        for (i, (condition, own)) in arms.iter().enumerate() {
            match self.expression(condition) {
                Some(value) if value.is_true() => return self.run(own),
                Some(_) => continue,
                None => {}
            }
            let rest = || arms[i + 1..].iter().map(|a| a.1).chain([other]);
            let later = rest().any(|a| self.changes(a));
            if !later && !self.changes(own) {
                for part in [*own].into_iter().chain(rest()) {
                    // It could have ended here.
                    let ends = ["RETURN", "EXIT", "LEAVE"];
                    self.guessed |= part.iter().any(|t| ends.iter().any(|w| is(t, w)));
                    self.forget(part);
                }
                return Ok(Flow::On);
            }
            // The change is only there if it was needed. It cannot be told apart from its
            // opposite if there are two.
            if later {
                return Err(format!("{NOT_KNOWN}: whether {}", head(condition)));
            }
            let state = self.clone();
            return match self.run(own) {
                Ok(flow) => {
                    self.guessed = true;
                    Ok(flow)
                }
                // It would fail, so it was not needed.
                Err(e) if is_conflict(&e) => {
                    *self = state;
                    Ok(Flow::On)
                }
                Err(e) => Err(e),
            };
        }
        self.run(other)
    }

    fn expression(&self, tokens: &[Token]) -> Option<Value> {
        // A query can stand there without parentheses: `x := count(*) FROM ...`.
        self.asked(|a| a.expression(&text(tokens)))
    }

    /// `SELECT a, b INTO x, y FROM ...`
    fn select_into(&mut self, own: &Words, at: usize) {
        let mut rest = Words {
            left: &own.left[at + 1..],
        };
        rest.eat("STRICT");
        let mut names = vec![];
        loop {
            names.extend(rest.name());
            if !rest.eat_sign(&Token::Comma) {
                break;
            }
        }
        let sql = format!("{} {}", text(&own.left[..at]), rest.text());
        let row = self.asked(|a| a.first(&sql));
        for (i, name) in names.into_iter().enumerate() {
            let value = row
                .as_ref()
                .map(|r| r.get(i).cloned().unwrap_or(Value::Null));
            self.variables.insert(name, value);
        }
    }

    /// Variables that a part sets which is not followed have no value that is known.
    fn forget(&mut self, tokens: &[Token]) {
        for (name, value) in &mut self.variables {
            if tokens.iter().any(|t| is(t, name)) {
                *value = None;
            }
        }
    }

    // ---- MySQL ----

    /// `all` is for the variables of a procedure, too.
    fn set(&mut self, words: &Words, all: bool) {
        let mut words = words.clone();
        words.eat("SET");
        for mut part in words.parts() {
            let Some(name) = part.name().filter(|n| all || is_variable(n)) else {
                continue;
            };
            if part.eat_sign(&Token::Eq) || part.eat_sign(&Token::Assignment) {
                let value = self.expression(part.left);
                self.variables.insert(name, value);
            }
        }
    }

    /// `SELECT @a := count(*) FROM ...`
    fn select_assign(&mut self, mut words: Words) {
        self.forget_set(words.left);
        words.eat("SELECT");
        if let Some(name) = words.name().filter(|n| is_variable(n))
            && words.eat_sign(&Token::Assignment)
            && !words.left.contains(&Token::Assignment)
        {
            let value = self.expression(words.left);
            self.variables.insert(name, value);
        }
    }

    /// Those in front of `:=` have no value that is known.
    fn forget_set(&mut self, tokens: &[Token]) {
        for pair in tokens.windows(2) {
            if let [Token::Word(w), Token::Assignment] = pair {
                self.variables.insert(w.value.to_lowercase(), None);
            }
        }
    }

    /// Reads the definition of a procedure or a trigger. False if it is something else.
    pub fn routine(&mut self, sql: &str) -> bool {
        let tokens = Tokenizer::new(self.rules.dialect, sql)
            .with_unescape(false)
            .tokenize();
        let mut tokens = tokens.unwrap_or_default();
        tokens.retain(|t| !matches!(t, Token::Whitespace(_)));
        let mut words = Words { left: &tokens };
        if !words.eat("CREATE") {
            return false;
        }
        let kinds = ["PROCEDURE", "FUNCTION", "TRIGGER", "EVENT"];
        let kind = words.position(&[&kinds[..], &["TABLE", "VIEW", "INDEX"]].concat());
        let routine = kind.is_some_and(|at| kinds.iter().any(|k| is(&words.left[at], k)));
        if routine {
            self.procedure(&words);
        }
        routine
    }

    /// Keeps a procedure for its calls. False if it is something else.
    pub(super) fn procedure(&mut self, words: &Words) -> bool {
        let mut words = words.clone();
        let Some(at) = words.position(&["PROCEDURE", "FUNCTION", "TRIGGER", "EVENT"]) else {
            return false;
        };
        words.left = &words.left[at..];
        if !words.eat("PROCEDURE") {
            return false;
        }
        let maybe = words.eat("IF NOT EXISTS");
        let (Some(name), Some(parameters)) = (words.name(), words.group()) else {
            return false;
        };
        if maybe && self.procedures.contains_key(&name) {
            return true;
        }
        let parameters = parameters.parts().into_iter().filter_map(|mut p| {
            p.eat_any(&["IN", "OUT", "INOUT"]);
            Some((p.name()?, None))
        });
        // Behind options such as `SQL SECURITY INVOKER`
        let body = match words.position(&["BEGIN"]) {
            Some(at) => words.left[at..].to_vec(),
            None => words.left.to_vec(),
        };
        let procedure = Procedure {
            parameters: parameters.collect(),
            changes: self.changes(&body),
            body,
        };
        self.procedures.insert(name, procedure);
        true
    }

    /// Keeps a function or a procedure of PostgreSQL for its calls.
    pub(super) fn function(&mut self, words: &Words) {
        let mut words = words.clone();
        words.eat("OR REPLACE");
        if !words.eat_any(&["FUNCTION", "PROCEDURE"]) {
            return;
        }
        let (Some(name), Some(parameters)) = (words.name(), words.group()) else {
            return;
        };
        let parts = parameters
            .parts()
            .into_iter()
            .filter(|p| !p.left.is_empty());
        let parameters = parts.enumerate().map(|(i, mut p)| {
            p.eat_any(&["IN", "OUT", "INOUT", "VARIADIC"]);
            // Without a name, there is only a type.
            let own = match p.left.len() {
                1 => None,
                _ => p.name(),
            };
            let at = p
                .left
                .iter()
                .position(|t| *t == Token::Eq || is(t, "DEFAULT"));
            let given = at.map(|at| p.left[at + 1..].to_vec());
            (own.unwrap_or(format!("${}", i + 1)), given)
        });
        let parameters = parameters.collect();
        let body = words.left.iter().rev().find_map(|t| match t {
            Token::DollarQuotedString(s) => Some(s.value.clone()),
            Token::SingleQuotedString(s) if s.contains(' ') => Some(s.replace("''", "'")),
            _ => None,
        });
        let tokens = Tokenizer::new(self.rules.dialect, &body.unwrap_or_default())
            .with_unescape(false)
            .tokenize();
        let mut body = tokens.unwrap_or_default();
        body.retain(|t| !matches!(t, Token::Whitespace(_)));
        let procedure = Procedure {
            parameters,
            changes: self.changes(&body),
            body,
        };
        self.procedures.insert(name, procedure);
    }

    /// `SELECT f(...)` and `PERFORM f(...)` of functions that change tables. False if there
    /// is none.
    pub(super) fn call_functions(&mut self, words: &Words) -> Result<bool, String> {
        let Some(name) = self.called(words.left) else {
            return Ok(false);
        };
        let mut words = words.clone();
        let named = ["CREATE", "DROP", "ALTER", "COMMENT", "GRANT", "REVOKE"];
        if named.iter().any(|w| words.clone().eat(w)) {
            return Ok(false);
        }
        let starts = words.eat_any(&["SELECT", "PERFORM"]);
        if starts && words.eat_sign(&Token::Mul) {
            words.eat("FROM");
        }
        for call in words.parts() {
            let mut own = call.clone();
            let (called, group) = (own.name(), own.group());
            let known = called.is_some_and(|c| self.procedures.contains_key(&c));
            if !starts || !known || group.is_none() || !own.left.is_empty() {
                return Err(format!("{NOT_KNOWN}: `{name}` is called for rows"));
            }
            self.call(call)?;
        }
        Ok(true)
    }

    pub(super) fn call(&mut self, mut words: Words) -> Result<(), String> {
        let name = words.name().ok_or(NOT_KNOWN)?;
        let Some(procedure) = self.procedures.get(&name).cloned() else {
            return Ok(());
        };
        if !procedure.changes {
            return Ok(());
        }
        if self.depth > 20 {
            return Err(format!("{NOT_KNOWN}: `{name}` calls itself"));
        }
        let given = words.group().map_or(vec![], |g| g.parts());
        let given: Vec<Words> = given.into_iter().filter(|g| !g.left.is_empty()).collect();
        // `f(name => 1)`
        let named = |own: &str| {
            given.iter().find_map(|g| {
                let mut g = g.clone();
                let same = g.name().as_deref() == Some(own);
                let sign = [Token::RArrow, Token::Assignment];
                (same && sign.iter().any(|t| g.eat_sign(t))).then_some(g.left)
            })
        };
        let any = given.iter().any(|g| g.left.contains(&Token::RArrow));
        let mut inner = Variables::new();
        for (i, (own, usual)) in procedure.parameters.iter().enumerate() {
            let place = given.get(i).map(|g| g.left).filter(|_| !any);
            let value = named(own).or(place).or(usual.as_deref());
            inner.insert(own.clone(), value.and_then(|v| self.expression(v)));
            inner.insert(format!("${}", i + 1), inner[own].clone());
        }
        // Variables with an `@` belong to the session.
        let mut outer = std::mem::take(&mut self.variables);
        let session = outer.iter().filter(|(n, _)| is_variable(n));
        self.variables = session.map(|(n, v)| (n.clone(), v.clone())).collect();
        self.variables.extend(inner);
        let (hidden, catching) = (
            std::mem::take(&mut self.hidden),
            std::mem::take(&mut self.catching),
        );
        self.inside = true;
        self.depth += 1;
        let done = self.run(&procedure.body);
        self.depth -= 1;
        (self.hidden, self.catching) = (hidden, catching);
        let inner = std::mem::take(&mut self.variables);
        outer.extend(inner.into_iter().filter(|(n, _)| is_variable(n)));
        self.variables = outer;
        done.map(|_| ())
    }

    /// Follows variables, prepared statements and calls. False if it is another statement.
    pub(super) fn prepared(&mut self, words: &Words) -> Result<bool, String> {
        let mut words = words.clone();
        if words.clone().eat("SET") {
            self.set(&words, false);
            return Ok(false);
        }
        if words.eat("CALL") {
            self.call(words)?;
            return Ok(true);
        }
        if words.clone().eat("CREATE") {
            return Ok(self.procedure(&words));
        }
        if words.clone().eat("SELECT") {
            let at = words.position(&["INTO"]);
            let after = at.and_then(|at| words.left.get(at + 1));
            if let (Some(at), Some(Token::Word(w))) = (at, after)
                && is_variable(&w.value)
            {
                self.select_into(&words, at);
            }
            if words.left.contains(&Token::Assignment) {
                self.select_assign(words);
            }
            return Ok(false);
        }
        if words.eat("PREPARE") {
            let name = words.name().ok_or(NOT_KNOWN)?;
            words.eat("FROM");
            let sql = self.expression(words.left).and_then(|v| v.shown());
            self.statements.insert(name, sql);
            return Ok(true);
        }
        if words.eat("EXECUTE") {
            let name = words.name().ok_or(NOT_KNOWN)?;
            let sql = self.statements.get(&name).cloned().flatten();
            let sql = sql.ok_or(format!("{NOT_KNOWN}: EXECUTE {name}"))?;
            self.inside = true;
            self.read(&sql)?;
            return Ok(true);
        }
        Ok(words.eat_any(&["DEALLOCATE PREPARE", "DROP PREPARE"]))
    }

    // ---- What the system tables have ----

    fn system_rows(&self, name: &str) -> Option<Vec<Row>> {
        let place = |key: &str| match (schema_part(key), self.current.as_deref()) {
            ("", None) => Value::Here,
            (schema, Some(current)) if schema == current => Value::Here,
            ("", Some(_)) if self.rules.is_postgres() => Value::text("public"),
            ("", Some(_)) => Value::Here,
            ("public", None) => Value::Here,
            (schema, _) => Value::text(schema),
        };
        let row = |values: Vec<(&str, Value)>| -> Row {
            let values = values.into_iter();
            values.map(|(n, v)| (n.to_string(), v)).collect()
        };
        let yes = |b: bool| Value::text(if b { "YES" } else { "NO" });
        let named = |i: &&super::Item| i.kind != Kind::Column && !i.name.is_empty();
        let is_index = |k: Kind| matches!(k, Kind::Primary | Kind::Unique | Kind::Index);
        let postgres = self.rules.is_postgres();
        let mut rows = vec![];
        let views = self.views.iter().map(|v| (v.0.as_str(), &v.1));
        match name {
            "information_schema.tables" => {
                let tables = self.tables.iter().map(|t| (t.name.as_str(), "BASE TABLE"));
                let kept = |sql: &str| sql.to_uppercase().contains("MATERIALIZED");
                let views = views.filter(|(_, sql)| !kept(sql));
                for (key, kind) in tables.chain(views.map(|(k, _)| (k, "VIEW"))) {
                    rows.push(row(vec![
                        ("table_schema", place(key)),
                        ("table_name", Value::text(last_part(key))),
                        ("table_type", Value::text(kind)),
                    ]));
                }
            }
            "information_schema.columns" => {
                for t in &self.tables {
                    let columns = t.items.iter().filter(|i| i.kind == Kind::Column);
                    for (i, c) in columns.enumerate() {
                        let (whole, mut base, length) = type_of(&c.text);
                        if postgres && base.ends_with(']') {
                            base = "ARRAY".into();
                        } else if postgres
                            && self
                                .before
                                .iter()
                                .any(|b| b.kind == "type" && self.has_type(c, &b.name))
                        {
                            base = "USER-DEFINED".into();
                        }
                        let null = !Words { left: &c.text }.has_all("NOT NULL");
                        rows.push(row(vec![
                            ("table_schema", place(&t.name)),
                            ("table_name", Value::text(last_part(&t.name))),
                            ("column_name", Value::text(&c.name)),
                            ("ordinal_position", Value::Number(i as f64 + 1.0)),
                            ("is_nullable", yes(null)),
                            ("data_type", Value::text(&base)),
                            ("column_type", Value::text(&whole)),
                            (
                                "character_maximum_length",
                                length
                                    .filter(|_| !postgres || base != "text")
                                    .map_or(Value::Null, Value::Number),
                            ),
                        ]));
                    }
                }
                for (view, reads) in &self.reads {
                    for (name, _) in reads.columns.iter().flatten() {
                        rows.push(row(vec![
                            ("table_schema", place(view)),
                            ("table_name", Value::text(last_part(view))),
                            ("column_name", Value::text(name)),
                        ]));
                    }
                }
            }
            "information_schema.statistics" if !postgres => {
                for t in &self.tables {
                    for i in t.items.iter().filter(|i| is_index(i.kind)) {
                        for (at, column) in super::columns_of(&i.text).iter().enumerate() {
                            let unique = i.kind != Kind::Index;
                            let name = match i.kind {
                                Kind::Primary => "PRIMARY",
                                _ => &i.name,
                            };
                            rows.push(row(vec![
                                ("table_schema", place(&t.name)),
                                ("index_schema", place(&t.name)),
                                ("table_name", Value::text(last_part(&t.name))),
                                ("index_name", Value::text(name)),
                                ("column_name", Value::text(column)),
                                ("seq_in_index", Value::Number(at as f64 + 1.0)),
                                ("non_unique", Value::Bool(!unique)),
                            ]));
                        }
                    }
                }
            }
            "information_schema.table_constraints"
            | "information_schema.key_column_usage"
            | "information_schema.referential_constraints"
            | "pg_constraint" => {
                for t in &self.tables {
                    for i in t.items.iter().filter(named) {
                        let (kind, letter) = match i.kind {
                            Kind::Primary => ("PRIMARY KEY", "p"),
                            Kind::Unique => ("UNIQUE", "u"),
                            Kind::Foreign => ("FOREIGN KEY", "f"),
                            Kind::Check => ("CHECK", "c"),
                            _ => continue,
                        };
                        if name.ends_with("referential_constraints") && i.kind != Kind::Foreign {
                            continue;
                        }
                        let own = match i.kind {
                            Kind::Primary if !postgres => "PRIMARY",
                            _ => &i.name,
                        };
                        let target = i.target.as_deref();
                        let target = target.map_or(Value::Null, |t| Value::text(last_part(t)));
                        let mut new = row(vec![
                            ("constraint_schema", place(&t.name)),
                            ("table_schema", place(&t.name)),
                            ("table_name", Value::text(last_part(&t.name))),
                            ("constraint_name", Value::text(own)),
                            ("constraint_type", Value::text(kind)),
                            ("referenced_table_name", target),
                            ("conname", Value::text(own)),
                            ("contype", Value::text(letter)),
                            ("conrelid", Value::text(&t.name)),
                            ("connamespace", place(&t.name)),
                        ]);
                        if !name.ends_with("key_column_usage") {
                            rows.push(new);
                            continue;
                        }
                        for column in super::columns_of(&i.text) {
                            new.insert("column_name".into(), Value::Text(column));
                            rows.push(new.clone());
                        }
                    }
                }
            }
            "pg_tables" => rows.extend(self.tables.iter().map(|t| {
                row(vec![
                    ("schemaname", place(&t.name)),
                    ("tablename", Value::text(last_part(&t.name))),
                ])
            })),
            "pg_indexes" | "pg_class" => {
                let mut indexes: Vec<(&str, &str)> = vec![];
                for t in &self.tables {
                    let items = t.items.iter().filter(|i| is_index(i.kind));
                    indexes.extend(items.map(|i| (t.name.as_str(), i.name.as_str())));
                }
                let own = self.indexes.iter();
                indexes.extend(own.map(|i| (i.table.as_str(), i.name.as_str())));
                let class = name == "pg_class";
                for (table, index) in indexes {
                    rows.push(row(match class {
                        true => vec![
                            ("relname", Value::text(index)),
                            ("oid", Value::text(&format!("{table} {index}"))),
                            ("relkind", Value::text("i")),
                            ("relnamespace", place(table)),
                        ],
                        false => vec![
                            ("schemaname", place(table)),
                            ("tablename", Value::text(last_part(table))),
                            ("indexname", Value::text(index)),
                        ],
                    }));
                }
                let tables = self.tables.iter().map(|t| {
                    let split = Words { left: &t.tail }.has("PARTITION") && t.parent.is_none();
                    (t.name.as_str(), if split { "p" } else { "r" })
                });
                let others = self.before.iter().filter(|b| b.kind == "sequence");
                let others = others.map(|b| (b.name.as_str(), "S"));
                let views = views.map(|(k, sql)| {
                    let kept = sql.to_uppercase().contains("MATERIALIZED");
                    (k, if kept { "m" } else { "v" })
                });
                for (key, kind) in tables.chain(views).chain(others).filter(|_| class) {
                    rows.push(row(vec![
                        ("relname", Value::text(last_part(key))),
                        ("oid", Value::text(key)),
                        ("relkind", Value::text(kind)),
                        ("relnamespace", place(key)),
                    ]));
                }
            }
            "pg_attribute" => {
                for t in &self.tables {
                    for c in t.items.iter().filter(|i| i.kind == Kind::Column) {
                        let null = !Words { left: &c.text }.has_all("NOT NULL");
                        rows.push(row(vec![
                            ("attrelid", Value::text(&t.name)),
                            ("attname", Value::text(&c.name)),
                            ("attnotnull", Value::Bool(!null)),
                            ("attisdropped", Value::Bool(false)),
                            ("attnum", Value::Number(1.0)),
                        ]));
                    }
                }
            }
            "pg_type" => {
                let usual = [
                    "bool",
                    "int2",
                    "int4",
                    "int8",
                    "float4",
                    "float8",
                    "numeric",
                    "text",
                    "varchar",
                    "bpchar",
                    "uuid",
                    "json",
                    "jsonb",
                    "date",
                    "time",
                    "timetz",
                    "timestamp",
                    "timestamptz",
                    "interval",
                    "bytea",
                    "inet",
                    "cidr",
                    "xml",
                    "money",
                    "name",
                    "bit",
                    "varbit",
                    "oid",
                    "point",
                    "tsvector",
                    "tsquery",
                ];
                let usual = usual
                    .iter()
                    .map(|n| (Value::text("pg_catalog"), n.to_string()));
                let own = self.before.iter().filter(|b| b.kind == "type");
                let own = own.map(|b| (place(&b.name), last_part(&b.name).to_string()));
                for (schema, name) in usual.chain(own) {
                    rows.push(row(vec![
                        ("typname", Value::text(&name)),
                        ("typnamespace", schema),
                        ("oid", Value::text(&name)),
                    ]));
                }
            }
            "information_schema.sequences" => {
                for other in self.before.iter().filter(|b| b.kind == "sequence") {
                    rows.push(row(vec![
                        ("sequence_schema", place(&other.name)),
                        ("sequence_name", Value::text(last_part(&other.name))),
                    ]));
                }
            }
            "information_schema.schemata" if postgres => {
                let own = self.before.iter().filter(|b| b.kind == "schema");
                let own = own.map(|b| b.name.as_str());
                for name in own.chain(["public", "pg_catalog", "information_schema"]) {
                    rows.push(row(vec![("schema_name", Value::text(name))]));
                }
            }
            "pg_namespace" => {
                let mut names: Vec<&str> =
                    self.tables.iter().map(|t| schema_part(&t.name)).collect();
                names.push("");
                names.sort();
                names.dedup();
                for name in names {
                    let value = place(format!("{name}.x").trim_start_matches('.'));
                    rows.push(row(vec![("nspname", value.clone()), ("oid", value)]));
                }
            }
            _ => return None,
        }
        Some(rows)
    }
}

/// `RAISE EXCEPTION`, which can also be left out, and `SIGNAL`
fn stops(own: &Words) -> Option<String> {
    let mut words = own.clone();
    let quiet = ["DEBUG", "LOG", "INFO", "NOTICE", "WARNING"];
    let stops = match words.eat("RAISE") {
        true => !words.eat_any(&quiet),
        // Those with `01` are only warnings.
        false => words.eat_any(&["SIGNAL", "RESIGNAL"]) && !words.text().contains("'01"),
    };
    stops.then(|| format!("the script stops itself here: {}", head(own.left)))
}

fn is_variable(name: &str) -> bool {
    name.starts_with('@') && !name.starts_with("@@")
}

fn head(tokens: &[Token]) -> String {
    text(tokens).chars().take(60).collect()
}

/// The part of the definition of a column that is its type.
pub(super) fn type_tokens(definition: &[Token]) -> &[Token] {
    let ends = [
        "NOT",
        "NULL",
        "DEFAULT",
        "COLLATE",
        "CHARACTER SET",
        "CHARSET",
        "AUTO_INCREMENT",
        "GENERATED",
        "COMMENT",
        "ON",
        "CHECK",
        "AS",
        "STORAGE",
        "COMPRESSION",
        "INVISIBLE",
    ];
    let end = (0..definition.len()).find(|i| {
        let words = Words {
            left: &definition[*i..],
        };
        ends.iter().any(|w| words.clone().eat(w))
    });
    &definition[..end.unwrap_or(definition.len())]
}

/// A type as a whole, without its length, and the length.
fn type_of(definition: &[Token]) -> (String, String, Option<f64>) {
    let own = type_tokens(definition);
    let mut words = Words { left: own };
    let (mut base, mut length) = (vec![], None);
    while let Some(first) = words.left.first() {
        if let Some(group) = words.group() {
            if let Some(Token::Number(n, _)) = group.left.first() {
                length = n.parse().ok();
            }
            continue;
        }
        base.push(first.to_string());
        words.left = &words.left[1..];
    }
    let mut base = base.join(" ").to_lowercase();
    base = base
        .replace(" [ ]", "[]")
        .replace(" unsigned", "")
        .replace(" zerofill", "");
    let letters = base.contains("char");
    let sizes = [
        ("tinytext", 255.0),
        ("text", 65_535.0),
        ("mediumtext", 16_777_215.0),
        ("longtext", 4_294_967_295.0),
    ];
    if let Some((_, size)) = sizes.iter().find(|(n, _)| *n == base) {
        // PostgreSQL has no length for it.
        return (base.clone(), base, Some(*size));
    }
    let whole = text(own).to_lowercase();
    let whole = whole
        .replace(" (", "(")
        .replace("( ", "(")
        .replace(" )", ")")
        .replace(" ,", ",")
        .replace(", ", ",");
    (whole, base, length.filter(|_| letters))
}
