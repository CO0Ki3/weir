//! Reads changelogs of Liquibase in XML, YAML, JSON and SQL: which change sets there
//! are, in which order, and which of them run for a database and its contexts. The
//! changes themselves become SQL in `liquibase.rs`. What Liquibase does was seen from
//! the SQL that it writes, which `scripts/fuzz_liquibase.py` compares with this.

use crate::rules::{Engine, Rules};
use roxmltree::{Document, ParsingOptions};
use saphyr_parser::{Event, Parser, ScalarStyle};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// An element of any of the formats.
#[derive(Debug, Clone, Default)]
pub struct Element {
    pub name: String,
    pub line: u64,
    pub attributes: Vec<(String, String)>,
    pub children: Vec<Element>,
    pub text: String,
    /// Where `text` starts.
    pub text_line: u64,
}

impl Element {
    /// An attribute, which can also be an element that holds only text.
    pub fn get(&self, name: &str) -> Option<&str> {
        let own = self.attributes.iter().find(|(n, _)| n == name);
        let inside = || {
            let child = self.children.iter().find(|c| c.name == name)?;
            (child.attributes.is_empty() && child.children.is_empty()).then_some(&child.text)
        };
        own.map(|(_, v)| v.as_str())
            .or_else(|| inside().map(|t| t.trim()))
            .filter(|v| !v.is_empty())
    }

    pub fn is(&self, name: &str) -> bool {
        self.get(name)
            .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    }

    pub fn child(&self, name: &str) -> Option<&Element> {
        self.children.iter().find(|c| c.name == name)
    }

    /// Elements of a kind, which YAML and JSON put into a list of their own, as in
    /// `columns: [{ column: ... }]`.
    pub fn all<'a>(&'a self, name: &'a str, list: &'a str) -> impl Iterator<Item = &'a Element> {
        let lists = self.children.iter().filter(move |c| c.name == list);
        let inside = lists.flat_map(|l| &l.children);
        let own = self.children.iter();
        own.chain(inside).filter(move |c| c.name == name)
    }

    fn expand(&mut self, replace: &impl Fn(&str) -> String) {
        self.attributes
            .iter_mut()
            .for_each(|(_, v)| *v = replace(v));
        self.text = replace(&self.text);
        self.children.iter_mut().for_each(|c| c.expand(replace));
    }
}

fn read_xml(text: &str) -> Result<Element, String> {
    let options = ParsingOptions {
        allow_dtd: true,
        ..ParsingOptions::default()
    };
    let document = Document::parse_with_options(text, options).map_err(|e| e.to_string())?;
    fn convert(node: roxmltree::Node) -> Element {
        let line = |at: usize| u64::from(node.document().text_pos_at(at).row);
        let texts = node.children().filter(|c| c.is_text());
        let first = texts.clone().next().map(|t| t.range().start);
        // As written behind `<`, without a prefix such as `ext:`
        let written = &node.document().input_text()[node.range().start + 1..];
        let ends = |c: char| c.is_whitespace() || c == '/' || c == '>';
        let name = written.split(ends).next().unwrap_or_default();
        Element {
            name: name.rsplit(':').next().unwrap_or(name).to_string(),
            line: line(node.range().start),
            attributes: node
                .attributes()
                .map(|a| (a.name().to_string(), a.value().to_string()))
                .collect(),
            children: node
                .children()
                .filter(|c| c.is_element())
                .map(convert)
                .collect(),
            text: texts.filter_map(|t| t.text()).collect(),
            text_line: line(first.unwrap_or(node.range().start)),
        }
    }
    Ok(convert(document.root_element()))
}

/// A value of YAML with its line.
#[derive(Debug, Clone)]
enum Value {
    Text(u64, String),
    /// `~`, or nothing at all.
    Null,
    List(u64, Vec<Value>),
    Map(u64, Vec<(String, Value)>),
}

fn read_yaml(text: &str) -> Result<Element, String> {
    let mut anchors: BTreeMap<usize, Value> = BTreeMap::new();
    let mut parser = Parser::new_from_str(text);
    let mut first = None;
    while let Some(event) = parser.next_event() {
        let (event, span) = event.map_err(|e| e.to_string())?;
        if matches!(
            event,
            Event::StreamStart
                | Event::StreamEnd
                | Event::DocumentStart(_)
                | Event::DocumentEnd
                | Event::Nothing
        ) {
            continue;
        }
        let value = read_value(event, span.start.line() as u64, &mut parser, &mut anchors)?;
        first.get_or_insert(value);
    }
    match first {
        Some(Value::Map(_, entries)) => {
            let root = entries.into_iter().find(|(k, _)| k == "databaseChangeLog");
            let (name, value) = root.ok_or("there is no databaseChangeLog in it")?;
            Ok(element(name, value))
        }
        _ => Err("there is no databaseChangeLog in it".into()),
    }
}

fn read_value<'a, T: saphyr_parser::Input>(
    event: Event<'a>,
    line: u64,
    parser: &mut Parser<'a, T>,
    anchors: &mut BTreeMap<usize, Value>,
) -> Result<Value, String> {
    let mut next = |anchors: &mut BTreeMap<usize, Value>| -> Result<Option<Value>, String> {
        let (event, span) = parser
            .next_event()
            .ok_or("the file ends too early")?
            .map_err(|e| e.to_string())?;
        match event {
            Event::SequenceEnd | Event::MappingEnd => Ok(None),
            event => read_value(event, span.start.line() as u64, parser, anchors).map(Some),
        }
    };
    let (value, anchor) = match event {
        Event::Alias(id) => return Ok(anchors.get(&id).cloned().unwrap_or(Value::Null)),
        Event::Scalar(text, style, anchor, _) => {
            let block = matches!(style, ScalarStyle::Literal | ScalarStyle::Folded);
            let empty = matches!(&*text, "" | "~" | "null") && style == ScalarStyle::Plain;
            let value = match empty {
                true => Value::Null,
                false => Value::Text(line + u64::from(block), text.into_owned()),
            };
            (value, anchor)
        }
        Event::SequenceStart(anchor, _) => {
            let mut items = vec![];
            while let Some(item) = next(anchors)? {
                items.push(item);
            }
            (Value::List(line, items), anchor)
        }
        Event::MappingStart(anchor, _) => {
            let mut entries: Vec<(String, Value)> = vec![];
            while let Some(key) = next(anchors)? {
                let value = next(anchors)?.ok_or("a key without a value")?;
                match (key, value) {
                    // `<<: *defaults`
                    (Value::Text(_, key), Value::Map(_, more)) if key == "<<" => {
                        let known = |k: &str| entries.iter().any(|(n, _)| n == k);
                        let more: Vec<_> = more.into_iter().filter(|(k, _)| !known(k)).collect();
                        entries.extend(more);
                    }
                    (Value::Text(_, key), value) => {
                        entries.retain(|(n, _)| *n != key);
                        entries.push((key, value));
                    }
                    _ => return Err(format!("line {line}: a key that is no text")),
                }
            }
            (Value::Map(line, entries), anchor)
        }
        _ => return Err(format!("line {line}: not understood")),
    };
    if anchor > 0 {
        anchors.insert(anchor, value.clone());
    }
    Ok(value)
}

fn element(name: String, value: Value) -> Element {
    let mut found = Element {
        name,
        ..Element::default()
    };
    match value {
        Value::Null => {}
        Value::Text(line, text) => {
            (found.line, found.text_line, found.text) = (line, line, text);
        }
        Value::Map(line, entries) => {
            found.line = line;
            for (key, value) in entries {
                match value {
                    // Long texts keep their line.
                    Value::Text(at, text) if text.contains('\n') => {
                        found.children.push(element(key, Value::Text(at, text)));
                    }
                    Value::Text(_, text) => found.attributes.push((key, text)),
                    Value::Null => {}
                    value => found.children.push(element(key, value)),
                }
            }
        }
        Value::List(line, items) => {
            found.line = line;
            for item in items {
                match item {
                    Value::Map(at, mut entries) if entries.len() == 1 => {
                        let (key, value) = entries.remove(0);
                        let mut child = element(key, value);
                        child.line = at;
                        found.children.push(child);
                    }
                    item => found.children.push(element("item".into(), item)),
                }
            }
        }
    }
    found
}

/// A change set that runs, with its changes in order.
#[derive(Debug, Clone)]
pub struct ChangeSet {
    pub file: String,
    pub line: u64,
    /// What Liquibase knows it by: the id, the author, and the file.
    pub key: (String, String, String),
    pub changes: Vec<Element>,
    pub modify: Vec<Element>,
    pub preconditions: Option<Element>,
    /// `runOrder` moves it to the start or the end.
    order: u8,
}

struct Property {
    name: String,
    value: String,
    /// The file that alone can use it.
    file: Option<PathBuf>,
}

struct Reader<'a> {
    rules: &'static Rules,
    contexts: &'a [String],
    /// The folder of the first file. Paths can start at it or at a folder around it.
    root: PathBuf,
    properties: Vec<Property>,
    sets: Vec<ChangeSet>,
    open: Vec<PathBuf>,
}

fn extension(path: &Path) -> String {
    let extension = path.extension().unwrap_or_default();
    extension.to_string_lossy().to_lowercase()
}

/// Whether a file is a changelog and not a dump or a plain migration.
pub fn is_changelog(path: &Path) -> bool {
    match extension(path).as_str() {
        "xml" | "yaml" | "yml" | "json" => path.is_file(),
        "sql" => std::fs::read_to_string(path).is_ok_and(|t| is_formatted(&t)),
        _ => false,
    }
}

fn is_formatted(sql: &str) -> bool {
    let first = sql.trim_start_matches('\u{feff}').lines();
    let first = first.map(str::trim).find(|l| !l.is_empty());
    let words = first.and_then(|l| l.strip_prefix("--")).unwrap_or_default();
    let words: Vec<String> = words
        .split_whitespace()
        .take(3)
        .map(str::to_lowercase)
        .collect();
    words == ["liquibase", "formatted", "sql"]
}

/// Reads a changelog and all that it includes. Without contexts, change sets run
/// whatever theirs are, as Liquibase does it.
pub fn read(
    path: &Path,
    rules: &'static Rules,
    contexts: &[String],
) -> Result<Vec<ChangeSet>, String> {
    let mut reader = Reader {
        rules,
        contexts,
        root: path.parent().map(Path::to_path_buf).unwrap_or_default(),
        properties: vec![],
        sets: vec![],
        open: vec![],
    };
    reader.file(path)?;
    reader.sets.sort_by_key(|s| s.order);
    Ok(reader.sets)
}

impl Reader<'_> {
    fn file(&mut self, path: &Path) -> Result<(), String> {
        let name = path.display().to_string();
        let fail = |e: String| format!("{name}: {e}");
        if self.open.iter().any(|p| p == path) {
            return Err(fail("it includes itself".into()));
        }
        let text = std::fs::read_to_string(path).map_err(|e| fail(e.to_string()))?;
        let text = text.trim_start_matches('\u{feff}');
        let root = match extension(path).as_str() {
            "xml" => read_xml(text),
            "yaml" | "yml" | "json" => read_yaml(text),
            "sql" => {
                self.open.push(path.to_path_buf());
                let done = self.sql_file(path, text);
                self.open.pop();
                return done;
            }
            other => Err(format!("a changelog cannot end in .{other}")),
        };
        let root = root.map_err(fail)?;
        if root.name != "databaseChangeLog" {
            return Err(fail("there is no databaseChangeLog in it".into()));
        }
        self.open.push(path.to_path_buf());
        let logical = root.get("logicalFilePath").map(String::from);
        for entry in root.children {
            let line = entry.line;
            let done = self.entry(path, logical.as_deref(), entry);
            // Files that are included name themselves.
            done.map_err(|e| match e.contains(": line ") || e.contains(": it ") {
                true => e,
                false => format!("{name}: line {line}: {e}"),
            })?;
        }
        self.open.pop();
        Ok(())
    }

    fn entry(&mut self, path: &Path, logical: Option<&str>, entry: Element) -> Result<(), String> {
        let mut entry = entry;
        entry.expand(&|t| self.replaced(t, path));
        match entry.name.as_str() {
            "property" => self.property(path, &entry),
            "changeSet" => self.change_set(path, logical, entry),
            "include" => {
                let file = entry.get("file").ok_or("include without a file")?;
                let relative = entry.is("relativeToChangelogFile");
                let found = self.find(file, relative, path)?;
                if self.runs(&entry) {
                    self.file(&found)?;
                }
                Ok(())
            }
            "includeAll" => self.include_all(path, &entry),
            // Checks of the server, and what nothing here depends on.
            _ => Ok(()),
        }
    }

    fn replaced(&self, text: &str, file: &Path) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find("${") {
            out.push_str(&rest[..at]);
            let Some(end) = rest[at..].find('}') else {
                break;
            };
            let name = &rest[at + 2..at + end];
            let own = |p: &&Property| {
                p.name == name && p.file.as_ref().is_none_or(|f| f.as_path() == file)
            };
            match self.properties.iter().find(own) {
                Some(p) => out.push_str(&p.value),
                None => out.push_str(&rest[at..at + end + 1]),
            }
            rest = &rest[at + end + 1..];
        }
        out.push_str(rest);
        out
    }

    fn property(&mut self, path: &Path, entry: &Element) -> Result<(), String> {
        if !self.runs(entry) {
            return Ok(());
        }
        let local = entry
            .get("global")
            .is_some_and(|g| g.eq_ignore_ascii_case("false"));
        let mut add = |name: &str, value: &str| {
            // The first one counts.
            self.properties.push(Property {
                name: name.trim().to_string(),
                value: value.trim().to_string(),
                file: local.then(|| path.to_path_buf()),
            });
        };
        if let Some(name) = entry.get("name") {
            let value = entry.attributes.iter().find(|(n, _)| n == "value");
            add(name, value.map_or("", |(_, v)| v.as_str()));
        } else if let Some(file) = entry.get("file") {
            let found = self.find(file, entry.is("relativeToChangelogFile"), path);
            let text = std::fs::read_to_string(found?).map_err(|e| format!("{file}: {e}"))?;
            let lines = text.lines().map(str::trim);
            for line in lines.filter(|l| !l.starts_with(['#', '!'])) {
                if let Some((name, value)) = line.split_once(['=', ':']) {
                    self.properties.push(Property {
                        name: name.trim().to_string(),
                        value: value.trim().to_string(),
                        file: local.then(|| path.to_path_buf()),
                    });
                }
            }
        }
        Ok(())
    }

    /// Finds an included file. Its path starts at the class path or a folder that only
    /// the application knows, so the folders around the first file are tried.
    fn find(&self, file: &str, relative: bool, from: &Path) -> Result<PathBuf, String> {
        let file = file.trim_start_matches("classpath*:");
        let file = file.trim_start_matches("classpath:");
        let file = file.trim_start_matches('/');
        let own = from.parent().unwrap_or(Path::new(""));
        if relative {
            let found = own.join(file);
            return found
                .exists()
                .then_some(found)
                .ok_or(format!("`{file}` is not there"));
        }
        let root = std::path::absolute(&self.root).unwrap_or(self.root.clone());
        let mut around = vec![self.root.join(file)];
        let mut up = self.root.clone();
        for _ in 1..root.ancestors().count() {
            up = match up.components().next_back() {
                Some(std::path::Component::Normal(_)) => up.parent().unwrap_or(&up).to_path_buf(),
                _ => up.join(".."),
            };
            around.push(up.join(file));
        }
        around.push(own.join(file));
        let found = around.into_iter().find(|p| p.exists());
        found.ok_or(format!(
            "`{file}` is not there, nor in a folder around the changelog"
        ))
    }

    fn include_all(&mut self, path: &Path, entry: &Element) -> Result<(), String> {
        let folder = entry.get("path").ok_or("includeAll without a path")?;
        if entry
            .get("filter")
            .or(entry.get("resourceFilter"))
            .is_some()
        {
            return Err("includeAll with a filter in Java is not understood".into());
        }
        let found = match self.find(folder, entry.is("relativeToChangelogFile"), path) {
            Ok(found) => found,
            Err(_) if entry.get("errorIfMissingOrEmpty") == Some("false") => return Ok(()),
            Err(e) => return Err(e),
        };
        if !self.runs(entry) {
            return Ok(());
        }
        let mut files = vec![];
        list(&found, &mut files).map_err(|e| format!("{}: {e}", found.display()))?;
        let known = ["xml", "yaml", "yml", "json", "sql"];
        files.retain(|f| known.contains(&extension(f).as_str()));
        if let Some(end) = entry.get("endsWithFilter") {
            files.retain(|f| f.to_string_lossy().ends_with(end));
        }
        // By the whole path, whatever the folder.
        files.sort_by_key(|f| f.to_string_lossy().replace('\\', "/"));
        files.iter().try_for_each(|f| self.file(f))
    }

    /// Whether something is for this database and these contexts.
    fn runs(&self, entry: &Element) -> bool {
        let context = entry.get("contextFilter").or(entry.get("context"));
        entry
            .get("dbms")
            .is_none_or(|d| is_for(d, self.rules.engine))
            && context.is_none_or(|c| self.contexts.is_empty() || holds(c, self.contexts))
    }

    fn change_set(
        &mut self,
        path: &Path,
        logical: Option<&str>,
        entry: Element,
    ) -> Result<(), String> {
        if !self.runs(&entry) || entry.is("ignore") {
            return Ok(());
        }
        let own = entry.get("logicalFilePath").or(logical);
        let file = path.strip_prefix(&self.root).unwrap_or(path);
        let file = file.to_string_lossy().replace('\\', "/");
        let text = |name: &str| entry.get(name).unwrap_or_default().to_string();
        let key = (text("id"), text("author"), own.map_or(file, String::from));
        let about = [
            "preConditions",
            "rollback",
            "modifySql",
            "validCheckSum",
            "comment",
            "changes",
        ];
        let (line, mut changes) = (entry.line, vec![]);
        let (mut modify, mut preconditions) = (vec![], None);
        for child in entry.children {
            match child.name.as_str() {
                "changes" => changes.extend(child.children),
                "modifySql" => modify.push(child),
                "preConditions" => preconditions = Some(child),
                name if about.contains(&name) => {}
                _ => changes.push(child),
            }
        }
        let order = match entry.attributes.iter().find(|(n, _)| n == "runOrder") {
            Some((_, o)) if o.eq_ignore_ascii_case("first") => 0,
            Some((_, o)) if o.eq_ignore_ascii_case("last") => 2,
            _ => 1,
        };
        for change in changes.iter_mut().filter(|c| c.name == "sqlFile") {
            let file = change.get("path").ok_or("sqlFile without a path")?;
            let found = self.find(file, change.is("relativeToChangelogFile"), path)?;
            let text = std::fs::read_to_string(&found);
            let text = text.map_err(|e| format!("{}: {e}", found.display()))?;
            change.children.push(Element {
                name: "sql".into(),
                text: self.replaced(&text, path),
                ..Element::default()
            });
        }
        self.sets.push(ChangeSet {
            file: path.display().to_string(),
            line,
            key,
            changes,
            modify,
            preconditions,
            order,
        });
        Ok(())
    }

    /// Reads SQL, which can hold change sets behind comments such as
    /// `--changeset bob:1 dbms:mysql`. Any other file is one change set.
    fn sql_file(&mut self, path: &Path, text: &str) -> Result<(), String> {
        let body = |line: u64, text: String| Element {
            name: "sql".into(),
            line,
            text,
            text_line: line,
            ..Element::default()
        };
        if !is_formatted(text) {
            let entry = Element {
                name: "changeSet".into(),
                line: 1,
                attributes: vec![
                    ("id".into(), "raw".into()),
                    ("author".into(), "includeAll".into()),
                ],
                children: vec![body(1, self.replaced(text, path))],
                ..Element::default()
            };
            return self.change_set(path, None, entry);
        }
        let mut set: Option<Element> = None;
        let mut logical = None;
        for (i, line) in text.lines().enumerate() {
            let at = i as u64 + 1;
            let comment = line.trim().strip_prefix("--").unwrap_or_default().trim();
            let (word, rest) = match comment.find(|c: char| c.is_whitespace() || c == ':') {
                Some(end) => (&comment[..end], comment[end..].trim_start_matches(':')),
                None => (comment, ""),
            };
            let own = |rest: &str| {
                let rest = self.replaced(rest, path);
                let mut found = Element {
                    line: at,
                    ..Element::default()
                };
                (found.attributes, found.text) = options(&rest);
                found
            };
            match word.to_lowercase().as_str() {
                "liquibase" => logical = own(rest).get("logicalFilePath").map(String::from),
                "changeset" => {
                    let mut entry = own(rest);
                    let (author, id) = split_name(&entry.text);
                    entry.name = "changeSet".into();
                    entry
                        .attributes
                        .extend([("id".into(), id), ("author".into(), author)]);
                    let mut sql = body(at + 1, String::new());
                    let delimiter = entry.get("endDelimiter").map(String::from);
                    sql.attributes
                        .extend(delimiter.map(|d| ("endDelimiter".to_string(), d)));
                    entry.text.clear();
                    entry.children.push(sql);
                    if let Some(done) = set.replace(entry) {
                        self.change_set(path, logical.as_deref(), done)?;
                    }
                }
                "property" if set.is_none() => self.property(path, &own(rest))?,
                "include" if set.is_none() => {
                    let mut entry = own(rest);
                    entry.name = "include".into();
                    self.entry(path, None, entry)?;
                }
                "includeall" if set.is_none() => {
                    let mut entry = own(rest);
                    entry.name = "includeAll".into();
                    self.entry(path, None, entry)?;
                }
                "preconditions" => {
                    let mut entry = own(rest);
                    entry.name = "preConditions".into();
                    set.iter_mut().for_each(|s| s.children.push(entry.clone()));
                }
                word if word.starts_with("precondition-") => {
                    let mut entry = own(rest);
                    // `precondition-table-exists` is `tableExists`.
                    let mut name = String::new();
                    for (i, part) in word["precondition-".len()..].split('-').enumerate() {
                        let (first, rest) = part.split_at(part.len().min(1));
                        let first = match i {
                            0 => first.to_string(),
                            _ => first.to_uppercase(),
                        };
                        name += &(first + rest);
                    }
                    entry.name = name;
                    let known = |(n, v): (String, String)| match n.as_str() {
                        "table" | "column" | "view" | "index" | "sequence" => {
                            (format!("{n}Name"), v)
                        }
                        _ => (n, v),
                    };
                    entry.attributes = entry.attributes.into_iter().map(known).collect();
                    let list = set.iter_mut().flat_map(|s| &mut s.children);
                    list.filter(|c| c.name == "preConditions")
                        .for_each(|c| c.children.push(entry.clone()));
                }
                // The way back
                "rollback" => {}
                _ => {
                    // MySQL takes `--x` for no comment, unlike Liquibase.
                    let line = match line.trim_start().strip_prefix("--") {
                        Some(comment) => format!("-- {comment}"),
                        None => self.replaced(line, path),
                    };
                    if let Some(sql) = set.as_mut().and_then(|s| s.children.first_mut()) {
                        sql.text.push_str(&line);
                    }
                }
            }
            if word.to_lowercase() != "changeset"
                && let Some(sql) = set.as_mut().and_then(|s| s.children.first_mut())
            {
                sql.text.push('\n');
            }
        }
        if let Some(done) = set {
            self.change_set(path, logical.as_deref(), done)?;
        }
        Ok(())
    }
}

/// `bob:1`, or `"bob b":"4 x"`
fn split_name(text: &str) -> (String, String) {
    let clean = |t: &str| t.trim().trim_matches('"').to_string();
    let mut quoted = false;
    let at = text.char_indices().find(|(_, c)| {
        quoted ^= *c == '"';
        *c == ':' && !quoted
    });
    match at {
        Some((at, _)) => (clean(&text[..at]), clean(&text[at + 1..])),
        None => (String::new(), clean(text)),
    }
}

/// Options such as `dbms:mysql context:"a b"`, and what is none, such as the name of a
/// change set or a query.
fn options(text: &str) -> (Vec<(String, String)>, String) {
    let mut words: Vec<String> = vec![];
    let mut quote = None;
    let mut word = String::new();
    for c in text.chars() {
        match quote {
            Some(q) if q == c => quote = None,
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c.is_whitespace() => {
                words.push(std::mem::take(&mut word));
                continue;
            }
            _ => {}
        }
        word.push(c);
    }
    words.push(word);
    let mut found = vec![];
    let mut other: Vec<String> = vec![];
    for (i, word) in words.into_iter().filter(|w| !w.is_empty()).enumerate() {
        match word.split_once(':') {
            // The first is the name.
            Some((key, value)) if i > 0 || is_option(key) => {
                let value = value.trim_matches(['"', '\'']);
                found.push((key.to_string(), value.to_string()));
            }
            _ => other.push(word),
        }
    }
    (found, other.join(" "))
}

fn is_option(key: &str) -> bool {
    let options = [
        "name",
        "value",
        "global",
        "dbms",
        "context",
        "contextFilter",
        "file",
        "path",
        "table",
        "column",
        "view",
        "index",
        "sequence",
        "tableName",
        "columnName",
        "viewName",
        "indexName",
        "onFail",
        "onError",
        "expectedResult",
        "relativeToChangelogFile",
        "logicalFilePath",
        "constraintName",
        "foreignKeyName",
        "primaryKeyName",
        "schemaName",
        "columnNames",
    ];
    options.contains(&key)
}

fn list(folder: &Path, found: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(folder)? {
        let path = entry?.path();
        match path.is_dir() {
            true => list(&path, found)?,
            false => found.push(path),
        }
    }
    Ok(())
}

/// `mysql,mariadb` or `!oracle`
pub fn is_for(list: &str, engine: Engine) -> bool {
    let name = match engine {
        Engine::MySql => "mysql",
        Engine::MariaDb => "mariadb",
        Engine::PostgreSql => "postgresql",
        Engine::SqlServer => "mssql",
        Engine::Sqlite => "sqlite",
        Engine::Oracle => "oracle",
    };
    let list = list.to_lowercase();
    let names: Vec<&str> = list.split(',').map(str::trim).collect();
    let not = |n: &&str| n.strip_prefix('!').map(str::trim) == Some(name);
    if names.iter().any(not) || names.contains(&"none") {
        return false;
    }
    let only = names.iter().any(|n| !n.starts_with('!') && !n.is_empty());
    !only || names.contains(&name) || names.contains(&"all")
}

/// Whether an expression such as `test and !(a or b)` holds. A comma means `or`.
pub fn holds(expression: &str, contexts: &[String]) -> bool {
    let spaced = expression
        .to_lowercase()
        .replace('(', " ( ")
        .replace(')', " ) ")
        .replace('!', " not ")
        .replace(',', " , ");
    let words: Vec<&str> = spaced.split_whitespace().collect();
    if words.is_empty() {
        return true;
    }
    fn any(words: &mut &[&str], contexts: &[String]) -> bool {
        let mut found = every(words, contexts);
        while let Some(("or" | ",", rest)) = words.split_first().map(|(w, r)| (*w, r)) {
            *words = rest;
            found |= every(words, contexts);
        }
        found
    }
    fn every(words: &mut &[&str], contexts: &[String]) -> bool {
        let mut found = one(words, contexts);
        while let Some(("and", rest)) = words.split_first().map(|(w, r)| (*w, r)) {
            *words = rest;
            found &= one(words, contexts);
        }
        found
    }
    fn one(words: &mut &[&str], contexts: &[String]) -> bool {
        let Some((word, rest)) = words.split_first() else {
            return false;
        };
        *words = rest;
        match *word {
            "not" => !one(words, contexts),
            "(" => {
                let found = any(words, contexts);
                *words = words.strip_prefix(&[")"]).unwrap_or(words);
                found
            }
            word => contexts.iter().any(|c| c.trim().eq_ignore_ascii_case(word)),
        }
    }
    any(&mut words.as_slice(), contexts)
}
