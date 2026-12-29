//! Writes out the SQL that the XML mappers of MyBatis hold. Dynamic parts depend
//! on values that only the application knows, so each statement is written with
//! its optional parts in place, and once for each branch of a choice.

use crate::rules::{Engine, Rules};
use crate::words::Lines;
use roxmltree::{Document, Node, ParsingOptions};
use std::collections::{BTreeMap, BTreeSet};

/// A mapper file and its text.
pub struct Source {
    pub path: String,
    /// Tells it from others when names repeat.
    pub label: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub name: String,
    pub path: String,
    pub line: u32,
    pub sql: String,
}

#[derive(Debug, Default)]
pub struct Extracted {
    pub statements: Vec<Rendered>,
    /// Statements that are left out, with the reason.
    pub skipped: Vec<(String, String)>,
    /// Mappers that are no XML.
    pub broken: Vec<String>,
}

const MAX_BRANCHES: usize = 16;
const MAX_DEPTH: usize = 60;

/// Stand for `#{...}`, and for the start and end of a `${...}`.
const PARAM: char = '\u{E000}';
const OPEN: char = '\u{E001}';
const CLOSE: char = '\u{E002}';

type Fragments<'a, 'i> = BTreeMap<String, Node<'a, 'i>>;

/// A place where only one of several parts is used: a `<choose>`, or `<if>`
/// elements that cannot all hold. Named by its first element.
#[derive(Clone, PartialEq, Eq)]
struct Choice {
    id: u32,
    /// The test of each part.
    tests: Vec<String>,
    /// The choice whose part it is in.
    outer: Option<u32>,
}

struct Render<'r, 'a, 'i> {
    fragments: &'r Fragments<'a, 'i>,
    rules: &'static Rules,
    /// Namespace of the statement. Fragments of others look for theirs here too.
    space: &'r str,
    /// Which part to take where, if not the usual one.
    picks: &'r BTreeMap<u32, usize>,
    /// Leaves out what is optional.
    bare: bool,
    /// Choices that were met.
    choices: Vec<Choice>,
    /// The choice whose part is being written.
    within: Option<u32>,
    /// Name and value of the index in the innermost `<foreach>`.
    index: Option<(String, usize)>,
    problem: Option<String>,
}

/// With `bare`, each statement also comes without its optional parts.
pub fn extract(sources: &[Source], rules: &'static Rules, bare: bool) -> Extracted {
    let mut found = Extracted::default();
    let mut documents = vec![];
    let looks_right = |s: &&Source| s.text.contains("<mapper") && s.text.contains("namespace");
    for source in sources.iter().filter(looks_right) {
        let options = ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        };
        match Document::parse_with_options(&source.text, options) {
            Ok(d) if d.root_element().has_tag_name("mapper") => documents.push((source, d)),
            Ok(_) => {}
            Err(e) => found.broken.push(format!("{}: {e}", source.path)),
        }
    }
    let mut fragments = Fragments::new();
    for (_, document) in &documents {
        let root = document.root_element();
        let space = root.attribute("namespace").unwrap_or_default();
        for sql in for_database(root, &["sql"], rules) {
            if let Some(id) = sql.attribute("id") {
                fragments.insert(format!("{space}.{id}"), sql);
            }
        }
    }
    let kinds = ["select", "insert", "update", "delete"];
    let mut homes_of = vec![];
    for (source, document) in &documents {
        let root = document.root_element();
        let lines = Lines::new(document.input_text());
        let space = root.attribute("namespace").unwrap_or_default();
        for node in for_database(root, &kinds, rules) {
            let name = format!("{space}.{}", node.attribute("id").unwrap_or("?"));
            let keys = for_database(node, &["selectKey"], rules);
            let keys = keys.into_iter().map(|k| (k, format!("{name}!selectKey")));
            for (node, name) in std::iter::once((node, name.clone())).chain(keys) {
                let line = lines.of(node.range().start);
                let written = Written {
                    node,
                    space,
                    fragments: &fragments,
                    rules,
                };
                if let Err(reason) = written.all(&name, bare, &mut |name, sql| {
                    found.statements.push(Rendered {
                        name,
                        path: source.path.clone(),
                        line,
                        sql,
                    })
                }) {
                    found.skipped.push((name, reason));
                }
                homes_of.resize(found.statements.len(), source.label.as_str());
            }
        }
    }
    // Two modules can have the same mapper, and a comparison goes by name.
    let mut homes: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (statement, label) in found.statements.iter().zip(&homes_of) {
        homes.entry(&statement.name).or_default().insert(*label);
    }
    let shared: Vec<bool> = {
        let names = found
            .statements
            .iter()
            .map(|s| homes[s.name.as_str()].len() > 1);
        names.collect()
    };
    for ((statement, label), shared) in found.statements.iter_mut().zip(&homes_of).zip(shared) {
        if shared {
            statement.name = format!("{} ({label})", statement.name);
        }
    }
    found
}

struct Written<'r, 'a, 'i> {
    node: Node<'a, 'i>,
    space: &'r str,
    fragments: &'r Fragments<'a, 'i>,
    rules: &'static Rules,
}

impl Written<'_, '_, '_> {
    fn once(
        &self,
        picks: &BTreeMap<u32, usize>,
        bare: bool,
    ) -> Result<(String, Vec<Choice>), String> {
        let mut render = Render {
            fragments: self.fragments,
            rules: self.rules,
            space: self.space,
            picks,
            bare,
            choices: vec![],
            within: None,
            index: None,
            problem: None,
        };
        let text = render.children(self.node, &BTreeMap::new(), 0);
        if text.contains(&format!("{OPEN}criterion.")) {
            return Err("its conditions come from Example objects".into());
        }
        if let Some(problem) = render.problem {
            return Err(problem);
        }
        let sql = fill_in(&text, self.rules);
        let sql = sql.trim().trim_end_matches(';').trim_end().to_string();
        if sql.starts_with('{') || self.node.attribute("statementType") == Some("CALLABLE") {
            return Err("it calls a procedure".into());
        }
        Ok((sql, render.choices))
    }

    /// Takes each part of each choice once, with the usual part everywhere else.
    /// Names say which part it is, not its place, since others can be added.
    fn all(
        &self,
        name: &str,
        bare: bool,
        write: &mut dyn FnMut(String, String),
    ) -> Result<(), String> {
        let (usual, choices) = self.once(&BTreeMap::new(), false)?;
        let mut write = |label: &str, sql: &str| {
            if !sql.is_empty() {
                let label = match label {
                    "" => name.to_string(),
                    label => format!("{name}[{label}]"),
                };
                write(label, sql.to_string());
            }
        };
        if choices.is_empty() {
            write("", &usual);
        }
        let mut open: Vec<(BTreeMap<u32, usize>, String, Choice)> = vec![];
        let start = choices.iter().filter(|c| c.outer.is_none()).rev();
        open.extend(start.map(|c| (BTreeMap::new(), String::new(), c.clone())));
        let mut count = 0;
        let mut left_out = false;
        while let Some((picks, around, choice)) = open.pop() {
            for (i, test) in choice.tests.iter().enumerate() {
                if count == MAX_BRANCHES {
                    left_out = true;
                    break;
                }
                count += 1;
                let mut picks = picks.clone();
                picks.insert(choice.id, i);
                let label = match around.as_str() {
                    "" => test.clone(),
                    around => format!("{around}; {test}"),
                };
                let (sql, met) = self.once(&picks, false)?;
                // Choices inside this part.
                let inside = |c: &Choice| c.outer == Some(choice.id);
                let inner: Vec<Choice> = met.into_iter().filter(inside).collect();
                if inner.is_empty() {
                    write(&label, &sql);
                }
                let inner = inner.into_iter().rev();
                open.extend(inner.map(|c| (picks.clone(), label.clone(), c)));
            }
        }
        if bare {
            let (sql, _) = self.once(&BTreeMap::new(), true)?;
            let plain = |sql: &str| sql.split_whitespace().collect::<Vec<_>>().join(" ");
            if plain(&sql) != plain(&usual) {
                write("nothing given", &sql);
            }
        }
        match left_out {
            true => Err(format!(
                "it has more than {MAX_BRANCHES} branches, and the rest is not written"
            )),
            false => Ok(()),
        }
    }
}

/// Names that projects give their databases in a `databaseIdProvider`, the best
/// fit first.
fn aliases(rules: &Rules) -> &'static [&'static str] {
    match rules.engine {
        Engine::MySql => &["mysql"],
        Engine::MariaDb => &["mariadb", "mysql"],
        Engine::PostgreSql => &["postgresql", "postgres", "pgsql", "pg"],
        Engine::SqlServer => &["sqlserver", "mssql", "microsoft sql server"],
        Engine::Sqlite => &["sqlite"],
        Engine::Oracle => &["oracle", "ora"],
    }
}

fn rank(rules: &Rules, name: &str) -> Option<usize> {
    let name = name.to_lowercase();
    aliases(rules).iter().position(|a| *a == name)
}

/// Elements for this database. Of several with one id, that is the one which
/// names it, or else the one for all.
fn for_database<'a, 'i>(parent: Node<'a, 'i>, kinds: &[&str], rules: &Rules) -> Vec<Node<'a, 'i>> {
    let place = |n: &Node| match n.attribute("databaseId") {
        Some(name) => rank(rules, name),
        None => Some(usize::MAX),
    };
    let mut best: BTreeMap<&str, usize> = BTreeMap::new();
    let nodes = parent.children();
    let nodes: Vec<Node> = nodes
        .filter(|n| kinds.iter().any(|k| n.has_tag_name(*k)))
        .collect();
    for node in &nodes {
        if let Some(place) = place(node) {
            let id = node.attribute("id").unwrap_or_default();
            let known = best.entry(id).or_insert(place);
            *known = place.min(*known);
        }
    }
    let fits = |n: &Node| {
        let id = n.attribute("id").unwrap_or_default();
        place(n).is_some_and(|p| best.get(id) == Some(&p))
    };
    nodes.into_iter().filter(fits).collect()
}

/// One comparison of a test. `right` is empty for a flag such as `newest`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Term {
    left: String,
    equal: bool,
    right: String,
}

impl Term {
    fn read(text: &str) -> Option<Term> {
        let text = text.trim();
        if text.is_empty() || text.contains(['(', ')', '?', '<', '>']) && !text.contains("()") {
            return None;
        }
        let signs = [
            ("==", true),
            ("!=", false),
            (" eq ", true),
            (" neq ", false),
        ];
        let found = signs.iter().find_map(|(sign, equal)| {
            let (left, right) = text.split_once(sign)?;
            // The two kinds of quotes mean the same.
            let right = right.trim().trim_end_matches(".toString()");
            let right = right.replace('"', "'");
            Some(Term {
                left: left.trim().into(),
                equal: *equal,
                right,
            })
        });
        found.or_else(|| {
            let bare = text.strip_prefix('!').or_else(|| text.strip_prefix("not "));
            let left = bare.unwrap_or(text).trim();
            (!left.contains([' ', '&', '|'])).then(|| Term {
                left: left.into(),
                equal: bare.is_none(),
                right: String::new(),
            })
        })
    }

    fn negated(&self) -> Term {
        Term {
            equal: !self.equal,
            ..self.clone()
        }
    }

    /// Whether both cannot hold.
    fn excludes(&self, other: &Term) -> bool {
        self.left == other.left
            && match (self.equal, other.equal) {
                (true, true) => self.right != other.right,
                (false, false) => false,
                _ => self.right == other.right,
            }
    }
}

/// The terms between `and` or between `or`, if a test has only one of them.
fn terms(test: &str, word: &str, sign: &str) -> Option<BTreeSet<Term>> {
    let text = test.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = text.replace(sign, &format!(" {word} "));
    let word = format!(" {word} ");
    let parts = text.split(word.as_str()).map(Term::read);
    let parts: BTreeSet<Term> = parts.collect::<Option<_>>()?;
    let other = |t: &Term| {
        [" and ", " or ", "&&", "||"]
            .iter()
            .any(|w| t.right.contains(w))
    };
    (!parts.iter().any(other)).then_some(parts)
}

fn exclude_each_other(a: &str, b: &str) -> bool {
    let all = |t: &str| terms(t, "and", "&&");
    let any = |t: &str| terms(t, "or", "||");
    // A term of each that rule each other out.
    if let (Some(a), Some(b)) = (all(a), all(b))
        && a.iter().any(|x| b.iter().any(|y| x.excludes(y)))
    {
        return true;
    }
    // One is exactly what the other is not.
    let opposite = |a: &str, b: &str| {
        let turned = |set: BTreeSet<Term>| set.iter().map(Term::negated).collect::<BTreeSet<_>>();
        matches!((all(a), any(b)), (Some(a), Some(b)) if a == turned(b.clone()))
    };
    opposite(a, b) || opposite(b, a)
}

impl<'a, 'i> Render<'_, 'a, 'i> {
    /// Text of the parts, with a space in between, as MyBatis joins them.
    fn children(
        &mut self,
        node: Node<'a, 'i>,
        properties: &BTreeMap<String, String>,
        depth: usize,
    ) -> String {
        if depth > MAX_DEPTH {
            self.problem = Some("its fragments include each other".into());
            return String::new();
        }
        let mut out = String::new();
        let (left_out, groups) = self.alternatives(node);
        let around = self.within;
        for child in node.children() {
            let part = if child.is_text() {
                mark(child.text().unwrap_or_default(), properties)
            } else if child.is_element() && !left_out.contains(&child.id().get()) {
                self.within = groups.get(&child.id().get()).copied().or(around);
                let part = self.element(child, properties, depth + 1);
                self.within = around;
                part
            } else {
                continue;
            };
            if !out.is_empty() && !part.is_empty() {
                out.push(' ');
            }
            out += &part;
        }
        out
    }

    /// What a test comes to where that does not depend on the caller.
    fn known(&self, test: &str) -> Option<bool> {
        if let Some((name, value)) = &self.index
            && let Some(rest) = test.trim().strip_prefix(name.as_str())
        {
            let rest: String = rest.split_whitespace().collect();
            match rest.as_str() {
                ">0" | "gt0" | "!=0" | "neq0" => return Some(*value > 0),
                "==0" | "eq0" => return Some(*value == 0),
                _ => {}
            }
        }
        if !test.contains("_databaseId") {
            return None;
        }
        let holds = |t: &Term| {
            let same = rank(self.rules, t.right.trim_matches('\'')).is_some();
            (t.left == "_databaseId").then_some(same == t.equal)
        };
        if let Some(terms) = terms(test, "and", "&&") {
            let values: Vec<Option<bool>> = terms.iter().map(holds).collect();
            return match values.contains(&Some(false)) {
                true => Some(false),
                false => values.iter().all(|v| *v == Some(true)).then_some(true),
            };
        }
        let values: Vec<Option<bool>> = terms(test, "or", "||")?.iter().map(holds).collect();
        match values.contains(&Some(true)) {
            true => Some(true),
            false => values.iter().all(|v| *v == Some(false)).then_some(false),
        }
    }

    /// Notes a choice and says which part to take.
    fn choose(&mut self, id: u32, tests: Vec<String>, usual: usize) -> usize {
        let picked = self.picks.get(&id).copied();
        if tests.len() > 1 {
            let choice = Choice {
                id,
                tests,
                outer: self.within,
            };
            if !self.choices.contains(&choice) {
                self.choices.push(choice);
            }
        }
        picked.unwrap_or(usual)
    }

    /// `<if>` elements next to each other that cannot all hold, such as one for
    /// each value of a sort key, are a choice as well. Returns those not taken,
    /// and the choice that each taken one belongs to.
    fn alternatives(&mut self, node: Node<'a, 'i>) -> (BTreeSet<u32>, BTreeMap<u32, u32>) {
        let mut groups: Vec<Vec<(u32, &str)>> = vec![];
        for part in node.children().filter(|n| n.has_tag_name("if")) {
            let test = part.attribute("test").unwrap_or_default();
            if self.known(test).is_some() {
                continue;
            }
            let fitting = groups
                .iter_mut()
                .find(|g| g.iter().all(|(_, other)| exclude_each_other(test, other)));
            match fitting {
                Some(group) => group.push((part.id().get(), test)),
                None => groups.push(vec![(part.id().get(), test)]),
            }
        }
        let mut out = BTreeSet::new();
        let mut chosen = BTreeMap::new();
        let bare = self.bare;
        for group in groups.iter().filter(|g| g.len() > 1 && !bare) {
            let tests = group.iter().map(|(_, test)| shown(test)).collect();
            let taken = self.choose(group[0].0, tests, 0);
            chosen.extend(group.get(taken).map(|(id, _)| (*id, group[0].0)));
            let others = group.iter().enumerate().filter(|(i, _)| *i != taken);
            out.extend(others.map(|(_, (id, _))| *id));
        }
        (out, chosen)
    }

    fn element(
        &mut self,
        node: Node<'a, 'i>,
        properties: &BTreeMap<String, String>,
        depth: usize,
    ) -> String {
        let attribute =
            |name: &str| substitute(node.attribute(name).unwrap_or_default(), properties);
        let known = ["include", "if", "choose", "where", "set", "trim", "foreach"];
        let kind = known.into_iter().find(|k| node.has_tag_name(*k));
        match kind.unwrap_or_default() {
            "include" => self.include(node, properties, depth),
            "if" => match self.known(&attribute("test")).unwrap_or(!self.bare) {
                true => self.children(node, properties, depth),
                false => String::new(),
            },
            "choose" => {
                let mut options: Vec<(Node, String)> = vec![];
                let mut settled = false;
                for when in node.children().filter(|n| n.has_tag_name("when")) {
                    let test = attribute_of(when, "test", properties);
                    let holds = self.known(&test);
                    if holds != Some(false) && !settled {
                        options.push((when, shown(&test)));
                        settled = holds == Some(true);
                    }
                }
                let otherwise = node.children().find(|n| n.has_tag_name("otherwise"));
                let otherwise = otherwise.filter(|_| !settled);
                options.extend(otherwise.map(|n| (n, "otherwise".to_string())));
                if self.bare && !(settled && options.len() == 1) {
                    return otherwise
                        .map_or(String::new(), |n| self.children(n, properties, depth));
                }
                // The part for all other cases stays the usual one when some are added.
                let usual = if otherwise.is_some() {
                    options.len() - 1
                } else {
                    0
                };
                let tests = options.iter().map(|(_, test)| test.clone()).collect();
                let taken = self.choose(node.id().get(), tests, usual);
                let taken = options.get(taken).map(|(n, _)| *n);
                let around = self.within;
                if options.len() > 1 {
                    self.within = Some(node.id().get());
                }
                let text = taken.map_or(String::new(), |n| self.children(n, properties, depth));
                self.within = around;
                text
            }
            "where" => {
                let inner = self.children(node, properties, depth);
                let first = [
                    "AND ", "OR ", "AND\n", "OR\n", "AND\r", "OR\r", "AND\t", "OR\t",
                ];
                trim(&inner, "WHERE", &first, "", &[])
            }
            "set" => {
                // An UPDATE without any column would be no statement.
                let around = std::mem::replace(&mut self.bare, false);
                let inner = self.children(node, properties, depth);
                self.bare = around;
                trim(&inner, "SET", &[","], "", &[","])
            }
            "trim" => {
                let inner = self.children(node, properties, depth);
                let (first, last) = (attribute("prefixOverrides"), attribute("suffixOverrides"));
                let list = |text: &'_ str| -> Vec<String> {
                    let parts = text.split('|').filter(|o| !o.is_empty());
                    parts.map(str::to_string).collect()
                };
                let (first, last) = (list(&first), list(&last));
                let first: Vec<&str> = first.iter().map(String::as_str).collect();
                let last: Vec<&str> = last.iter().map(String::as_str).collect();
                trim(
                    &inner,
                    &attribute("prefix"),
                    &first,
                    &attribute("suffix"),
                    &last,
                )
            }
            "foreach" => {
                // Twice, since one value would prove more than a list does.
                let name = attribute("index");
                let mut around = self.index.take();
                let mut parts = vec![];
                for i in 0..2 {
                    self.index = (!name.is_empty()).then(|| (name.clone(), i));
                    parts.push(self.children(node, properties, depth));
                }
                self.index = around.take();
                let separator = attribute("separator");
                let separator = if separator.is_empty() {
                    " ".into()
                } else {
                    separator
                };
                format!(
                    "{}{}{}",
                    attribute("open"),
                    parts.join(&separator),
                    attribute("close")
                )
            }
            // <selectKey> is written as a statement of its own.
            _ => String::new(),
        }
    }

    fn include(
        &mut self,
        node: Node<'a, 'i>,
        properties: &BTreeMap<String, String>,
        depth: usize,
    ) -> String {
        let refid = attribute_of(node, "refid", properties);
        let local = format!("{}.{refid}", self.space);
        let fragments = self.fragments;
        let Some(fragment) = fragments.get(&local).or_else(|| fragments.get(&refid)) else {
            self.problem = Some(format!("fragment `{refid}` is not in the mappers"));
            return String::new();
        };
        let mut inner = properties.clone();
        for property in node.children().filter(|n| n.has_tag_name("property")) {
            let name = property.attribute("name").unwrap_or_default();
            inner.insert(name.into(), attribute_of(property, "value", properties));
        }
        self.children(*fragment, &inner, depth)
    }
}

fn attribute_of(node: Node, name: &str, properties: &BTreeMap<String, String>) -> String {
    substitute(node.attribute(name).unwrap_or_default(), properties)
}

/// A test on one line, as part of a name.
fn shown(test: &str) -> String {
    test.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What `<trim>` does: overrides are cut at the ends, whatever their case.
fn trim(text: &str, prefix: &str, first: &[&str], suffix: &str, last: &[&str]) -> String {
    let mut text = text.trim();
    if text.is_empty() {
        return String::new();
    }
    let starts = |t: &str, o: &str| {
        t.get(..o.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(o))
    };
    if let Some(found) = first.iter().find(|o| starts(text, o)) {
        text = &text[found.trim().len()..];
    }
    let ends = |t: &str, o: &str| {
        let from = t.len().checked_sub(o.len());
        from.and_then(|f| t.get(f..))
            .is_some_and(|tail| tail.eq_ignore_ascii_case(o))
    };
    if let Some(found) = last.iter().find(|o| ends(text, o) || ends(text, o.trim())) {
        text = text[..text.len() - found.trim().len()].trim_end();
    }
    // Leaves a line of its own to a comment at the end.
    format!(" {prefix} {} {suffix} ", text.trim_start())
}

/// Puts in the properties that an `<include>` hands over.
fn substitute(text: &str, properties: &BTreeMap<String, String>) -> String {
    let mut out = text.to_string();
    for (name, value) in properties {
        out = out.replace(&format!("${{{name}}}"), value);
    }
    out
}

/// Replaces `#{...}` and `${...}` by marks.
fn mark(text: &str, properties: &BTreeMap<String, String>) -> String {
    let text = substitute(text, properties);
    let mut out = String::new();
    let mut rest = text.as_str();
    while let Some(at) = rest.find(['#', '$']) {
        out += &rest[..at];
        let here = &rest[at..];
        let body = here[1..].strip_prefix('{').and_then(|b| b.split_once('}'));
        let Some((inside, after)) = body else {
            out += &here[..1];
            rest = &here[1..];
            continue;
        };
        if here.starts_with('#') {
            out.push(PARAM);
        } else {
            out.push(OPEN);
            out += inside.trim();
            out.push(CLOSE);
        }
        rest = after;
    }
    out + rest
}

/// Writes values as placeholders. Text that the application pastes in is a value
/// where one belongs, and elsewhere a name that no table has.
fn fill_in(text: &str, rules: &Rules) -> String {
    let value = match rules.engine {
        Engine::PostgreSql => "$1",
        Engine::Oracle => ":1",
        Engine::SqlServer => "@p1",
        _ => "?",
    };
    let part = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::new();
    // The end of what is not looked into: a quote, or a comment.
    let mut until: Option<&str> = None;
    let mut sorting = false;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let mut step = c.len_utf8();
        if let Some(end) = until {
            if rest.starts_with(end) {
                out += end;
                rest = &rest[end.len()..];
                until = None;
                continue;
            }
        } else {
            let starts = [
                ("--", "\n"),
                ("/*", "*/"),
                ("'", "'"),
                ("\"", "\""),
                ("`", "`"),
            ];
            if let Some((start, end)) = starts.iter().find(|(start, _)| rest.starts_with(start)) {
                out += start;
                rest = &rest[start.len()..];
                until = Some(end);
                continue;
            }
        }
        match c {
            PARAM => {
                out += if until.is_some() { "?" } else { value };
                // `$1and` would be one word.
                if rest[step..].starts_with(part) {
                    out.push(' ');
                }
            }
            OPEN => {
                let end = rest.find(CLOSE).unwrap_or(rest.len() - CLOSE.len_utf8());
                let name = &rest[step..end];
                step = end + CLOSE.len_utf8();
                let name = name.split([',', '(']).next().unwrap_or_default();
                let clean = |c: char| if c.is_ascii_alphanumeric() { c } else { '_' };
                let name: String = name.chars().map(clean).collect();
                let name = format!("mybatis_{name}");
                if let Some(end) = until {
                    out += if end == "'" { "x" } else { &name };
                } else {
                    paste(&mut out, &name, value, sorting);
                }
            }
            _ => {
                out.push(c);
                if until.is_none() && !part(c) {
                    let words = out.trim_end();
                    let word = last_word(words).to_lowercase();
                    if word == "by" {
                        let before = words[..words.len() - 2].trim_end();
                        sorting = last_word(before).eq_ignore_ascii_case("order");
                    } else if ["limit", "from", "where", "select", "union"].contains(&word.as_str())
                    {
                        sorting = false;
                    }
                }
            }
        }
        rest = &rest[step..];
    }
    out
}

/// Adds the text of a `${...}`, going by what stands in front.
fn paste(out: &mut String, name: &str, value: &str, sorting: bool) {
    let before = out.trim_end();
    let word = last_word(before).to_lowercase();
    let list = before
        .strip_suffix('(')
        .map(|b| last_word(b.trim_end()).to_lowercase());
    let glued = out.len() == before.len() && !before.ends_with([',', '(', '=']);
    let named = before.ends_with(|c: char| c.is_alphanumeric() || "_)`\"]".contains(c));
    if list.as_deref() == Some("in") {
        // More than one, as for <foreach>.
        *out += &format!("{value}, {value}");
    } else if list.as_deref() == Some("values")
        || before.ends_with(['=', '<', '>'])
        || ["limit", "offset", "top", "like", "between", "interval"].contains(&word.as_str())
    {
        *out += value;
    } else if sorting && named && !glued && word != "by" {
        // ASC or DESC
    } else {
        *out += name;
    }
}

fn last_word(text: &str) -> &str {
    let part = |c: char| c.is_alphanumeric() || c == '_';
    let start = text
        .char_indices()
        .rev()
        .take_while(|(_, c)| part(*c))
        .last();
    start.map_or("", |(i, _)| &text[i..])
}
