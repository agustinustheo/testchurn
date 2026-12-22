use std::collections::{HashMap, HashSet};

use rayon::prelude::*;

use crate::{
    compare::{Rework, Shape, compare_tests, shape, source_changed},
    git::{self, Commit},
    imports::{Imports, Tree, is_code, is_test_name},
};

/// Commits with more code files are skipped: files in them change together by chance.
const MAX_COMMIT_FILES: usize = 30;
const MIN_CHANGES: usize = 5;
const MIN_REWORKED: usize = 2;
const MIN_SHARE: f64 = 0.2;
/// Below this share of checks on mock calls, a test mostly checks results.
const MIN_CALL_CHECKS: f64 = 0.1;

pub struct Test {
    pub path: String,
    pub sources: Vec<String>,
    pub shape: Shape,
    /// One entry for each commit that changed the code under test, newest first.
    pub changes: Vec<Change>,
}

pub struct Change {
    pub hash: String,
    pub subject: String,
    pub rework: Rework,
}

impl Change {
    pub fn is_reworked(&self) -> bool {
        !self.rework.calls.is_empty() || !self.rework.wiring.is_empty()
    }
}

#[derive(PartialEq)]
pub enum Verdict {
    Warn,
    Ok,
    NotEnoughData,
    NoSourceFound,
}

impl Test {
    pub fn reworked(&self) -> usize {
        self.changes.iter().filter(|c| c.is_reworked()).count()
    }

    pub fn share(&self) -> f64 {
        self.reworked() as f64 / self.changes.len().max(1) as f64
    }

    pub fn verdict(&self) -> Verdict {
        let checks_calls =
            self.shape.call_checks > 0 && self.shape.call_checks as f64 >= self.shape.checks as f64 * MIN_CALL_CHECKS;
        if self.sources.is_empty() {
            Verdict::NoSourceFound
        } else if self.changes.len() < MIN_CHANGES {
            Verdict::NotEnoughData
        } else if checks_calls && self.reworked() >= MIN_REWORKED && self.share() >= MIN_SHARE {
            Verdict::Warn
        } else {
            Verdict::Ok
        }
    }
}

/// A file version before and after a commit: path, old blob, new blob.
type Edit = (String, String, String);

struct Event {
    test: usize,
    commit: usize,
    sources: Vec<Edit>,
    edit: Option<Edit>,
}

/// Checks the tests in `rev`, or only the tests in `only`. The worst come first.
pub fn analyze(rev: &str, only: Option<&HashSet<String>>) -> Result<Vec<Test>, String> {
    let (tree, commits) = rayon::join(|| git::tree(rev), || git::log(rev));
    let (tree, commits) = (tree?, commits?);
    let git::Files { blobs, links, modules } = tree;
    let wanted: Vec<_> = blobs
        .into_iter()
        .filter(|(p, _)| is_code(p) || p.ends_with("package.json") || (p.contains("tsconfig") && p.ends_with(".json")))
        .collect();
    let mut blobs = git::blobs(
        wanted
            .iter()
            .map(|(_, oid)| oid)
            .chain(links.values())
            .map(String::as_str)
            .collect(),
    )?;
    let files: HashMap<String, String> = wanted
        .into_iter()
        .filter_map(|(path, oid)| Some((path, blobs.get(&oid)?.clone())))
        .collect();
    let shapes: Vec<(String, Shape)> = files
        .par_iter()
        .filter(|(path, _)| is_test_name(path) && only.is_none_or(|only| only.contains(*path)))
        // The history of these tests is in the submodule.
        .filter(|(path, _)| !modules.iter().any(|m| path.starts_with(m)))
        .filter_map(|(path, source)| {
            let shape = shape(source, path);
            if shape.is_none() {
                eprintln!("testchurn: skipped {path}, because its syntax is broken");
            }
            Some((path.clone(), shape?))
        })
        .filter(|(_, shape)| shape.cases > 0)
        .collect();
    let links = links
        .into_iter()
        .filter_map(|(path, oid)| Some((path, blobs.get(&oid)?.clone())))
        .collect();
    let imports = Imports::new(Tree::new(files, links));
    let mut tests: Vec<Test> = shapes
        .into_par_iter()
        .map(|(path, shape)| Test {
            sources: imports.sources(&path),
            path,
            shape,
            changes: vec![],
        })
        .collect();

    let events = walk(&tests, &commits);
    let source_edits: HashSet<&Edit> = events.iter().flat_map(|e| &e.sources).collect();
    let test_edits: HashSet<&Edit> = events.iter().filter_map(|e| e.edit.as_ref()).collect();
    let more = source_edits
        .iter()
        .chain(&test_edits)
        .flat_map(|e| [e.1.as_str(), e.2.as_str()]);
    let more = git::blobs(more.filter(|oid| !blobs.contains_key(*oid)).collect())?;
    blobs.extend(more);
    let text = |oid: &str| blobs.get(oid).map_or("", String::as_str);
    let changed: HashSet<&Edit> = source_edits
        .into_par_iter()
        .filter(|e| source_changed(text(&e.1), text(&e.2), &e.0))
        .collect();
    let reworks: HashMap<&Edit, Rework> = test_edits
        .into_par_iter()
        .filter_map(|e| Some((e, compare_tests(text(&e.1), text(&e.2), &e.0)?)))
        .collect();

    for event in events.iter().filter(|e| e.sources.iter().any(|s| changed.contains(s))) {
        let Commit { hash, subject, .. } = &commits[event.commit];
        let rework = match &event.edit {
            None => Rework::default(),
            Some(edit) => match reworks.get(edit) {
                Some(rework) => rework.clone(),
                None => continue,
            },
        };
        tests[event.test].changes.push(Change {
            hash: hash.clone(),
            subject: subject.clone(),
            rework,
        });
    }
    let badness = |t: &Test| t.reworked() as f64 * t.share();
    tests.sort_by(|a, b| badness(b).total_cmp(&badness(a)).then_with(|| a.path.cmp(&b.path)));
    Ok(tests)
}

/// Finds the commits that changed the code under each test while the test existed, through renames.
fn walk(tests: &[Test], commits: &[Commit]) -> Vec<Event> {
    let mut users: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, test) in tests.iter().enumerate() {
        test.sources.iter().for_each(|s| users.entry(s).or_default().push(i));
    }
    // From the path of a file at that time to its path today.
    let mut today: HashMap<&str, &str> = tests
        .iter()
        .flat_map(|t| t.sources.iter().chain([&t.path]))
        .map(|p| (p.as_str(), p.as_str()))
        .collect();
    let mut events = vec![];
    for (commit, Commit { files, .. }) in commits.iter().enumerate() {
        let mut sizes: HashMap<&str, usize> = HashMap::new();
        for file in files.iter().filter(|f| is_code(&f.path)) {
            *sizes.entry(&file.module).or_default() += 1;
        }
        let is_big = |module: &str| sizes.get(module).is_some_and(|size| *size > MAX_COMMIT_FILES);
        let edits: HashMap<&str, Edit> = files
            .iter()
            .filter(|f| matches!(f.status, b'M' | b'R') && f.old_oid != f.oid && !is_big(&f.module))
            .filter_map(|f| {
                Some((
                    *today.get(f.path.as_str())?,
                    (f.path.clone(), f.old_oid.clone(), f.oid.clone()),
                ))
            })
            .collect();
        // Before a commit creates a file, its path leads nowhere.
        let moved: Vec<_> = files
            .iter()
            .filter(|f| matches!(f.status, b'A' | b'R'))
            .filter_map(|f| Some((f, today.remove(f.path.as_str())?)))
            .collect();
        for (file, now) in moved.into_iter().filter(|(f, _)| f.status == b'R') {
            today.insert(&file.old_path, now);
        }
        if is_big("") {
            continue;
        }
        let existed: HashSet<&str> = today.values().copied().collect();
        let affected: HashSet<usize> = edits.keys().filter_map(|p| users.get(p)).flatten().copied().collect();
        for test in affected
            .into_iter()
            .filter(|&i| existed.contains(tests[i].path.as_str()))
        {
            let sources = tests[test]
                .sources
                .iter()
                .filter_map(|s| edits.get(s.as_str()).cloned())
                .collect();
            events.push(Event {
                test,
                commit,
                sources,
                edit: edits.get(tests[test].path.as_str()).cloned(),
            });
        }
    }
    events
}
