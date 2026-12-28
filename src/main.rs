use std::process::ExitCode;
use weir::plan::Statement;
use weir::{analyze, catalog::Catalog, diff, mysql, print};

const USAGE: &str = "\
usage: weir check --schema <schema.sql> [--json] <query.sql>...
       weir diff --before <schema.sql> --after <schema.sql> [--json] <query.sql>...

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
            ("check", "--schema") => parsed.schema = Some(value()?),
            ("diff", "--before") => parsed.before = Some(value()?),
            ("diff", "--after") => parsed.after = Some(value()?),
            (_, "--json") => parsed.json = true,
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
    if parsed.files.is_empty() {
        return Err(format!("no query files\n{USAGE}"));
    }
    match command.as_str() {
        "check" => check(parsed),
        "diff" => compare(parsed),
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

fn compare(args: Args) -> Result<ExitCode, String> {
    let before = load(args.before, "--before")?;
    let after = load(args.after, "--after")?;
    let (mut total, mut worse, mut unknown) = (0, 0, 0);
    let mut report = vec![];
    for file in &args.files {
        for (old, new) in lower(file, &before)?.iter().zip(&lower(file, &after)?) {
            total += 1;
            unknown += usize::from(new.root.has_unknown());
            let change = diff::compare((old, &before), (new, &after));
            worse += usize::from(!change.worse.is_empty());
            if change.worse.is_empty() && change.better.is_empty() {
                continue;
            }
            if args.json {
                report.push(serde_json::json!({ "loc": new.loc, "change": change }));
                continue;
            }
            let verdict = if change.worse.is_empty() {
                "got better"
            } else {
                "got worse"
            };
            println!("{}:{} {verdict}", new.loc.file, new.loc.line);
            change.schema.iter().for_each(|s| println!("  {s}"));
            for d in &change.worse {
                print!("+ {d}");
            }
            for d in &change.better {
                println!("- fixed[{}]: {}", d.code, d.message);
            }
            println!();
        }
    }
    if args.json {
        print_json(&report)?;
    } else {
        println!("{total} queries compared, {worse} got worse");
        if unknown > 0 {
            println!("{unknown} not fully understood, so problems there can be missed");
        }
    }
    Ok(if worse > 0 {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}
