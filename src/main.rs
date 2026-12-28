use std::process::ExitCode;
use weir::plan::Statement;
use weir::{analyze, catalog::Catalog, diff, map, map::Map, mysql, print};

const USAGE: &str = "\
usage: weir check --schema <schema.sql> [--json] <query.sql>...
       weir diff --before <schema.sql> --after <schema.sql> [--json|--mermaid] [query.sql]...
       weir map --schema <schema.sql> [--mermaid] [query.sql]...

A schema file holds CREATE TABLE statements or the output of mysqldump --no-data.
Queries given to map add the relations that their joins suggest.

diff exits with 1 if a query got worse. Any error exits with 2.";

/// Long chains of AND and OR nest deeply, so the work gets a roomy stack.
const STACK: usize = 256 * 1024 * 1024;

fn main() -> ExitCode {
    let worker = std::thread::Builder::new().stack_size(STACK).spawn(run);
    let result = match worker.map(|w| w.join()) {
        Ok(Ok(result)) => result,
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
    before: Option<String>,
    after: Option<String>,
    json: bool,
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
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a file\n{USAGE}"));
        match (command.as_str(), arg.as_str()) {
            ("check" | "map", "--schema") => parsed.schema = Some(value()?),
            ("diff", "--before") => parsed.before = Some(value()?),
            ("diff", "--after") => parsed.after = Some(value()?),
            ("check" | "diff", "--json") => parsed.json = true,
            ("diff" | "map", "--mermaid") => parsed.mermaid = true,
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
    if parsed.files.is_empty() && command == "check" {
        return Err(format!("no query files\n{USAGE}"));
    }
    match command.as_str() {
        "check" => check(parsed),
        "diff" => compare(parsed),
        "map" => draw(parsed),
        other => Err(format!("unknown command {other}\n{USAGE}")),
    }
}

fn read(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))
}

fn load(path: Option<String>, flag: &str) -> Result<Catalog, String> {
    let path = path.ok_or(format!("{flag} is required\n{USAGE}"))?;
    Catalog::parse(&read(&path)?).map_err(|e| format!("{path}: {e}"))
}

fn lower(file: &str, catalog: &Catalog) -> Result<Vec<Statement>, String> {
    mysql::lower_script(&read(file)?, file, catalog).map_err(|e| format!("{file}: {e}"))
}

fn print_json(value: &impl serde::Serialize) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(value).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn check(args: Args) -> Result<ExitCode, String> {
    let catalog = load(args.schema, "--schema")?;
    let mut report = vec![];
    for file in &args.files {
        for statement in lower(file, &catalog)? {
            let diagnostics = analyze::analyze(&statement, &catalog);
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

fn lower_all(files: &[String], catalog: &Catalog) -> Result<Vec<Statement>, String> {
    let files = files.iter().map(|f| lower(f, catalog));
    Ok(files.collect::<Result<Vec<_>, _>>()?.concat())
}

fn draw(args: Args) -> Result<ExitCode, String> {
    let catalog = load(args.schema, "--schema")?;
    let map = Map::new(&catalog, &lower_all(&args.files, &catalog)?);
    if args.mermaid {
        print!("{}", map.mermaid());
    } else {
        print_json(&map)?;
    }
    Ok(ExitCode::SUCCESS)
}

fn compare(args: Args) -> Result<ExitCode, String> {
    let before = load(args.before, "--before")?;
    let after = load(args.after, "--after")?;
    let old = lower_all(&args.files, &before)?;
    let new = lower_all(&args.files, &after)?;
    let schema = diff::schema_changes(&before, &after);
    let queries: Vec<_> = old
        .iter()
        .zip(&new)
        .map(|(old, new)| (&new.loc, diff::compare((old, &before), (new, &after))))
        .filter(|(_, c)| !c.worse.is_empty() || !c.better.is_empty())
        .collect();
    let worse = queries.iter().filter(|(_, c)| !c.worse.is_empty()).count();
    let code = ExitCode::from(u8::from(worse > 0));

    if args.mermaid {
        let maps = (Map::new(&before, &old), Map::new(&after, &new));
        print!("{}", map::mermaid_changes(&maps.0, &maps.1, &schema));
        return Ok(code);
    }
    if args.json {
        let queries: Vec<_> = queries
            .iter()
            .map(|(loc, change)| serde_json::json!({ "loc": loc, "change": change }))
            .collect();
        print_json(&serde_json::json!({ "schema": schema, "queries": queries }))?;
        return Ok(code);
    }
    if !schema.is_empty() {
        println!("schema changes");
        schema
            .iter()
            .flat_map(|t| &t.changes)
            .for_each(|c| println!("  {c}"));
        println!();
    }
    for (loc, change) in &queries {
        let verdict = if change.worse.is_empty() {
            "got better"
        } else {
            "got worse"
        };
        println!("{}:{} {verdict}", loc.file, loc.line);
        change.schema.iter().for_each(|s| println!("  {s}"));
        change.worse.iter().for_each(|d| print!("+ {d}"));
        for d in &change.better {
            println!("- fixed[{}]: {}", d.code, d.message);
        }
        println!();
    }
    println!("{} queries compared, {worse} got worse", new.len());
    let unknown = new.iter().filter(|s| s.root.has_unknown()).count();
    if unknown > 0 {
        println!("{unknown} not fully understood, so problems there can be missed");
    }
    Ok(code)
}
