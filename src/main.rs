use std::process::ExitCode;
use weir::{analyze, catalog::Catalog, mysql, print};

const USAGE: &str = "usage: weir --schema <schema.sql> [--json] <query.sql>...";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<(), String> {
    let mut schema = None;
    let mut json = false;
    let mut files = vec![];
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--schema" => schema = Some(args.next().ok_or(USAGE)?),
            "--json" => json = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            flag if flag.starts_with('-') => return Err(format!("unknown flag {flag}\n{USAGE}")),
            _ => files.push(arg),
        }
    }
    let schema = schema.ok_or(USAGE)?;
    if files.is_empty() {
        return Err(USAGE.into());
    }

    let read = |path: &str| std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"));
    let catalog = Catalog::parse(&read(&schema)?).map_err(|e| format!("{schema}: {e}"))?;
    let mut report = vec![];
    for file in &files {
        let statements = mysql::lower_script(&read(file)?, file, &catalog)
            .map_err(|e| format!("{file}: {e}"))?;
        for statement in statements {
            let diagnostics = analyze::analyze(&statement, &catalog);
            if json {
                report.push(serde_json::json!({
                    "statement": statement,
                    "diagnostics": diagnostics,
                }));
                continue;
            }
            println!("{}", print::statement(&statement));
            for d in &diagnostics {
                println!("{d}");
            }
        }
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
    }
    Ok(())
}
