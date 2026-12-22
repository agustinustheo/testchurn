//! Runs the program on a small Git repository and checks the report.

use std::{fs, path::Path, process::Command};

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git").current_dir(repo).args(args).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

fn commit(repo: &Path, message: &str, files: &[(&str, String)]) {
    for (path, content) in files {
        let path = repo.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    git(repo, &["add", "-A"]);
    git(
        repo,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.test",
            "commit",
            "-qm",
            message,
        ],
    );
}

fn testchurn(repo: &Path, args: &[&str]) -> (Option<i32>, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_testchurn"))
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    (output.status.code(), String::from_utf8(output.stdout).unwrap())
}

fn order(version: usize) -> String {
    format!("export function placeOrder(db) {{ return db.save({version}) }}\n")
}

/// Checks the arguments of the mock, so it breaks each time the code changes.
fn mocked_test(version: usize) -> String {
    format!(
        "import {{ placeOrder }} from '@shop/core'\n\
         it('saves', () => {{ const db = {{ save: vi.fn() }}; placeOrder(db); expect(db.save).toHaveBeenCalledWith({version}) }})\n"
    )
}

/// Checks a result. It gets a new case for each version, but the old cases stay.
fn result_test(versions: usize) -> String {
    let cases: String = (0..=versions)
        .map(|v| format!("it('case {v}', () => {{ expect(placeOrder({{ save: () => {v} }})).toBe({v}) }})\n"))
        .collect();
    format!("import {{ placeOrder }} from '../src/order'\n{cases}")
}

#[test]
fn warns_about_the_test_that_breaks_with_each_source_change() {
    let repo = Path::new(env!("CARGO_TARGET_TMPDIR")).join("repo");
    let _ = fs::remove_dir_all(&repo);
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);

    let source = "packages/core/src/order.ts";
    let (mocked, result) = ("apps/web/tests/checkout.test.ts", "packages/core/tests/order.test.ts");
    commit(
        &repo,
        "start",
        &[
            // The package entry points to a build that is not in Git, and re-exports the source file.
            (
                "packages/core/package.json",
                r#"{"name":"@shop/core","exports":"./dist/index.js"}"#.into(),
            ),
            ("packages/core/src/index.ts", "export * from './order.js'\n".into()),
            (source, order(0)),
            (mocked, mocked_test(0)),
            (result, result_test(0)),
        ],
    );
    for v in 1..=3 {
        commit(
            &repo,
            "change",
            &[(source, order(v)), (mocked, mocked_test(v)), (result, result_test(v))],
        );
    }
    // A rename keeps the history. A comment, a new format and a commit with many files do not count.
    git(&repo, &["mv", mocked, "apps/web/tests/order-page.test.ts"]);
    let mocked = "apps/web/tests/order-page.test.ts";
    commit(&repo, "move", &[]);
    commit(
        &repo,
        "comment",
        &[
            (source, format!("// note\n{}", order(3))),
            (mocked, mocked_test(3).replace('\'', "\"")),
        ],
    );
    let mut sweep: Vec<_> = (0..40).map(|i| (format!("src/{i}.ts"), String::new())).collect();
    sweep.extend([(source.into(), order(9)), (mocked.into(), mocked_test(9))]);
    commit(
        &repo,
        "sweep",
        &sweep.iter().map(|(p, c)| (p.as_str(), c.clone())).collect::<Vec<_>>(),
    );
    git(&repo, &["branch", "base"]);

    let verdicts = |args: &[&str]| -> Vec<(String, String, u64, u64)> {
        let report: serde_json::Value = serde_json::from_str(&testchurn(&repo, args).1).unwrap();
        let text = |v: &serde_json::Value| v.as_str().unwrap().to_string();
        let tests = report["tests"].as_array().unwrap().iter();
        tests
            .map(|t| {
                (
                    text(&t["path"]),
                    text(&t["verdict"]),
                    t["reworked"].as_u64().unwrap(),
                    t["sourceChanges"].as_u64().unwrap(),
                )
            })
            .collect()
    };
    let too_little = |path: &str, reworked| (path.to_string(), "not-enough-data".to_string(), reworked, 3);
    assert_eq!(verdicts(&["--json"]), [too_little(mocked, 3), too_little(result, 0)]);

    for v in 10..=11 {
        commit(&repo, "change", &[(source, order(v)), (mocked, mocked_test(v))]);
    }
    let warn = (mocked.to_string(), "warn".to_string(), 5, 5);
    assert_eq!(
        verdicts(&["--json"]),
        [warn.clone(), (result.into(), "ok".into(), 0, 5)]
    );
    assert_eq!(verdicts(&["--json", "--base", "base"]), [warn]);

    let (code, report) = testchurn(&repo, &[]);
    assert_eq!(code, Some(0));
    assert!(
        report.starts_with(&format!("{mocked}\n  Reworked in 5 of 5 source changes (100%).")),
        "{report}"
    );
    assert_eq!(testchurn(&repo, &["--fail"]).0, Some(1));
    assert_eq!(testchurn(&repo, &["--base", "no-such-branch"]).0, Some(2));
}
