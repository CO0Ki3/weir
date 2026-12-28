//! Writes out the SQL that the XML mappers of MyBatis hold. Dynamic parts depend
//! on values that only the application knows, so each statement is written with
//! its optional parts in place, and again for other branches of a choice.

use crate::rules::{Engine, Rules};
use roxmltree::{Document, Node, ParsingOptions};
use std::collections::{BTreeMap, BTreeSet};

/// A mapper file and its text.
pub struct Source {
    pub path: String,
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
}

/// Choices are combined by position, not with each other.
const MAX_VARIANTS: usize = 8;
const MAX_DEPTH: usize = 60;

/// Stand for `#{...}`, and for the start and end of a `${...}`.
const PARAM: char = '\u{E000}';
const OPEN: char = '\u{E001}';
const CLOSE: char = '\u{E002}';

#[derive(Clone, Copy)]
enum Variant {
    /// Optional parts are in, and choices take the branch with this number.
    Full(usize),
    /// Optional parts are out.
    Bare,
}

type Fragments<'a, 'i> = BTreeMap<String, (Node<'a, 'i>, String)>;

struct Render<'r, 'a, 'i> {
    fragments: &'r Fragments<'a, 'i>,
    rules: &'static Rules,
    variant: Variant,
    /// The most branches that any choice has.
    branches: usize,
    problem: Option<String>,
}

/// With `bare`, each statement also comes without its optional parts.
pub fn extract(sources: &[Source], rules: &'static Rules, bare: bool) -> Result<Extracted, String> {
    let mut documents = vec![];
    for source in sources.iter().filter(|s| s.text.contains("<mapper")) {
        let options = ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        };
        let document = Document::parse_with_options(&source.text, options);
        let document = document.map_err(|e| format!("{}: {e}", source.path))?;
        if document.root_element().has_tag_name("mapper") {
            documents.push((source, document));
        }
    }
    let mut fragments = Fragments::new();
    for (_, document) in &documents {
        let root = document.root_element();
        let space = root.attribute("namespace").unwrap_or_default();
        for sql in root.children().filter(|n| n.has_tag_name("sql")) {
            if let Some(id) = sql.attribute("id")
                && fits(sql, rules)
            {
                let key = format!("{space}.{id}");
                // One for this database goes before one for all.
                if sql.has_attribute("databaseId") || !fragments.contains_key(&key) {
                    fragments.insert(key, (sql, space.to_string()));
                }
            }
        }
    }
    let mut found = Extracted::default();
    for (source, document) in &documents {
        let root = document.root_element();
        let space = root.attribute("namespace").unwrap_or_default();
        let kinds = ["select", "insert", "update", "delete"];
        let wanted = |n: &Node| kinds.iter().any(|k| n.has_tag_name(*k)) && fits(*n, rules);
        let own: BTreeSet<&str> = root
            .children()
            .filter(|n| wanted(n) && n.has_attribute("databaseId"))
            .filter_map(|n| n.attribute("id"))
            .collect();
        for node in root.children().filter(wanted) {
            let id = node.attribute("id").unwrap_or("?");
            if own.contains(id) && !node.has_attribute("databaseId") {
                continue;
            }
            let name = format!("{space}.{id}");
            let mut write = |node: Node, name: String| {
                let line = document.text_pos_at(node.range().start).row;
                let at = (source.path.clone(), line);
                statement(node, name, space, at, &fragments, rules, bare, &mut found);
            };
            write(node, name.clone());
            for (i, key) in node
                .children()
                .filter(|n| n.has_tag_name("selectKey"))
                .enumerate()
            {
                let number = if i == 0 {
                    String::new()
                } else {
                    (i + 1).to_string()
                };
                write(key, format!("{name}!selectKey{number}"));
            }
        }
    }
    Ok(found)
}

#[allow(clippy::too_many_arguments)]
fn statement(
    node: Node,
    name: String,
    space: &str,
    (path, line): (String, u32),
    fragments: &Fragments,
    rules: &'static Rules,
    bare: bool,
    found: &mut Extracted,
) {
    let mut seen: Vec<String> = vec![];
    let mut write = |variant: Variant, label: String| -> Result<usize, String> {
        let mut render = Render {
            fragments,
            rules,
            variant,
            branches: 1,
            problem: None,
        };
        let text = render.children(node, space, &BTreeMap::new(), 0);
        if text.contains(&format!("{OPEN}criterion.")) {
            return Err("its conditions come from Example objects".into());
        }
        if let Some(problem) = render.problem {
            return Err(problem);
        }
        let sql = fill_in(&text, rules);
        let sql = sql.trim().trim_end_matches(';').trim_end().to_string();
        if sql.starts_with('{') || node.attribute("statementType") == Some("CALLABLE") {
            return Err("it calls a procedure".into());
        }
        let plain = sql.split_whitespace().collect::<Vec<_>>().join(" ");
        if !sql.is_empty() && !seen.contains(&plain) {
            seen.push(plain);
            found.statements.push(Rendered {
                name: label,
                path: path.clone(),
                line,
                sql,
            });
        }
        Ok(render.branches)
    };
    let result = write(Variant::Full(0), name.clone()).and_then(|branches| {
        for i in 1..branches.min(MAX_VARIANTS) {
            write(Variant::Full(i), format!("{name}#{}", i + 1))?;
        }
        if bare {
            write(Variant::Bare, format!("{name}#bare"))?;
        }
        Ok(())
    });
    if let Err(reason) = result {
        found.skipped.push((name, reason));
    }
}

/// Names that projects give their databases in a `databaseIdProvider`.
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

fn is_this(rules: &Rules, name: &str) -> bool {
    aliases(rules).contains(&name.to_lowercase().as_str())
}

fn fits(node: Node, rules: &Rules) -> bool {
    node.attribute("databaseId")
        .is_none_or(|d| is_this(rules, d))
}

/// `a.b == 1` as the value, the operator and what it is compared with.
fn comparison(test: &str) -> Option<(&str, &str, &str)> {
    if [" and ", " or ", "&&", "||", "?"]
        .iter()
        .any(|w| test.contains(w))
    {
        return None;
    }
    let signs = [("==", "=="), ("!=", "!="), (" eq ", "=="), (" neq ", "!=")];
    signs.iter().find_map(|(sign, meaning)| {
        let (left, right) = test.split_once(sign)?;
        Some((left.trim(), *meaning, right.trim()))
    })
}

/// Whether two tests on the same value cannot both hold.
fn exclude_each_other(a: &str, b: &str) -> bool {
    let (Some((x, how, v)), Some((y, also, w))) = (comparison(a), comparison(b)) else {
        return false;
    };
    x == y
        && match (how, also) {
            ("==", "==") => v != w,
            ("==", "!=") | ("!=", "==") => v == w,
            _ => false,
        }
}

impl<'a, 'i> Render<'_, 'a, 'i> {
    fn children(
        &mut self,
        node: Node<'a, 'i>,
        space: &str,
        properties: &BTreeMap<String, String>,
        depth: usize,
    ) -> String {
        if depth > MAX_DEPTH {
            self.problem = Some("its fragments include each other".into());
            return String::new();
        }
        let mut out = String::new();
        let left_out = self.alternatives(node);
        for child in node.children() {
            if child.is_text() {
                out += &mark(child.text().unwrap_or_default(), properties);
            } else if child.is_element() && !left_out.contains(&child.id().get()) {
                out += &self.element(child, space, properties, depth + 1);
            }
        }
        out
    }

    /// `<if>` elements next to each other that cannot all hold, such as one for
    /// each value of a sort key, are a choice as well. Returns those not taken.
    fn alternatives(&mut self, node: Node<'a, 'i>) -> BTreeSet<u32> {
        // Which database it is can be told, so that is no choice.
        let ifs = node.children().filter(|n| {
            let test = n.attribute("test").unwrap_or_default();
            n.has_tag_name("if") && !test.contains("_databaseId")
        });
        let ifs: Vec<(u32, &str)> = ifs
            .map(|n| (n.id().get(), n.attribute("test").unwrap_or_default()))
            .collect();
        let mut groups: Vec<Vec<(u32, &str)>> = vec![];
        for (id, test) in ifs {
            let fitting = groups
                .iter_mut()
                .find(|g| g.iter().all(|(_, other)| exclude_each_other(test, other)));
            match fitting {
                Some(group) => group.push((id, test)),
                None => groups.push(vec![(id, test)]),
            }
        }
        let mut out = BTreeSet::new();
        for group in groups.iter().filter(|g| g.len() > 1) {
            self.branches = self.branches.max(group.len());
            if let Variant::Full(pick) = self.variant {
                let taken = group[pick % group.len()].0;
                out.extend(group.iter().map(|(id, _)| *id).filter(|id| *id != taken));
            }
        }
        out
    }

    fn element(
        &mut self,
        node: Node<'a, 'i>,
        space: &str,
        properties: &BTreeMap<String, String>,
        depth: usize,
    ) -> String {
        let attribute = |name: &str| node.attribute(name).unwrap_or_default();
        let known = ["include", "if", "choose", "where", "set", "trim", "foreach"];
        let kind = known.into_iter().find(|k| node.has_tag_name(*k));
        match kind.unwrap_or_default() {
            "include" => self.include(node, space, properties, depth),
            "if" => {
                let test = attribute("test");
                // This one can be told.
                if let Some(("_databaseId", how, value)) = comparison(test) {
                    let same = is_this(self.rules, value.trim_matches(['\'', '"']));
                    return match same == (how == "==") {
                        true => self.children(node, space, properties, depth),
                        false => String::new(),
                    };
                }
                match self.variant {
                    Variant::Full(_) => self.children(node, space, properties, depth),
                    Variant::Bare => String::new(),
                }
            }
            "choose" => {
                let named =
                    |name: &'static str| node.children().filter(move |n| n.has_tag_name(name));
                let mut options: Vec<Node> = named("when").collect();
                let otherwise = named("otherwise").next();
                options.extend(otherwise);
                self.branches = self.branches.max(options.len());
                let taken = match self.variant {
                    Variant::Full(_) if options.is_empty() => None,
                    Variant::Full(pick) => Some(options[pick % options.len()]),
                    Variant::Bare => otherwise,
                };
                taken.map_or(String::new(), |n| {
                    self.children(n, space, properties, depth)
                })
            }
            "where" => {
                let inner = self.children(node, space, properties, depth);
                let first = [
                    "AND ", "OR ", "AND\n", "OR\n", "AND\r", "OR\r", "AND\t", "OR\t",
                ];
                trim(&inner, "WHERE", &first, "", &[])
            }
            "set" => {
                // An UPDATE without any column would be no statement.
                let around = self.variant;
                if matches!(around, Variant::Bare) {
                    self.variant = Variant::Full(0);
                }
                let inner = self.children(node, space, properties, depth);
                self.variant = around;
                trim(&inner, "SET", &[","], "", &[","])
            }
            "trim" => {
                let inner = self.children(node, space, properties, depth);
                let list = |name: &str| -> Vec<&str> {
                    let list = node.attribute(name).into_iter();
                    list.flat_map(|l| l.split('|'))
                        .filter(|o| !o.is_empty())
                        .collect()
                };
                let (first, last) = (list("prefixOverrides"), list("suffixOverrides"));
                trim(
                    &inner,
                    attribute("prefix"),
                    &first,
                    attribute("suffix"),
                    &last,
                )
            }
            "foreach" => {
                // Twice, since one value would prove more than a list does.
                let inner = self.children(node, space, properties, depth);
                let (open, close) = (attribute("open"), attribute("close"));
                match node.attribute("separator") {
                    Some(separator) => format!("{open}{inner}{separator}{inner}{close}"),
                    None => format!("{open}{inner}{close}"),
                }
            }
            // <selectKey> is written as a statement of its own.
            _ => String::new(),
        }
    }

    fn include(
        &mut self,
        node: Node<'a, 'i>,
        space: &str,
        properties: &BTreeMap<String, String>,
        depth: usize,
    ) -> String {
        let refid = substitute(node.attribute("refid").unwrap_or_default(), properties);
        let local = format!("{space}.{refid}");
        let fragments = self.fragments;
        let Some((fragment, home)) = fragments.get(&local).or_else(|| fragments.get(&refid)) else {
            self.problem = Some(format!("fragment `{refid}` is not in the mappers"));
            return String::new();
        };
        let mut inner = properties.clone();
        for property in node.children().filter(|n| n.has_tag_name("property")) {
            let get = |name: &str| property.attribute(name).unwrap_or_default();
            inner.insert(get("name").into(), substitute(get("value"), properties));
        }
        self.children(*fragment, home, &inner, depth)
    }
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
    let mut out = String::new();
    let mut quote: Option<char> = None;
    let mut sorting = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            PARAM => out += value,
            OPEN => {
                let name: String = chars.by_ref().take_while(|c| *c != CLOSE).collect();
                if quote.is_some() {
                    out.push('x');
                    continue;
                }
                let before = out.trim_end();
                let word = last_word(before);
                let valued = before.ends_with(['=', '<', '>', '('])
                    && !last_word(before.trim_end_matches('(').trim_end())
                        .eq_ignore_ascii_case("from")
                    || [
                        "limit", "offset", "top", "like", "between", "interval", "in", "values",
                    ]
                    .contains(&word.to_lowercase().as_str());
                let glued = out.len() == before.len() && !before.ends_with([',', '(', '=']);
                let named = before.ends_with(|c: char| c.is_alphanumeric() || "_)`\"]".contains(c));
                let listed = before.strip_suffix('(').map(|b| last_word(b.trim_end()));
                if listed.is_some_and(|w| w.eq_ignore_ascii_case("in")) {
                    // More than one, as for <foreach>.
                    out += &format!("{value}, {value}");
                } else if valued {
                    out += value;
                } else if sorting && named && !glued && !word.eq_ignore_ascii_case("by") {
                    // ASC or DESC
                } else {
                    let name = name.split([',', '(']).next().unwrap_or_default();
                    let clean = |c: char| if c.is_ascii_alphanumeric() { c } else { '_' };
                    out += "mybatis_";
                    out.extend(name.chars().map(clean));
                }
            }
            _ => {
                match quote {
                    Some(q) if q == c => quote = None,
                    None if ['\'', '"', '`'].contains(&c) => quote = Some(c),
                    _ => {}
                }
                out.push(c);
                if quote.is_none() && !c.is_alphanumeric() && c != '_' {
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
    }
    out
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
