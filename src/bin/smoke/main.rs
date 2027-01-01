mod drift;
mod drive;
mod fixture;
mod lint;
mod record;
mod run;
mod schema;
mod stamp;

use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "\
smoke — EasyAI authoring-time smoke harness (docs/smoke-harness.md)

USAGE:
  smoke lint [paths...]           Lint recipes against schema/recipe.schema.json
  smoke run <recipe.json>...      Run the lifecycle matrix in disposable containers
      [--method <id>] [--image <img>]... [--mode pinned|live]
      [--inject network-cut|cancel|health-timeout|bad-exit]...
      [--fixtures <dir>] [--timeout <secs>] [--report <path>]
      [--result-root <dir>]
  smoke drive <recipe.json>       In-container lifecycle driver (internal)
      [--method <id>] [--result-dir <dir>] [--image <img>] [--mode pinned|live]
      [--fixtures <dir>] [--inject <injection>]
  smoke record <repo-url>         Record GitHub API responses and release assets
      [--out <fixtures-dir>] [--asset <name>]...
  smoke stamp <recipe.json> <result.json>...
                                  Write passing smoke results into recipe verification
  smoke drift --current <summary.json> [--previous <summary.json>]
      [--catalog <dir>] [--stamp] [--issue-body <path>]
                                  Compare nightly results, mark stale recipes, write issue
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Injection {
    NetworkCut,
    Cancel,
    BadExit,
    HealthTimeout,
}

impl Injection {
    pub fn as_str(&self) -> &'static str {
        match self {
            Injection::NetworkCut => "network-cut",
            Injection::Cancel => "cancel",
            Injection::BadExit => "bad-exit",
            Injection::HealthTimeout => "health-timeout",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "network-cut" => Some(Injection::NetworkCut),
            "cancel" => Some(Injection::Cancel),
            "bad-exit" => Some(Injection::BadExit),
            "health-timeout" => Some(Injection::HealthTimeout),
            _ => None,
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first().map(String::as_str) else {
        print!("{USAGE}");
        return ExitCode::from(2);
    };
    match command {
        "lint" => run_lint(&args[1..]),
        "run" => run_matrix(&args[1..]),
        "drive" => run_drive(&args[1..]),
        "record" => run_record(&args[1..]),
        "stamp" => run_stamp(&args[1..]),
        "drift" => run_drift(&args[1..]),
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("smoke: unknown command '{other}'\n");
            eprint!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn run_lint(args: &[String]) -> ExitCode {
    let mut paths: Vec<PathBuf> = args.iter().map(PathBuf::from).collect();
    if paths.is_empty() {
        paths.push(PathBuf::from("catalog"));
    }
    let reports = lint::lint_paths(&paths);
    let mut failed = false;
    for report in &reports {
        if report.errors.is_empty() {
            println!("ok    {}", report.path.display());
        } else {
            failed = true;
            println!("FAIL  {}", report.path.display());
            for error in &report.errors {
                println!("      - {error}");
            }
        }
    }
    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn value_arg<'a>(args: &'a [String], index: &mut usize, flag: &str) -> Result<&'a str, String> {
    *index += 1;
    args.get(*index)
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_injection(raw: &str) -> Result<Injection, String> {
    Injection::parse(raw).ok_or_else(|| {
        format!("unknown injection '{raw}' (expected network-cut|cancel|health-timeout|bad-exit)")
    })
}

fn run_drive(args: &[String]) -> ExitCode {
    let mut recipe_path: Option<PathBuf> = None;
    let mut method_id: Option<String> = None;
    let mut result_dir: Option<PathBuf> = None;
    let mut image = "host".to_string();
    let mut mode = "pinned".to_string();
    let mut fixtures: Option<PathBuf> = None;
    let mut injection: Option<Injection> = None;

    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--method" => match value_arg(args, &mut index, arg) {
                Ok(value) => method_id = Some(value.to_string()),
                Err(err) => return fail_usage(&err),
            },
            "--result-dir" => match value_arg(args, &mut index, arg) {
                Ok(value) => result_dir = Some(PathBuf::from(value)),
                Err(err) => return fail_usage(&err),
            },
            "--image" => match value_arg(args, &mut index, arg) {
                Ok(value) => image = value.to_string(),
                Err(err) => return fail_usage(&err),
            },
            "--mode" => match value_arg(args, &mut index, arg) {
                Ok(value) => mode = value.to_string(),
                Err(err) => return fail_usage(&err),
            },
            "--fixtures" => match value_arg(args, &mut index, arg) {
                Ok(value) => fixtures = Some(PathBuf::from(value)),
                Err(err) => return fail_usage(&err),
            },
            "--inject" => match value_arg(args, &mut index, arg) {
                Ok(value) => match parse_injection(value) {
                    Ok(parsed) => injection = Some(parsed),
                    Err(err) => return fail_usage(&err),
                },
                Err(err) => return fail_usage(&err),
            },
            other if other.starts_with('-') => {
                return fail_usage(&format!("unknown option '{other}'"));
            }
            other => {
                if recipe_path.is_some() {
                    return fail_usage(&format!("unexpected argument '{other}'"));
                }
                recipe_path = Some(PathBuf::from(other));
            }
        }
        index += 1;
    }
    let Some(recipe_path) = recipe_path else {
        return fail_usage("missing <recipe.json>");
    };
    let Some(result_dir) = result_dir else {
        return fail_usage("missing --result-dir");
    };
    if mode != "pinned" && mode != "live" {
        return fail_usage(&format!("invalid --mode '{mode}' (expected pinned|live)"));
    }

    let opts = drive::DriveOptions {
        recipe_path,
        method_id,
        result_dir,
        image,
        mode,
        fixtures,
        injection,
    };
    let result = drive::drive(&opts);
    println!(
        "verdict={} recipe={} method={} assertions={}/{}",
        result.verdict,
        result.recipe_id,
        result.method_id,
        result
            .assertions
            .iter()
            .filter(|assertion| assertion.pass)
            .count(),
        result.assertions.len()
    );
    for assertion in result.assertions.iter().filter(|assertion| !assertion.pass) {
        println!("  FAIL {} {}", assertion.name, assertion.detail);
    }
    if result.verdict == "pass" {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

fn run_record(args: &[String]) -> ExitCode {
    let mut repo: Option<String> = None;
    let mut out: Option<PathBuf> = None;
    let mut assets = Vec::new();

    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--out" => match value_arg(args, &mut index, arg) {
                Ok(value) => out = Some(PathBuf::from(value)),
                Err(err) => return fail_usage(&err),
            },
            "--asset" => match value_arg(args, &mut index, arg) {
                Ok(value) => assets.push(value.to_string()),
                Err(err) => return fail_usage(&err),
            },
            other if other.starts_with('-') => {
                return fail_usage(&format!("unknown option '{other}'"));
            }
            other => {
                if repo.is_some() {
                    return fail_usage(&format!("unexpected argument '{other}'"));
                }
                repo = Some(other.to_string());
            }
        }
        index += 1;
    }
    let Some(repo) = repo else {
        return fail_usage("missing <repo-url>");
    };
    let Some(out) = out else {
        return fail_usage("missing --out");
    };
    let opts = record::RecordOptions { repo, out, assets };
    match record::record(&opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("smoke record: {err}");
            ExitCode::from(1)
        }
    }
}

fn run_stamp(args: &[String]) -> ExitCode {
    if args.len() < 2 {
        return fail_usage("usage: smoke stamp <recipe.json> <result.json>...");
    }
    let recipe_path = PathBuf::from(&args[0]);
    let results: Vec<PathBuf> = args[1..].iter().map(PathBuf::from).collect();
    match stamp::stamp(&recipe_path, &results) {
        Ok(applied) => {
            println!(
                "stamped {} scope(s) into {}",
                applied,
                recipe_path.display()
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("smoke stamp: {err}");
            ExitCode::from(1)
        }
    }
}

fn run_drift(args: &[String]) -> ExitCode {
    let mut current: Option<PathBuf> = None;
    let mut previous: Option<PathBuf> = None;
    let mut catalog = PathBuf::from("catalog");
    let mut stamp = false;
    let mut issue_body: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--current" => match value_arg(args, &mut index, arg) {
                Ok(value) => current = Some(PathBuf::from(value)),
                Err(err) => return fail_usage(&err),
            },
            "--previous" => match value_arg(args, &mut index, arg) {
                Ok(value) => previous = Some(PathBuf::from(value)),
                Err(err) => return fail_usage(&err),
            },
            "--catalog" => match value_arg(args, &mut index, arg) {
                Ok(value) => catalog = PathBuf::from(value),
                Err(err) => return fail_usage(&err),
            },
            "--issue-body" => match value_arg(args, &mut index, arg) {
                Ok(value) => issue_body = Some(PathBuf::from(value)),
                Err(err) => return fail_usage(&err),
            },
            "--stamp" => stamp = true,
            other => return fail_usage(&format!("unknown argument '{other}'")),
        }
        index += 1;
    }
    let Some(current) = current else {
        return fail_usage("missing --current <summary.json>");
    };
    let opts = drift::DriftOptions {
        current,
        previous,
        catalog,
        stamp,
        issue_body,
    };
    match drift::drift(&opts) {
        Ok(report) => {
            println!(
                "drift: {} failure(s), {} regression(s), {} stale marked, {} cleared, {} scope(s) stamped",
                report.failures.len(),
                report.regressions.len(),
                report.marked_stale.len(),
                report.cleared_stale.len(),
                report.stamped
            );
            for cell in &report.failures {
                println!("  FAIL {}", cell.cell_id);
            }
            if report.failures.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(err) => {
            eprintln!("smoke drift: {err}");
            ExitCode::from(1)
        }
    }
}

fn run_matrix(args: &[String]) -> ExitCode {
    let mut recipes = Vec::new();
    let mut method_id: Option<String> = None;
    let mut images = Vec::new();
    let mut mode = "pinned".to_string();
    let mut injections = Vec::new();
    let mut fixtures: Option<PathBuf> = None;
    let mut timeout_secs: u64 = 900;
    let mut report: Option<PathBuf> = None;
    let mut result_root: Option<PathBuf> = None;

    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            for rest in &args[index + 1..] {
                recipes.push(PathBuf::from(rest));
            }
            break;
        }
        match arg {
            "--method" => match value_arg(args, &mut index, arg) {
                Ok(value) => method_id = Some(value.to_string()),
                Err(err) => return fail_usage(&err),
            },
            "--image" => match value_arg(args, &mut index, arg) {
                Ok(value) => images.push(value.to_string()),
                Err(err) => return fail_usage(&err),
            },
            "--mode" => match value_arg(args, &mut index, arg) {
                Ok(value) => mode = value.to_string(),
                Err(err) => return fail_usage(&err),
            },
            "--inject" => match value_arg(args, &mut index, arg) {
                Ok(value) => match parse_injection(value) {
                    Ok(parsed) => injections.push(parsed),
                    Err(err) => return fail_usage(&err),
                },
                Err(err) => return fail_usage(&err),
            },
            "--fixtures" => match value_arg(args, &mut index, arg) {
                Ok(value) => fixtures = Some(PathBuf::from(value)),
                Err(err) => return fail_usage(&err),
            },
            "--timeout" => match value_arg(args, &mut index, arg) {
                Ok(value) => match value.parse::<u64>() {
                    Ok(parsed) if parsed > 0 => timeout_secs = parsed,
                    _ => return fail_usage(&format!("invalid --timeout '{value}'")),
                },
                Err(err) => return fail_usage(&err),
            },
            "--report" => match value_arg(args, &mut index, arg) {
                Ok(value) => report = Some(PathBuf::from(value)),
                Err(err) => return fail_usage(&err),
            },
            "--result-root" => match value_arg(args, &mut index, arg) {
                Ok(value) => result_root = Some(PathBuf::from(value)),
                Err(err) => return fail_usage(&err),
            },
            other if other.starts_with('-') => {
                return fail_usage(&format!("unknown option '{other}'"));
            }
            other => recipes.push(PathBuf::from(other)),
        }
        index += 1;
    }
    if recipes.is_empty() {
        return fail_usage("missing <recipe.json>");
    }
    if mode != "pinned" && mode != "live" {
        return fail_usage(&format!("invalid --mode '{mode}' (expected pinned|live)"));
    }
    let smoke_bin = match std::env::current_exe() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("smoke run: cannot locate current executable: {err}");
            return ExitCode::from(1);
        }
    };
    let opts = run::RunOptions {
        recipes,
        method_id,
        images,
        mode,
        injections,
        fixtures,
        timeout_secs,
        report,
        result_root: result_root.unwrap_or_else(|| PathBuf::from("target/smoke-results")),
        smoke_bin,
    };
    match run::run(&opts) {
        Ok(summary) => {
            for cell in &summary.cells {
                match &cell.error {
                    Some(err) => println!("FAIL  {}  {}", cell.cell_id, err),
                    None => println!("{}  {}  {}", cell.verdict, cell.cell_id, cell.result_path),
                }
            }
            println!(
                "{} cells: {} passed, {} failed",
                summary.cells.len(),
                summary
                    .cells
                    .iter()
                    .filter(|cell| cell.verdict == "pass")
                    .count(),
                summary
                    .cells
                    .iter()
                    .filter(|cell| cell.verdict != "pass")
                    .count()
            );
            if summary.cells.iter().all(|cell| cell.verdict == "pass") {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(err) => {
            eprintln!("smoke run: {err}");
            ExitCode::from(1)
        }
    }
}

fn fail_usage(message: &str) -> ExitCode {
    eprintln!("smoke: {message}\n");
    eprint!("{USAGE}");
    ExitCode::from(2)
}
