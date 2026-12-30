//! Reads changelogs of Liquibase in XML, YAML, JSON and SQL: which change sets there
//! are, in which order, and which of them run for a database and its contexts. The
//! changes themselves become SQL in `liquibase.rs`. What Liquibase does was seen from
//! the SQL that it writes, which `scripts/fuzz_liquibase.py` compares with this.

use crate::rules::{Engine, Rules};
use crate::words::Lines;
use roxmltree::{Document, ParsingOptions};
use saphyr_parser::{Event, Parser, ScalarStyle};
use std::cell::OnceCell;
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
    /// An attribute as it is written, even if it is empty. Capital letters in its name make
    /// no difference.
    pub fn raw(&self, name: &str) -> Option<&str> {
        let mut all = self.attributes.iter();
        all.find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// An attribute, which can also be an element that holds only text.
    pub fn get(&self, name: &str) -> Option<&str> {
        let own = self.raw(name);
        let inside = || {
            let mut children = self.children.iter();
            let child = children.find(|c| c.name.eq_ignore_ascii_case(name))?;
            (child.attributes.is_empty() && child.children.is_empty()).then_some(&child.text)
        };
        own.or_else(|| inside().map(|t| t.trim()))
            .filter(|v| !v.is_empty())
    }

    pub fn is(&self, name: &str) -> bool {
        self.get(name).is_some_and(is_yes)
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

/// A path in a message. GitHub and Liquibase write `/` on Windows, too.
pub fn shown(path: &Path) -> String {
    let path = path.display().to_string();
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path
    }
}

/// XML allows `1`, and YAML several words.
pub fn is_yes(value: &str) -> bool {
    let yes = ["true", "yes", "on", "1", "y", "t"];
    yes.contains(&value.to_lowercase().as_str())
}

pub fn is_no(value: &str) -> bool {
    let no = ["false", "no", "off", "0", "n", "f"];
    no.contains(&value.to_lowercase().as_str())
}

/// Reads a text that can start with a mark, or be in Latin-1.
fn read_text(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", shown(path)))?;
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(e) => e.into_bytes().into_iter().map(char::from).collect(),
    };
    Ok(match text.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_string(),
        None => text,
    })
}

fn read_xml(text: &str) -> Result<Element, String> {
    let options = ParsingOptions {
        allow_dtd: true,
        ..ParsingOptions::default()
    };
    let document = Document::parse_with_options(text, options).map_err(|e| e.to_string())?;
    fn convert(node: roxmltree::Node, lines: &Lines) -> Element {
        let line = |at: usize| u64::from(lines.of(at));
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
                .map(|c| convert(c, lines))
                .collect(),
            text: {
                // A comment in between takes lines, too.
                let (mut text, mut at) = (String::new(), first.map_or(0, line));
                for part in texts {
                    let start = line(part.range().start);
                    while at < start {
                        text.push('\n');
                        at += 1;
                    }
                    let own = part.text().unwrap_or_default();
                    text.push_str(own);
                    at += own.matches('\n').count() as u64;
                }
                text
            },
            text_line: line(first.unwrap_or(node.range().start)),
        }
    }
    let lines = Lines::new(document.input_text());
    Ok(convert(document.root_element(), &lines))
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
                    // Mostly one key, but several mean the same as several items.
                    Value::Map(at, entries) => {
                        for (key, value) in entries {
                            let mut child = element(key, value);
                            child.line = child.line.max(at);
                            found.children.push(child);
                        }
                    }
                    item => found.children.push(element("item".into(), item)),
                }
            }
        }
    }
    found
}

/// The id, the author, and the file of a change set.
pub type Key = (String, String, String);

/// A change set that runs, with its changes in order.
#[derive(Debug, Clone)]
pub struct ChangeSet {
    pub file: String,
    pub line: u64,
    /// What Liquibase knows it by.
    pub key: Key,
    pub changes: Vec<Element>,
    /// `runAlways`, and `runOnChange`
    pub always: bool,
    pub on_change: bool,
    /// `failOnError="false"`: the ones behind it run even if it fails.
    pub can_fail: bool,
    pub modify: Vec<Element>,
    pub preconditions: Option<Element>,
    /// `runOrder` moves it to the start or the end.
    order: u8,
}

impl ChangeSet {
    /// What it does, without where that stands.
    pub fn content(&self) -> String {
        fn write(e: &Element, out: &mut String) {
            let mut attributes = e.attributes.clone();
            attributes.retain(|(n, _)| n != "file");
            attributes.sort();
            let text: Vec<&str> = e.text.split_whitespace().collect();
            out.push_str(&format!("<{} {attributes:?} {}", e.name, text.join(" ")));
            e.children.iter().for_each(|c| write(c, out));
            out.push('>');
        }
        let mut out = String::new();
        self.changes
            .iter()
            .chain(&self.modify)
            .for_each(|e| write(e, &mut out));
        out
    }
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
    /// The resources of the other modules, once a file needs them.
    modules: OnceCell<Vec<PathBuf>>,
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
        root: match path.parent() {
            Some(folder) if folder != Path::new("") => folder.to_path_buf(),
            _ => PathBuf::from("."),
        },
        properties: vec![],
        sets: vec![],
        open: vec![],
        modules: OnceCell::new(),
    };
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    reader.file(path, &name)?;
    reader.sets.sort_by_key(|s| s.order);
    Ok(reader.sets)
}

impl Reader<'_> {
    /// `known` is the path that Liquibase knows the file by.
    fn file(&mut self, path: &Path, known: &str) -> Result<(), String> {
        let name = shown(path);
        let fail = |e: String| format!("{name}: {e}");
        if self.open.iter().any(|p| p == path) {
            return Err(fail("it includes itself".into()));
        }
        let text = read_text(path)?;
        let text = text.as_str();
        let root = match extension(path).as_str() {
            "xml" => read_xml(text),
            "yaml" | "yml" | "json" => read_yaml(text),
            "sql" => {
                self.open.push(path.to_path_buf());
                let done = self.sql_file(path, known, text);
                self.open.pop();
                return done;
            }
            other => Err(format!("a changelog cannot end in .{other}")),
        };
        let root = root.map_err(fail)?;
        if root.name != "databaseChangeLog" {
            return Err(fail("there is no databaseChangeLog in it".into()));
        }
        if !self.runs(&root) {
            return Ok(());
        }
        self.open.push(path.to_path_buf());
        let logical = root.get("logicalFilePath").unwrap_or(known).to_string();
        for entry in root.children {
            let line = entry.line;
            let done = self.entry(path, &logical, entry);
            // Files that are included name themselves.
            done.map_err(|e| match e.contains(": line ") || e.contains(": it ") {
                true => e,
                false => format!("{name}: line {line}: {e}"),
            })?;
        }
        self.open.pop();
        Ok(())
    }

    fn entry(&mut self, path: &Path, known: &str, entry: Element) -> Result<(), String> {
        let mut entry = entry;
        entry.expand(&|t| self.replaced(t, path));
        match entry.name.as_str() {
            "property" => self.property(path, &entry),
            "changeSet" => self.change_set(path, known, entry),
            "include" => {
                let file = entry.get("file").ok_or("include without a file")?;
                let relative = entry.is("relativeToChangelogFile");
                if !self.runs(&entry) {
                    return Ok(());
                }
                let found = match self.find(file, relative, path) {
                    Ok(found) => found,
                    Err(_) if entry.get("errorIfMissing").is_some_and(is_no) => return Ok(()),
                    Err(e) => return Err(e),
                };
                let own = known_path(file, relative, known);
                let own = entry.get("logicalFilePath").unwrap_or(&own).to_string();
                self.file(&found, &own)
            }
            "includeAll" => self.include_all(path, known, &entry),
            // Checks of the server, and what nothing here depends on.
            _ => Ok(()),
        }
    }

    fn replaced(&self, text: &str, file: &Path) -> String {
        self.replaced_in(text, file, 0)
    }

    /// A value can use other properties, even those that come later.
    fn replaced_in(&self, text: &str, file: &Path, depth: usize) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find("${") {
            out.push_str(&rest[..at]);
            let Some(end) = rest[at..].find('}') else {
                break;
            };
            let name = rest[at + 2..at + end].trim();
            let own = |p: &&Property| {
                p.name.eq_ignore_ascii_case(name)
                    && p.file.as_ref().is_none_or(|f| f.as_path() == file)
            };
            match self.properties.iter().find(own).filter(|_| depth < 9) {
                Some(p) => out.push_str(&self.replaced_in(&p.value, file, depth + 1)),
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
        let local = entry.get("global").is_some_and(is_no);
        let mut add = |name: &str, value: &str| {
            // The first one counts.
            self.properties.push(Property {
                name: name.trim().to_string(),
                value: value.trim().to_string(),
                file: local.then(|| path.to_path_buf()),
            });
        };
        if let Some(name) = entry.get("name") {
            let value = entry.raw("value");
            add(name, value.unwrap_or_default());
        } else if let Some(file) = entry.get("file") {
            let found = self.find(file, entry.is("relativeToChangelogFile"), path);
            let text = read_text(&found?)?;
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
        let file = plain_path(file);
        let file = file.as_str();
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
        let folders = around.len();
        around.push(own.join(file));
        if let Some(found) = around.iter().find(|p| p.exists()) {
            return Ok(found.clone());
        }
        let resources = self.modules.get_or_init(|| {
            let ups: Vec<PathBuf> = around[..folders]
                .iter()
                .map(|p| p.ancestors().nth(Path::new(file).components().count()))
                .map(|p| p.unwrap_or(Path::new("")).to_path_buf())
                .collect();
            other_modules(&root, &ups)
        });
        let mut found = resources.iter().map(|r| r.join(file));
        let mut found = found.by_ref().filter(|p| p.exists());
        match (found.next(), found.next()) {
            (Some(one), None) => Ok(one),
            (Some(one), Some(two)) => Err(format!(
                "`{file}` is in two modules: {} and {}",
                shown(&one),
                shown(&two)
            )),
            _ => Err(format!(
                "`{file}` is not there, nor in a folder around the changelog"
            )),
        }
    }

    fn include_all(&mut self, path: &Path, known: &str, entry: &Element) -> Result<(), String> {
        if !self.runs(entry) {
            return Ok(());
        }
        let folder = entry.get("path").ok_or("includeAll without a path")?;
        if entry
            .get("filter")
            .or(entry.get("resourceFilter"))
            .is_some()
        {
            return Err("includeAll with a filter in Java is not understood".into());
        }
        let relative = entry.is("relativeToChangelogFile");
        let found = match self.find(folder, relative, path) {
            Ok(found) => found,
            Err(_) if entry.get("errorIfMissingOrEmpty").is_some_and(is_no) => return Ok(()),
            Err(e) => return Err(e),
        };
        let mut files = vec![];
        list(&found, &mut files).map_err(|e| format!("{}: {e}", shown(&found)))?;
        let kinds = ["xml", "yaml", "yml", "json", "sql"];
        files.retain(|f| kinds.contains(&extension(f).as_str()));
        if let Some(end) = entry.get("endsWithFilter") {
            files.retain(|f| f.to_string_lossy().ends_with(end));
        }
        // Files of the folder itself are at depth 1.
        let depth = |f: &PathBuf| f.strip_prefix(&found).map_or(0, |p| p.components().count());
        let limit = |name: &str| entry.get(name).and_then(|d| d.parse::<usize>().ok());
        if let Some(least) = limit("minDepth") {
            files.retain(|f| depth(f) >= least);
        }
        if let Some(most) = limit("maxDepth") {
            files.retain(|f| depth(f) <= most);
        }
        // By the whole path, whatever the folder.
        files.sort_by_key(|f| f.to_string_lossy().replace('\\', "/"));
        let folder = known_path(folder, relative, known);
        files.iter().try_for_each(|f| {
            let inside = f.strip_prefix(&found).unwrap_or(f);
            let inside = inside.to_string_lossy().replace('\\', "/");
            self.file(f, &format!("{}/{inside}", folder.trim_end_matches('/')))
        })
    }

    /// Whether something is for this database and these contexts.
    fn runs(&self, entry: &Element) -> bool {
        let context = entry.get("contextFilter").or(entry.get("context"));
        entry
            .get("dbms")
            .is_none_or(|d| is_for(d, self.rules.engine))
            && context.is_none_or(|c| holds(c, self.contexts))
    }

    fn change_set(&mut self, path: &Path, known: &str, entry: Element) -> Result<(), String> {
        if !self.runs(&entry) || entry.is("ignore") {
            return Ok(());
        }
        let file = entry.get("logicalFilePath").unwrap_or(known).to_string();
        let text = |name: &str| entry.get(name).unwrap_or_default().to_string();
        let key = (text("id"), text("author"), file);
        let about = [
            "preConditions",
            "rollback",
            "modifySql",
            "validCheckSum",
            "comment",
            "changes",
        ];
        let (always, on_change) = (entry.is("runAlways"), entry.is("runOnChange"));
        let can_fail = entry.get("failOnError").is_some_and(is_no);
        let (line, mut changes) = (entry.line, vec![]);
        let (mut modify, mut preconditions) = (vec![], None);
        // YAML can have `rollback` and `modifySql` among the changes.
        let order = match entry.raw("runOrder") {
            Some(o) if o.eq_ignore_ascii_case("first") => 0,
            Some(o) if o.eq_ignore_ascii_case("last") => 2,
            _ => 1,
        };
        let children = entry.children.into_iter();
        let children = children.flat_map(|c| match c.name.as_str() {
            "changes" => c.children,
            _ => vec![c],
        });
        for child in children {
            match child.name.as_str() {
                "modifySql" if self.runs(&child) => modify.push(child),
                "preConditions" => preconditions = Some(child),
                name if about.contains(&name) => {}
                _ => changes.push(child),
            }
        }
        for change in &mut changes {
            let views = change.name == "createView" && change.get("path").is_some();
            if change.name != "sqlFile" && !views {
                continue;
            }
            let file = change.get("path").ok_or("sqlFile without a path")?;
            let found = self.find(file, change.is("relativeToChangelogFile"), path)?;
            let text = read_text(&found)?;
            change.children.push(Element {
                name: "sql".into(),
                attributes: vec![("file".into(), shown(&found))],
                text: self.replaced(&text, path),
                ..Element::default()
            });
        }
        self.sets.push(ChangeSet {
            file: shown(path),
            line,
            key,
            changes,
            always,
            on_change,
            can_fail,
            modify,
            preconditions,
            order,
        });
        Ok(())
    }

    /// Reads SQL, which can hold change sets behind comments such as
    /// `--changeset bob:1 dbms:mysql`. Any other file is one change set.
    fn sql_file(&mut self, path: &Path, known: &str, text: &str) -> Result<(), String> {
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
            return self.change_set(path, known, entry);
        }
        let mut set: Option<Element> = None;
        let mut logical = known.to_string();
        // Up to a line, or up to `--ignoreLines:end`
        let mut ignored = 0;
        for (i, line) in text.lines().enumerate() {
            let at = i as u64 + 1;
            let comment = line.trim().strip_prefix("--").unwrap_or_default().trim();
            let (word, rest) = match comment.find(|c: char| c.is_whitespace() || c == ':') {
                Some(end) => (&comment[..end], comment[end..].trim_start_matches(':')),
                None => (comment, ""),
            };
            if ignored > i && !comment.to_lowercase().starts_with("ignorelines:end") {
                if let Some(sql) = set.as_mut().and_then(|s| s.children.first_mut()) {
                    sql.text.push('\n');
                }
                continue;
            }
            let own = |rest: &str| {
                let rest = self.replaced(rest, path);
                let mut found = Element {
                    line: at,
                    ..Element::default()
                };
                (found.attributes, found.text) =
                    options(&rest, word.eq_ignore_ascii_case("changeset"));
                found
            };
            match word.to_lowercase().as_str() {
                "liquibase" => {
                    let own = own(rest);
                    logical = own.get("logicalFilePath").unwrap_or(known).to_string();
                }
                "ignorelines" => {
                    ignored = match rest.trim() {
                        "start" => usize::MAX,
                        "end" => 0,
                        count => i + 1 + count.parse::<usize>().unwrap_or(0),
                    };
                }
                "changeset" => {
                    let rest = self.replaced(rest, path);
                    let (name, rest) = change_set_name(&rest);
                    let mut entry = own(&rest);
                    let (author, id) = split_name(&name);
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
                        self.change_set(path, &logical, done)?;
                    }
                }
                "property" => self.property(path, &own(rest))?,
                "include" if set.is_none() => {
                    let mut entry = own(rest);
                    entry.name = "include".into();
                    self.entry(path, &logical, entry)?;
                }
                "includeall" if set.is_none() => {
                    let mut entry = own(rest);
                    entry.name = "includeAll".into();
                    self.entry(path, &logical, entry)?;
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
                    let line = self.replaced(line, path);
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
            self.change_set(path, &logical, done)?;
        }
        Ok(())
    }
}

/// The folders `src/main/resources` of a project with several modules, which are one class
/// path when it runs. `root` is a folder in one of them, and `ups` are the ways to it and
/// the folders around it.
fn other_modules(root: &Path, ups: &[PathBuf]) -> Vec<PathBuf> {
    let is_project = |folder: &Path| {
        let files = [
            ".git",
            "pom.xml",
            "build.gradle",
            "build.gradle.kts",
            "settings.gradle",
            "settings.gradle.kts",
        ];
        files.iter().any(|f| folder.join(f).exists())
    };
    let own = root
        .ancestors()
        .position(|p| p.ends_with("src/main/resources"));
    let Some(module) = own.map(|i| i + 3) else {
        return vec![];
    };
    let around = |i: usize| ups.get(i).filter(|p| is_project(p)).is_some();
    let mut top = module;
    while !ups.get(top).is_some_and(|p| p.join(".git").exists()) && around(top + 1) {
        top += 1;
    }
    // Only the resources can be there, as `git archive` leaves them.
    if top == module && !around(module) {
        top += 1;
    }
    fn walk(folder: &Path, depth: usize, found: &mut Vec<PathBuf>) {
        let resources = folder.join("src/main/resources");
        if resources.is_dir() {
            found.push(resources);
        }
        // The current folder has no name here.
        let named = match folder == Path::new("") {
            true => Path::new("."),
            false => folder,
        };
        let inside = std::fs::read_dir(named).into_iter().flatten().flatten();
        let mut inside: Vec<PathBuf> = inside.map(|e| e.path()).collect();
        inside.sort();
        for path in inside {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let other = ["src", "target", "build", "out", "node_modules"];
            if depth > 0
                && !name.starts_with('.')
                && !other.contains(&name.as_ref())
                && path.is_dir()
                && !path.is_symlink()
            {
                walk(&path, depth - 1, found);
            }
        }
    }
    let mut found = vec![];
    if let Some(top) = ups.get(top) {
        walk(top, 5, &mut found);
    }
    found
}

/// Splits a path in the way of Liquibase: without a class path and `..`.
pub fn known_path(file: &str, relative: bool, from: &str) -> String {
    let file = plain_path(file);
    let whole = match (relative, from.rsplit_once('/')) {
        (true, Some((folder, _))) => format!("{folder}/{file}"),
        _ => file,
    };
    let mut parts: Vec<&str> = vec![];
    for part in whole.split('/') {
        match part {
            "." | "" => {}
            ".." if parts.last().is_some_and(|p| *p != "..") => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

fn plain_path(file: &str) -> String {
    let file = file.trim_start_matches("classpath*:");
    let file = file.trim_start_matches("classpath:");
    file.replace('\\', "/").trim_start_matches('/').to_string()
}

/// The name of a change set in front of its options. An author can have spaces, as in
/// `kim (generated):1700000000000-1 dbms:mysql`.
fn change_set_name(text: &str) -> (String, String) {
    let mut quoted = false;
    let colon = text.char_indices().find(|(_, c)| {
        quoted ^= *c == '"';
        *c == ':' && !quoted
    });
    let Some((colon, _)) = colon else {
        return (text.to_string(), String::new());
    };
    quoted = false;
    let end = text[colon..].char_indices().find(|(_, c)| {
        quoted ^= *c == '"';
        c.is_whitespace() && !quoted
    });
    let end = end.map_or(text.len(), |(i, _)| colon + i);
    (text[..end].to_string(), text[end..].to_string())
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

/// Options such as `dbms:mysql context:"a b"`, and what is none, such as a query. With
/// `all`, there is nothing else.
fn options(text: &str, all: bool) -> (Vec<(String, String)>, String) {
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
            // The first can also belong to a query or a comment.
            Some((key, value)) if all || i > 0 || is_option(key) => {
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
    if words.is_empty() || contexts.is_empty() && !expression.contains('@') {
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
        let word = *word;
        match word {
            "not" => !one(words, contexts),
            "(" => {
                let found = any(words, contexts);
                *words = words.strip_prefix(&[")"]).unwrap_or(words);
                found
            }
            word => {
                let (needed, word) = match word.strip_prefix('@') {
                    Some(word) => (true, word),
                    None => (false, word),
                };
                // Without contexts all run, except behind `@`.
                !needed && contexts.is_empty()
                    || contexts.iter().any(|c| c.trim().eq_ignore_ascii_case(word))
            }
        }
    }
    any(&mut words.as_slice(), contexts)
}
