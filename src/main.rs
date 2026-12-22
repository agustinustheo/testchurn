mod analyze;
mod compare;
mod git;
mod imports;
mod syntax;

use std::{collections::HashSet, process::ExitCode};

use serde_json::json;

use analyze::{Change, Test, Verdict, analyze};

const HELP: &str = "\
Reads Git history and warns about tests that probably check implementation details.

Usage: testchurn [options] [revision]

  revision       Commit or branch to check (default: HEAD)
  --base <ref>   Check only the tests that changed since <ref>, for a pull request
  --json         Print all tests and numbers as JSON
  --fail         Exit with code 1 if there are warnings
  --help, --version

Exit codes: 0 done, 1 warnings with --fail, 2 error.";

const MAX_LISTED: usize = 20;
const MAX_EXAMPLES: usize = 3;

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(message) => {
            eprintln!("testchurn: {message}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<ExitCode, String> {
    let (mut rev, mut base, mut as_json, mut fail) = ("HEAD".to_string(), None, false, false);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => as_json = true,
            "--fail" => fail = true,
            "--base" => base = Some(args.next().ok_or("--base needs a branch or commit")?),
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(ExitCode::SUCCESS);
            }
            "--version" => {
                println!("{}", env!("CARGO_PKG_VERSION"));
                return Ok(ExitCode::SUCCESS);
            }
            option if option.starts_with('-') => return Err(format!("unknown option {option}\n\n{HELP}")),
            _ => rev = arg,
        }
    }
    if git::run(&["rev-parse", "--is-shallow-repository"])?.trim() == "true" {
        eprintln!("testchurn: this is a shallow clone, so most of the history is missing. In CI, fetch all commits.");
    }
    let only: Option<HashSet<String>> = match base {
        Some(base) => {
            let range = format!("{base}...{rev}");
            let changed = git::run(&["diff", "--name-only", "-z", "--no-relative", &range, "--"])?;
            Some(changed.split('\0').map(String::from).collect())
        }
        None => None,
    };
    let tests = analyze(&rev, only.as_ref())?;
    let warnings = tests.iter().filter(|t| t.verdict() == Verdict::Warn).count();
    if as_json {
        println!(
            "{:#}",
            json!({ "warnings": warnings, "tests": tests.iter().map(to_json).collect::<Vec<_>>() })
        );
    } else {
        print_report(&tests, warnings);
    }
    Ok(ExitCode::from((fail && warnings > 0) as u8))
}

fn to_json(test: &Test) -> serde_json::Value {
    json!({
        "path": test.path,
        "verdict": match test.verdict() {
            Verdict::Warn => "warn",
            Verdict::Ok => "ok",
            Verdict::NotEnoughData => "not-enough-data",
            Verdict::NoSourceFound => "no-source-found",
        },
        "sources": test.sources,
        "sourceChanges": test.changes.len(),
        "reworked": test.reworked(),
        "checks": test.shape.checks,
        "mockCallChecks": test.shape.call_checks,
        "commits": test.changes.iter().map(|c| json!({
            "hash": c.hash,
            "subject": c.subject,
            "changedCallChecks": c.rework.calls,
            "changedSetup": c.rework.wiring,
            "changedExpectedValues": c.rework.values,
            "newCases": c.rework.new_cases,
        })).collect::<Vec<_>>(),
    })
}

fn print_report(tests: &[Test], warnings: usize) {
    for test in tests.iter().filter(|t| t.verdict() == Verdict::Warn).take(MAX_LISTED) {
        println!("{}", test.path);
        println!(
            "  Reworked in {} of {} source changes ({:.0}%). {} of {} checks look at mock calls.",
            test.reworked(),
            test.changes.len(),
            test.share() * 100.0,
            test.shape.call_checks,
            test.shape.checks,
        );
        for change in test.changes.iter().filter(|c| c.is_reworked()).take(MAX_EXAMPLES) {
            println!("    {} {}", &change.hash[..9], shorten(&change.subject, 70));
            println!("              {}", reason(change));
        }
        println!();
    }
    if warnings > MAX_LISTED {
        println!("... and {} more. Use --json to see all.\n", warnings - MAX_LISTED);
    }
    let count = |verdict| tests.iter().filter(|t| t.verdict() == verdict).count();
    println!(
        "{} tests: {} probably check implementation details, {} held steady, {} have too little history, {} have no known source file.",
        tests.len(),
        warnings,
        count(Verdict::Ok),
        count(Verdict::NotEnoughData),
        count(Verdict::NoSourceFound),
    );
    if warnings > 0 {
        println!(
            "\"Reworked\" means that old test cases needed other mocks, fakes, constructor arguments or mock-call checks."
        );
        println!("History cannot tell a refactor from a real change in behavior, so read a test before you change it.");
    }
}

fn reason(change: &Change) -> String {
    let (what, items) = match change.rework.calls.as_slice() {
        [] => ("setup", change.rework.wiring.as_slice()),
        calls => ("mock-call check", calls),
    };
    let more = if items.len() > 1 {
        format!(" and {} more", items.len() - 1)
    } else {
        String::new()
    };
    format!("{what}: {}{more}", shorten(&items[0], 60))
}

fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.into()
    } else {
        text.chars().take(max - 3).chain("...".chars()).collect()
    }
}
