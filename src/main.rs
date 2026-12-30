use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use weir::chunk::terminated;
use weir::liquibase::{History, follow};
use weir::plan::Statement;
use weir::replay::Replay;
use weir::rules::{MYSQL, Rules};
use weir::suggest::Suggester;
use weir::{
    analyze, breaks,
    catalog::Catalog,
    changelog,
    collect::Collector,
    diff,
    ignore::Ignores,
    lower, map,
    map::Map,
    migration::{Finding, Migrations},
    mybatis, print, redundant,
};

const USAGE: &str = "\
usage: weir check --schema <schema.sql> [--config <weir.toml>] [--json] <query.sql>...
       weir diff --before <schema.sql> --after <schema.sql> [--json|--mermaid] [query.sql]...
       weir diff --before <schema.sql> --after <schema.sql>
                 --before-queries <query.sql> --after-queries <query.sql> [--strict] [--config <weir.toml>] [--json|--mermaid]
       weir migration --schema <schema.sql> [--known <sql, folder or changelog>] [--strict] [--config <weir.toml>] [--json|--github] <migration.sql or folder>...
       weir indexes --schema <schema.sql> [--json] [query.sql]...
       weir collect [--migrations] <log>...
       weir mybatis [--bare] <mapper.xml or folder>...
       weir map --schema <schema.sql> [--mermaid] [query.sql]...
       weir --version

Every command takes --database mysql (the default), mariadb, postgresql,
sqlserver, sqlite or oracle.

A schema file holds CREATE TABLE statements or the output of mysqldump --no-data
or pg_dump --schema-only, of scripts/mssql-schema.sql, or of .schema in sqlite3.
Queries given to map add the relations that their joins suggest.
A folder of SQL migrations works too, for mysql, mariadb and postgresql, and so does
a changelog of Liquibase in XML, YAML, JSON or SQL. --contexts test,dev chooses its
change sets. Without it, all of them run.

migration tells which statements block a table, given the schema before them. It
exits with 1 for those only with --strict. A folder is read in the order of its
file names. Statements in the file given with --known have run before, and so have the
files of a folder and the change sets of a changelog given with --known or --schema.
With --github it writes commands that show problems on the lines of a pull request.

indexes lists those that another index makes unnecessary, unless one of the queries
would get slower without it.

collect prints the distinct statements in a general log of MySQL or a JSON log of
PostgreSQL. With --migrations it prints the changes to the schema instead.

mybatis prints the statements in XML mappers, for --before-queries, --after-queries
or check. Optional parts are in place, and with --bare each statement comes without
them too.

check and diff read weir.toml in the current folder, if there is one, for problems
to ignore. --config takes another file.

diff exits with 1 if a query got worse, or with --strict if a new query has problems
or an old one runs more often. Any error exits with 2.";

/// That of musl makes threads wait for each other, which took `diff` four times as long.
#[cfg(target_env = "musl")]
#[global_allocator]
static MEMORY: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Long chains of AND and OR nest deeply, so the work gets a roomy stack.
const STACK: usize = 256 * 1024 * 1024;

/// Whether a panic only says that nobody reads the output any more, as in
/// `weir check ... | head`.
fn is_closed_pipe(message: Option<&str>) -> bool {
    message.is_some_and(|m| m.starts_with("failed printing to stdout") && m.contains("ipe"))
}

fn main() -> ExitCode {
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !is_closed_pipe(info.payload_as_str()) {
            report(info);
        }
    }));
    let worker = std::thread::Builder::new().stack_size(STACK).spawn(run);
    let result = match worker.map(|w| w.join()) {
        Ok(Ok(result)) => result,
        // What a shell reports for a program that SIGPIPE ends.
        Ok(Err(e)) if is_closed_pipe(e.downcast_ref::<String>().map(|s| s.as_str())) => {
            return ExitCode::from(141);
        }
        Ok(Err(_)) => Err("internal error, please report the query".into()),
        Err(e) => Err(e.to_string()),
    };
    match result {
        Ok(code) => code,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::from(2)
        }
    }
}

#[derive(Default)]
struct Args {
    schema: Option<String>,
    config: Option<String>,
    database: Option<&'static Rules>,
    before: Option<String>,
    after: Option<String>,
    before_queries: Option<String>,
    after_queries: Option<String>,
    strict: bool,
    bare: bool,
    known: Option<String>,
    contexts: Vec<String>,
    migrations: bool,
    json: bool,
    /// Problems as commands of GitHub Actions.
    github: bool,
    mermaid: bool,
    files: Vec<String>,
}

fn run() -> Result<ExitCode, String> {
    let mut args = std::env::args().skip(1);
    let command = args.next().ok_or(USAGE)?;
    let mut parsed = Args::default();
    if matches!(command.as_str(), "-h" | "--help") {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    if matches!(command.as_str(), "-V" | "--version") {
        println!("weir {}", env!("CARGO_PKG_VERSION"));
        return Ok(ExitCode::SUCCESS);
    }
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a file\n{USAGE}"));
        match (command.as_str(), arg.as_str()) {
            ("check" | "indexes" | "map" | "migration", "--schema") => {
                parsed.schema = Some(value()?)
            }
            ("check" | "diff" | "migration", "--config") => parsed.config = Some(value()?),
            ("diff", "--before") => parsed.before = Some(value()?),
            ("diff", "--after") => parsed.after = Some(value()?),
            ("diff", "--before-queries") => parsed.before_queries = Some(value()?),
            ("diff", "--after-queries") => parsed.after_queries = Some(value()?),
            ("diff" | "migration", "--strict") => parsed.strict = true,
            ("migration", "--known") => parsed.known = Some(value()?),
            ("check" | "diff" | "indexes" | "map" | "migration", "--contexts") => {
                let list = value()?;
                let names = list.split(',').map(|c| c.trim().to_string());
                parsed.contexts.extend(names.filter(|c| !c.is_empty()));
            }
            ("collect", "--migrations") => parsed.migrations = true,
            ("mybatis", "--bare") => parsed.bare = true,
            ("check" | "diff" | "indexes" | "migration", "--json") => parsed.json = true,
            ("migration", "--github") => parsed.github = true,
            ("diff" | "map", "--mermaid") => parsed.mermaid = true,
            (_, "--database") => {
                let name = value()?;
                let unknown = format!("unknown database {name}\n{USAGE}");
                parsed.database = Some(Rules::named(&name).ok_or(unknown)?);
            }
            (_, "-h" | "--help") => {
                println!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            (_, flag) if flag.starts_with('-') => {
                return Err(format!("unknown flag {flag}\n{USAGE}"));
            }
            _ => parsed.files.push(arg),
        }
    }
    if parsed.files.is_empty()
        && matches!(
            command.as_str(),
            "check" | "collect" | "migration" | "mybatis"
        )
    {
        return Err(format!("no query files\n{USAGE}"));
    }
    match command.as_str() {
        "check" => check(parsed),
        "diff" => compare(parsed),
        "indexes" => indexes(parsed),
        "map" => draw(parsed),
        "collect" => collect(parsed),
        "migration" => migrate(parsed),
        "mybatis" => extract(parsed),
        other => Err(format!("unknown command {other}\n{USAGE}")),
    }
}

/// Every XML file below a folder, in a stable order.
fn xml_files(
    path: &Path,
    seen: &mut BTreeSet<PathBuf>,
    found: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let error = |e: std::io::Error| format!("{}: {e}", path.display());
    if !path.is_dir() {
        found.push(path.to_path_buf());
        return Ok(());
    }
    // A link can lead back to where it is.
    if !seen.insert(path.canonicalize().map_err(error)?) {
        return Ok(());
    }
    let mut inside = vec![];
    for entry in std::fs::read_dir(path).map_err(error)? {
        inside.push(entry.map_err(error)?.path());
    }
    inside.sort();
    let has = |name: &str| inside.iter().any(|p| p.ends_with(name));
    // Next to a build file, these folders hold copies.
    let builds = has("pom.xml") || has("build.gradle") || has("build.gradle.kts");
    for path in &inside {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let copies = builds && ["target", "build"].contains(&name.as_ref());
        let skipped = copies || name == "node_modules" || name.starts_with('.');
        let xml = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("xml"));
        if path.is_dir() && !skipped || path.is_file() && xml {
            xml_files(path, seen, found)?;
        }
    }
    Ok(())
}

/// Text of a file in UTF-8 or, if it says so, UTF-16.
fn decoded(bytes: &[u8]) -> String {
    let wide = |read: fn([u8; 2]) -> u16| {
        let units = bytes[2..].as_chunks().0.iter().map(|b| read(*b));
        let text = String::from_utf16_lossy(&units.collect::<Vec<_>>());
        // The declaration names the old encoding.
        text.replacen("UTF-16", "UTF-8", 1)
    };
    match bytes {
        [0xFF, 0xFE, ..] => wide(u16::from_le_bytes),
        [0xFE, 0xFF, ..] => wide(u16::from_be_bytes),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn extract(args: Args) -> Result<ExitCode, String> {
    let rules = args.database.unwrap_or(&MYSQL);
    let mut sources = vec![];
    for root in &args.files {
        let mut paths = vec![];
        xml_files(Path::new(root), &mut BTreeSet::new(), &mut paths)?;
        for path in paths {
            let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let label = path.strip_prefix(root).unwrap_or(&path);
            sources.push(mybatis::Source {
                label: label.display().to_string(),
                path: path.display().to_string(),
                text: decoded(&bytes),
            });
        }
    }
    let found = mybatis::extract(&sources, rules, args.bare);
    for s in &found.statements {
        println!(
            "-- name: {}\n-- from: {}:{}\n{}\n;\n",
            s.name, s.path, s.line, s.sql
        );
    }
    let mut reasons: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (name, reason) in &found.skipped {
        reasons.entry(reason).or_default().push(name);
    }
    for (reason, names) in reasons {
        eprintln!("skipped {}, such as {}: {reason}", names.len(), names[0]);
    }
    eprintln!("{} statements", found.statements.len());
    // The others are written, but a comparison must not go on without these.
    if !found.broken.is_empty() {
        return Err(found.broken.join("\n"));
    }
    match found.statements.is_empty() {
        true => Err("no statements in these mappers".into()),
        false => Ok(ExitCode::SUCCESS),
    }
}

fn read(path: &str) -> Result<String, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    // Editors on Windows can put a mark in front.
    Ok(text
        .strip_prefix('\u{feff}')
        .map(String::from)
        .unwrap_or(text))
}

/// A schema as a dump. A folder holds the migrations that lead to it, and so does a
/// changelog of Liquibase.
fn schema(path: &str, rules: &'static Rules, contexts: &[String]) -> Result<String, String> {
    let mut history = History::default();
    let schema = schema_after(path, rules, contexts, &mut history);
    // They can also be the reason for a mistake.
    history.notes().iter().for_each(|n| eprintln!("{n}"));
    schema
}

fn schema_after(
    path: &str,
    rules: &'static Rules,
    contexts: &[String],
    history: &mut History,
) -> Result<String, String> {
    if changelog::is_changelog(Path::new(path)) {
        let mut replay = Replay::new(rules)?;
        let sets = changelog::read(Path::new(path), rules, contexts)?;
        follow(&sets, rules, &mut replay, history)?;
        return replay.script().map_err(|e| format!("{path}: {e}"));
    }
    if !Path::new(path).is_dir() {
        return read(path);
    }
    let mut files = vec![];
    migration_files(Path::new(path), &mut files)?;
    if files.is_empty() {
        return Err(format!("{path}: there are no .sql files in it"));
    }
    let mut replay = Replay::new(rules)?;
    for file in files {
        let name = file.display().to_string();
        let done = replay.read(&read(&name)?);
        history.guess(&name, &mut replay);
        done.map_err(|e| format!("{name}: {e}"))?;
    }
    replay.script().map_err(|e| format!("{path}: {e}"))
}

fn load(
    path: &Option<String>,
    flag: &str,
    rules: &'static Rules,
    contexts: &[String],
) -> Result<Catalog, String> {
    let path = path
        .as_ref()
        .ok_or(format!("{flag} is required\n{USAGE}"))?;
    let dump = schema(path, rules, contexts)?;
    Catalog::read(&dump, rules).map_err(|e| format!("{path}: {e}"))
}

fn lower(file: &str, catalog: &Catalog) -> Result<Vec<Statement>, String> {
    lower::lower_script(&read(file)?, file, catalog).map_err(|e| format!("{file}: {e}"))
}

fn print_json(value: &impl serde::Serialize) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(value).map_err(|e| e.to_string())?
    );
    Ok(())
}

const CONFIG: &str = "weir.toml";

/// Reads what to ignore. `catalog` is only for finding misspelled tables.
fn ignores(args: &Args, catalog: &Catalog) -> Result<Ignores, String> {
    let path = match &args.config {
        Some(path) => path,
        None if Path::new(CONFIG).exists() => CONFIG,
        None => return Ok(Ignores::default()),
    };
    let found = Ignores::read(&read(path)?, catalog.rules).map_err(|e| format!("{path}: {e}"))?;
    for note in found.notes(catalog) {
        eprintln!("{path}: {note}");
    }
    Ok(found)
}

fn check(args: Args) -> Result<ExitCode, String> {
    let rules = args.database.unwrap_or(&MYSQL);
    let catalog = load(&args.schema, "--schema", rules, &args.contexts)?;
    let ignores = ignores(&args, &catalog)?;
    let mut suggester = Suggester::new(&catalog);
    let mut report = vec![];
    for file in &args.files {
        for statement in lower(file, &catalog)? {
            let mut diagnostics = analyze::analyze(&statement, &catalog);
            ignores.mark(&statement, &mut diagnostics);
            suggester.fill(&statement, &mut diagnostics);
            if args.json {
                report.push(serde_json::json!({
                    "statement": statement,
                    "diagnostics": diagnostics,
                }));
                continue;
            }
            println!("{}", print::statement(&statement));
            diagnostics.iter().for_each(|d| println!("{d}"));
        }
    }
    if args.json {
        print_json(&report)?;
    }
    Ok(ExitCode::SUCCESS)
}

/// Numbers in names count as such, so that `V10__b.sql` comes after `V9__a.sql`.
fn in_order(name: &str) -> Vec<(u64, String)> {
    let mut parts = vec![(0, String::new())];
    let mut digits = String::new();
    for c in name.chars().chain(['.']) {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        if !digits.is_empty() {
            // Too long for a number, so as text.
            match digits.parse() {
                Ok(number) => parts.push((number, String::new())),
                Err(_) => parts.push((u64::MAX, digits.clone())),
            }
            digits.clear();
        }
        parts.last_mut().expect("never empty").1.push(c);
    }
    parts
}

/// The version in a name of Flyway, such as `V1_2__add_users.sql`.
fn version(name: &str) -> Option<Vec<u64>> {
    let (version, _) = name.strip_prefix(['V', 'v'])?.split_once("__")?;
    let parts = version.split(['.', '_']).map(|p| p.parse().ok());
    parts.collect()
}

/// The migrations in a folder, without those that take one back.
fn migration_files(path: &Path, found: &mut Vec<PathBuf>) -> Result<(), String> {
    if !path.is_dir() {
        found.push(path.to_path_buf());
        return Ok(());
    }
    let entries = std::fs::read_dir(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut inside: Vec<PathBuf> = entries.filter_map(|e| Some(e.ok()?.path())).collect();
    inside.sort_by_key(|p| {
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        // Repeatable ones have no version and come last.
        let version = version(&name);
        (version.is_none(), version, in_order(&name))
    });
    for path in inside {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let name = name.to_lowercase();
        let down = name.strip_suffix("down.sql");
        let undo = down.is_some_and(|n| n.is_empty() || n.ends_with(['.', '_', '-']))
            || name.starts_with('u')
                && name.contains("__")
                && name[1..].starts_with(|c: char| c.is_ascii_digit());
        if path.is_dir() || name.ends_with(".sql") && !undo {
            migration_files(&path, found)?;
        }
    }
    Ok(())
}

fn migrate(args: Args) -> Result<ExitCode, String> {
    let mut history = History::default();
    let done = migrate_after(args, &mut history);
    history.notes().iter().for_each(|n| eprintln!("{n}"));
    done
}

fn migrate_after(args: Args, history: &mut History) -> Result<ExitCode, String> {
    let rules = args.database.unwrap_or(&MYSQL);
    let path = args
        .schema
        .clone()
        .ok_or(format!("--schema is required\n{USAGE}"))?;
    let dump = schema_after(&path, rules, &args.contexts, history)?;
    let catalog = Catalog::read(&dump, rules).map_err(|e| format!("{path}: {e}"))?;
    let ignores = ignores(&args, &catalog)?;
    let mut migrations = Migrations::from(&dump, catalog, &ignores)?;
    // Change sets that ran before, from the changelog that the schema comes from.
    let mut ran = BTreeMap::new();
    let is_log = |p: &&String| changelog::is_changelog(Path::new(p));
    if let Some(log) = Some(&path).filter(is_log) {
        // Some of its change sets can still wait for their preconditions.
        let mut sets = changelog::read(Path::new(log), rules, &args.contexts)?;
        sets.retain(|s| history.has(&s.key));
        ran.extend(sets.into_iter().map(|s| (s.key.clone(), s.content())));
    }
    if let Some(log) = args.known.as_ref().filter(is_log) {
        for set in changelog::read(Path::new(log), rules, &args.contexts)? {
            history.add(&set.key);
            ran.insert(set.key.clone(), set.content());
        }
    }
    // Files that ran before, from the folder of the old version.
    let mut old: BTreeMap<PathBuf, String> = BTreeMap::new();
    for folder in [Some(&path), args.known.as_ref()].into_iter().flatten() {
        let folder = Path::new(folder);
        let mut inside = vec![];
        if folder.is_dir() {
            migration_files(folder, &mut inside)?;
        }
        for file in inside {
            let text = read(&file.display().to_string())?;
            let name = file.strip_prefix(folder).unwrap_or(&file).to_path_buf();
            old.insert(name, text);
        }
    }
    let known = args.known.as_ref().filter(|p| !Path::new(p).is_dir());
    if let Some(path) = known.filter(|p| !changelog::is_changelog(Path::new(p))) {
        migrations
            .know(&read(path)?)
            .map_err(|e| format!("{path}: {e}"))?;
    }
    let mut files = vec![];
    let mut ran_files: BTreeMap<PathBuf, String> = BTreeMap::new();
    for file in &args.files {
        let before = files.len();
        migration_files(Path::new(file), &mut files)?;
        let folder = Path::new(file);
        for file in files[before..].iter().filter(|_| folder.is_dir()) {
            if let Ok(name) = file.strip_prefix(folder)
                && let Some(text) = old.get(name)
            {
                ran_files.insert(file.clone(), text.clone());
            }
        }
        if files.len() == before {
            return Err(format!(
                "{file}: there are no .sql files in it, and a changelog has to be given itself"
            ));
        }
    }
    if rules.is_mysql() || rules.is_postgres() {
        let mut scripts = false;
        for file in &files {
            scripts |= changelog::is_changelog(file)
                || Migrations::has_scripts(&read(&file.display().to_string())?);
        }
        if scripts && let Err(e) = migrations.follow(&dump) {
            eprintln!("{path}: {e}, so what scripts do inside is not checked");
        }
    }
    let mut found = vec![];
    for file in &files {
        let name = file.display().to_string();
        if let Some(text) = ran_files.get(file) {
            if *text == read(&name)? {
                continue;
            }
            // Only what the new version adds is left.
            let known = migrations.know(text);
            known.map_err(|e| format!("{name}: {e}"))?;
        }
        if !changelog::is_changelog(file) {
            let new = migrations.read(&read(&name)?, &name);
            found.extend(new.map_err(|e| format!("{name}: {e}"))?);
            continue;
        }
        for set in changelog::read(file, rules, &args.contexts)? {
            let before = ran.get(&set.key);
            let same = before.is_some_and(|b| *b == set.content());
            if before.is_some() && !set.always && (same || !set.on_change) {
                if !same {
                    eprintln!(
                        "{}: line {}: this change set ran before and is another now, which stops Liquibase unless validCheckSum allows it",
                        set.file, set.line
                    );
                }
                continue;
            }
            if !set.starts(rules, &migrations, history)? {
                continue;
            }
            for change in &set.changes {
                let (file, sql) = set.sql(change, rules, &migrations)?;
                let new = migrations.read(&sql, &file);
                found.extend(new.map_err(|e| format!("{file}: {e}"))?);
            }
        }
    }
    if let Some(waits) = migrations.waiting() {
        // It can have other problems, too.
        let same = |f: &&mut Finding| {
            (&f.loc.file, f.loc.line, &f.sql) == (&waits.loc.file, waits.loc.line, &waits.sql)
        };
        match found.iter_mut().find(same) {
            Some(own) => own.problems.extend(waits.problems),
            None => found.push(waits),
        }
    }
    let blocks =
        |d: &analyze::Diagnostic| d.severity == analyze::Severity::Warning && d.ignored.is_none();
    let count = found
        .iter()
        .filter(|f| f.problems.iter().any(blocks))
        .count();
    let code = ExitCode::from(u8::from(args.strict && count > 0));
    if args.json {
        print_json(&found)?;
        return Ok(code);
    }
    if args.github {
        print_for_github(&found);
        return Ok(code);
    }
    print_findings(&found);
    match count {
        1 => println!("1 statement gets in the way of others"),
        n => println!("{n} statements get in the way of others"),
    }
    Ok(code)
}

/// Statements of one file with the same problem and advice.
fn alike(found: &[Finding]) -> Vec<Vec<&Finding>> {
    // Without the names of tables
    let kind = |f: &Finding| {
        let problems = f.problems.iter().map(|d| {
            let message = d.message.split('`').step_by(2).collect::<String>();
            (d.code, message, d.notes.clone(), d.ignored.clone())
        });
        (f.loc.file.clone(), problems.collect::<Vec<_>>())
    };
    let mut groups: Vec<(_, Vec<&Finding>)> = vec![];
    for f in found {
        let own = kind(f);
        match groups.iter_mut().find(|(k, _)| *k == own) {
            Some((_, same)) => same.push(f),
            None => groups.push((own, vec![f])),
        }
    }
    groups.into_iter().map(|(_, same)| same).collect()
}

/// GitHub shows these on the lines of a pull request, but only ten of each kind.
fn print_for_github(found: &[Finding]) {
    let safe = |text: &str| {
        let text = text.replace('%', "%25").replace('\r', "%0D");
        text.replace('\n', "%0A")
    };
    let mut lines = vec![];
    for same in alike(found) {
        let (first, rest) = (same[0], &same[1..]);
        for d in first.problems.iter().filter(|d| d.ignored.is_none()) {
            let warns = d.severity == analyze::Severity::Warning;
            let mut text = d.message.clone();
            for note in &d.notes {
                text.push_str(&format!("\n- {note}"));
            }
            for (table, lines) in by_table(rest) {
                let word = if lines.contains(',') { "lines" } else { "line" };
                text.push_str(&format!("\n- the same for {table} on {word} {lines}"));
            }
            let file = first.loc.file.trim_start_matches("./");
            let file = safe(file).replace(':', "%3A").replace(',', "%2C");
            let kind = if warns { "warning" } else { "notice" };
            lines.push((
                !warns,
                format!(
                    "::{kind} file={file},line={}::{}: {}",
                    first.loc.line,
                    d.code,
                    safe(&text)
                ),
            ));
        }
    }
    // The first ones are shown.
    lines.sort_by_key(|(quiet, _)| *quiet);
    lines.iter().for_each(|(_, line)| println!("{line}"));
}

/// The same problem of many statements in one file is written once.
fn print_findings(found: &[Finding]) {
    for same in alike(found) {
        // Two are easier to read on their own.
        let (shown, rest) = same.split_at(if same.len() > 2 { 1 } else { same.len() });
        for f in shown {
            println!("{}:{}", f.loc.file, f.loc.line);
            println!("  {}", one_line(&f.sql));
            f.problems.iter().for_each(|d| print!("{d}"));
            if !rest.is_empty() {
                println!("  - the same for {} more statements:", rest.len());
            }
            for (table, lines) in by_table(rest) {
                let word = if lines.contains(',') { "lines" } else { "line" };
                println!("      {table} on {word} {lines}");
            }
            println!();
        }
    }
}

/// Tables with the lines of their statements, both in the order of the file.
fn by_table(found: &[&Finding]) -> Vec<(String, String)> {
    let mut tables: Vec<(String, Vec<String>)> = vec![];
    for f in found {
        let names = f.problems.iter().flat_map(|d| &d.tables);
        let names: BTreeSet<String> = names.map(|t| format!("`{t}`")).collect();
        let name = names.into_iter().collect::<Vec<_>>().join(" and ");
        let line = f.loc.line.to_string();
        match tables.iter_mut().find(|(n, _)| *n == name) {
            Some((_, lines)) if lines.contains(&line) => {}
            Some((_, lines)) => lines.push(line),
            None => tables.push((name, vec![line])),
        }
    }
    let tables = tables.into_iter();
    tables.map(|(n, lines)| (n, lines.join(", "))).collect()
}

fn lower_all(files: &[String], catalog: &Catalog) -> Result<Vec<Statement>, String> {
    let files = files.iter().map(|f| lower(f, catalog));
    Ok(files.collect::<Result<Vec<_>, _>>()?.concat())
}

fn indexes(args: Args) -> Result<ExitCode, String> {
    let rules = args.database.unwrap_or(&MYSQL);
    let catalog = load(&args.schema, "--schema", rules, &args.contexts)?;
    let found = redundant::find(&catalog, None, &lower_all(&args.files, &catalog)?);
    if args.json {
        print_json(&found)?;
        return Ok(ExitCode::SUCCESS);
    }
    found.iter().for_each(|r| println!("{r}"));
    match found.len() {
        1 => println!("1 index could go"),
        n => println!("{n} indexes could go"),
    }
    Ok(ExitCode::SUCCESS)
}

fn draw(args: Args) -> Result<ExitCode, String> {
    let rules = args.database.unwrap_or(&MYSQL);
    let catalog = load(&args.schema, "--schema", rules, &args.contexts)?;
    let map = Map::new(&catalog, &lower_all(&args.files, &catalog)?);
    if args.mermaid {
        print!("{}", map.mermaid());
    } else {
        print_json(&map)?;
    }
    Ok(ExitCode::SUCCESS)
}

fn collect(args: Args) -> Result<ExitCode, String> {
    let rules = args.database.unwrap_or(&MYSQL);
    let mut collector = Collector::new(rules);
    if args.migrations {
        collector = collector.with_changes();
    }
    for path in &args.files {
        let error = |e: std::io::Error| format!("{path}: {e}");
        let log = std::fs::File::open(path).map_err(error)?;
        let log = std::io::BufReader::with_capacity(1 << 16, log);
        collector.read(log).map_err(error)?;
    }
    if args.migrations {
        let changes = collector.changes();
        changes.iter().for_each(|c| println!("{}\n", terminated(c)));
        eprintln!("{} changes to the schema", changes.len());
        return Ok(ExitCode::SUCCESS);
    }
    let found = collector.finish();
    for query in &found.queries {
        println!("{}\n", terminated(query));
    }
    eprintln!("{} distinct queries", found.queries.len());
    if found.unreadable > 0 {
        eprintln!("{} statements could not be read", found.unreadable);
    }
    Ok(ExitCode::SUCCESS)
}

fn print_origins(statement: &Statement) {
    const SHOWN: usize = 3;
    for origin in statement.origins.iter().take(SHOWN) {
        println!("  from {origin}");
    }
    if statement.origins.len() > SHOWN {
        println!("  and {} more places", statement.origins.len() - SHOWN);
    }
}

/// Problems with one reason go on one line, since a table can have many.
fn print_ignored(ignored: &[(&Statement, analyze::Diagnostic)]) {
    let mut groups: BTreeMap<(&str, &str), Vec<&Statement>> = BTreeMap::new();
    for (statement, d) in ignored {
        let reason = d.ignored.as_deref().unwrap_or_default();
        groups.entry((d.code, reason)).or_default().push(statement);
    }
    if !ignored.is_empty() {
        println!("{} new problems ignored", ignored.len());
    }
    for ((code, reason), statements) in groups {
        let loc = &statements[0].loc;
        let more = match statements.len() {
            1 => String::new(),
            n => format!(" and {} more", n - 1),
        };
        println!("  {code} at {}:{}{more}: {reason}", loc.file, loc.line);
    }
}

/// Queries that only the version in production sends and that the new schema
/// rejects. Those that the branch still has are compared anyway.
fn broken<'a>(
    path: &str,
    old: &'a [Statement],
    new: &[Statement],
    schema: &[diff::TableChange],
    (before, after): (&Catalog, &Catalog),
    ignores: &Ignores,
) -> Result<Vec<(&'a Statement, analyze::Diagnostic)>, String> {
    let changed: BTreeSet<&String> = schema.iter().map(|t| &t.table).collect();
    if changed.is_empty() {
        return Ok(vec![]);
    }
    let kept: BTreeSet<&String> = new.iter().map(|s| &s.fingerprint).collect();
    let mut found = vec![];
    for (statement, then) in old.iter().zip(lower(path, after)?) {
        let written = statement.write.iter().flat_map(|w| &w.tables);
        let read = statement.relations.iter().filter_map(|r| r.table.as_ref());
        let mut touched = written.chain(read).chain(&statement.views);
        if kept.contains(&statement.fingerprint) || !touched.any(|t| changed.contains(t)) {
            continue;
        }
        // The text is the same, but the new schema can give it another meaning.
        let problems = breaks::breaks((statement, before), (&then, after), ignores);
        found.extend(problems.into_iter().map(|d| (statement, d)));
    }
    Ok(found)
}

/// One change to the schema can break many queries, so they are listed by cause.
fn print_broken(broken: &[(&Statement, analyze::Diagnostic)]) {
    const SHOWN: usize = 3;
    let mut causes: BTreeMap<&str, Vec<&(&Statement, analyze::Diagnostic)>> = BTreeMap::new();
    for found in broken {
        causes.entry(&found.1.message).or_default().push(found);
    }
    if !causes.is_empty() {
        println!("fails in the version that is still running");
    }
    for found in causes.values() {
        print!("+ {}", found[0].1);
        for (statement, _) in found.iter().take(SHOWN) {
            let loc = &statement.loc;
            println!("  {}:{} {}", loc.file, loc.line, one_line(&statement.sql));
            print_origins(statement);
        }
        if found.len() > SHOWN {
            println!("  and {} more", found.len() - SHOWN);
        }
        println!();
    }
}

/// The start of a query, for a report.
fn one_line(sql: &str) -> String {
    let text = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(200) {
        Some((end, _)) => format!("{} ...", &text[..end]),
        None => text,
    }
}

/// Does the same for both sides of a comparison at once.
fn both<T: Send>(first: impl FnOnce() -> T + Send, second: impl FnOnce() -> T) -> (T, T) {
    std::thread::scope(|scope| {
        let builder = std::thread::Builder::new().stack_size(STACK);
        let first = builder
            .spawn_scoped(scope, first)
            .expect("a thread can start");
        let second = second();
        (first.join().expect("already reported"), second)
    })
}

fn compare(args: Args) -> Result<ExitCode, String> {
    let rules = args.database.unwrap_or(&MYSQL);
    let (before, after) = both(
        || load(&args.before, "--before", rules, &args.contexts),
        || load(&args.after, "--after", rules, &args.contexts),
    );
    let (mut before, mut after) = (before?, after?);
    before.align(&mut after);
    let ignores = ignores(&args, &after)?;
    let mut suggester = Suggester::new(&after);
    let schema = diff::schema_changes(&before, &after);
    let separate = match (&args.before_queries, &args.after_queries) {
        (Some(old), Some(new)) if args.files.is_empty() => Some((old, new)),
        (None, None) => None,
        _ => {
            return Err(format!(
                "--before-queries and --after-queries go together and replace the file list\n{USAGE}"
            ));
        }
    };
    let (old, new) = match separate {
        Some((old, new)) => both(|| lower(old, &before), || lower(new, &after)),
        None => both(
            || lower_all(&args.files, &before),
            || lower_all(&args.files, &after),
        ),
    };
    let (old, new) = (old?, new?);
    let known = diff::Queries::new(&old);
    let mut queries = vec![];
    let mut added = vec![];
    let mut ignored = vec![];
    for (i, statement) in new.iter().enumerate() {
        let side = (statement, &after);
        let found = match separate {
            None => diff::Match::Same(&old[i]),
            Some(_) => known.find(statement),
        };
        let mut change = match found {
            diff::Match::Same(o) => diff::compare((o, &before), side, &ignores),
            diff::Match::Renewed(o) => diff::compare_rewritten((o, &before), side, &ignores),
            diff::Match::Added => {
                let problems = diff::problems(side, &ignores).into_iter();
                let (harmless, mut problems): (Vec<_>, Vec<_>) =
                    problems.partition(|d| d.ignored.is_some());
                ignored.extend(harmless.into_iter().map(|d| (statement, d)));
                if !problems.is_empty() {
                    suggester.fill(statement, &mut problems);
                    added.push((statement, problems));
                }
                continue;
            }
        };
        suggester.fill(statement, &mut change.worse);
        ignored.extend(change.ignored.iter().map(|d| (statement, d.clone())));
        if !change.worse.is_empty() || !change.better.is_empty() {
            queries.push((statement, change));
        }
    }
    let broken = match separate {
        Some((path, _)) if !rules.is_sqlite() => {
            broken(path, &old, &new, &schema, (&before, &after), &ignores)?
        }
        _ => vec![],
    };
    let (excused, broken): (Vec<_>, Vec<_>) =
        broken.into_iter().partition(|(_, d)| d.ignored.is_some());
    ignored.extend(excused);
    let worse = queries.iter().filter(|(_, c)| c.is_worse()).count();
    let more = queries.iter().filter(|(_, c)| !c.worse.is_empty()).count() - worse;
    let failed =
        worse > 0 || !broken.is_empty() || (args.strict && (more > 0 || !added.is_empty()));
    let code = ExitCode::from(u8::from(failed));

    let extra = redundant::find(&after, Some(&before), &new);
    if args.mermaid {
        let maps = (Map::new(&before, &old), Map::new(&after, &new));
        print!("{}", map::mermaid_changes(&maps.0, &maps.1, &schema));
        return Ok(code);
    }
    if args.json {
        let queries: Vec<_> = queries
            .iter()
            .map(|(s, change)| serde_json::json!({ "loc": s.loc, "sql": s.sql, "origins": s.origins, "change": change }))
            .collect();
        print_json(&serde_json::json!({
            "schema": schema,
            "redundant": extra,
            "queries": queries,
            "added": added
                .iter()
                .map(|(s, problems)| serde_json::json!({ "loc": s.loc, "sql": s.sql, "origins": s.origins, "problems": problems }))
                .collect::<Vec<_>>(),
            "broken": broken
                .iter()
                .map(|(s, problem)| serde_json::json!({ "loc": s.loc, "sql": s.sql, "origins": s.origins, "problem": problem }))
                .collect::<Vec<_>>(),
            "ignored": ignored
                .iter()
                .map(|(s, problem)| serde_json::json!({ "loc": s.loc, "sql": s.sql, "origins": s.origins, "problem": problem }))
                .collect::<Vec<_>>(),
        }))?;
        return Ok(code);
    }
    if !schema.is_empty() {
        println!("schema changes");
        schema
            .iter()
            .flat_map(|t| &t.changes)
            .for_each(|c| println!("  {c}"));
        extra.iter().for_each(|r| println!("  note: {r}"));
        println!();
    }
    for (statement, change) in &queries {
        let loc = &statement.loc;
        let verdict = match (change.is_worse(), change.worse.is_empty()) {
            (true, _) => "got worse",
            (false, false) => "runs more often",
            (false, true) => "got better",
        };
        println!("{}:{} {verdict}", loc.file, loc.line);
        println!("  {}", one_line(&statement.sql));
        print_origins(statement);
        change.schema.iter().for_each(|s| println!("  {s}"));
        change.worse.iter().for_each(|d| print!("+ {d}"));
        for d in &change.better {
            println!("- fixed[{}]: {}", d.code, d.message);
        }
        println!();
    }
    for (statement, problems) in &added {
        println!("{}:{} is new", statement.loc.file, statement.loc.line);
        println!("  {}", one_line(&statement.sql));
        print_origins(statement);
        problems.iter().for_each(|d| print!("+ {d}"));
        println!();
    }
    print_broken(&broken);
    println!("{} queries compared, {worse} got worse", new.len());
    print_ignored(&ignored);
    let unknown = new.iter().filter(|s| s.has_unknown()).count();
    if unknown > 0 {
        println!("{unknown} not fully understood, so problems there can be missed");
    }
    Ok(code)
}
