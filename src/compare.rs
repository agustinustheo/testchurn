use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
};

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_codegen::{Codegen, CodegenOptions, CommentOptions, Context, Gen, GenExpr};
use oxc_span::ContentEq;
use oxc_syntax::precedence::Precedence;

use crate::syntax::{is_component, markup, parse_runtime};

/// What a commit did to the test cases that already existed.
#[derive(Default, Clone)]
pub struct Rework {
    /// Checks on mock calls that were changed or deleted.
    pub calls: Vec<String>,
    /// Wiring that had to change: mocks, hand-written fakes and constructor arguments.
    pub wiring: Vec<String>,
    /// Other checks that were changed or deleted. Often a real change in behavior.
    pub values: Vec<String>,
    pub new_cases: usize,
}

/// One test case, or everything outside the test cases.
#[derive(Default)]
struct Scope {
    title: String,
    checks: Vec<Check>,
    wiring: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Check {
    text: String,
    /// The check looks at the calls of a mock.
    on_calls: bool,
}

/// What a test file contains today.
#[derive(Default)]
pub struct Shape {
    pub cases: usize,
    pub checks: usize,
    pub call_checks: usize,
}

/// `None` if the syntax of the file is broken.
pub fn shape(source: &str, path: &str) -> Option<Shape> {
    let scopes = scopes(source, path)?;
    let checks = || scopes.iter().flat_map(|s| &s.checks);
    Some(Shape {
        cases: scopes.len() - 1,
        checks: checks().count(),
        call_checks: checks().filter(|c| c.on_calls).count(),
    })
}

/// `None` if the syntax of a version is broken.
pub fn compare_tests(old: &str, new: &str, path: &str) -> Option<Rework> {
    let (old, mut new) = (scopes(old, path)?, scopes(new, path)?);
    let mut rework = Rework::default();
    let mut unmatched = vec![];
    let mut added_checks = false;
    let mut added_wiring = vec![];
    for before in old {
        let Some(i) = new.iter().position(|s| s.title == before.title) else {
            unmatched.push(before);
            continue;
        };
        let after = new.swap_remove(i);
        let gone = missing(&before.checks, &after.checks);
        let (calls, values): (Vec<_>, _) = gone.into_iter().partition(|c| c.on_calls);
        rework.calls.extend(calls.into_iter().map(|c| c.text));
        rework.values.extend(values.into_iter().map(|c| c.text));
        added_checks |= !missing(&after.checks, &before.checks).is_empty();
        let added = missing(&after.wiring, &before.wiring);
        let gone = missing(&before.wiring, &after.wiring);
        rework.wiring.extend(
            gone.into_iter()
                .filter(|old| !added.iter().any(|new| extends(new, old))),
        );
        added_wiring.extend(added);
    }
    for before in unmatched {
        // The same checks under a new title are only a rename.
        match new.iter().position(|s| missing(&before.checks, &s.checks).is_empty()) {
            Some(i) => drop(new.swap_remove(i)),
            None => rework.values.extend(before.checks.into_iter().map(|c| c.text)),
        }
    }
    rework.new_cases = new.len();
    // More mocks are normal with new cases or checks. Without them, the old cases needed the mocks to keep passing.
    if new.is_empty() && !added_checks && rework.values.is_empty() {
        rework.wiring.extend(added_wiring);
    }
    Some(rework)
}

/// True if `new` is `old` with only insertions.
fn extends(new: &str, old: &str) -> bool {
    let mut new = new.chars();
    old.chars().all(|c| new.any(|n| n == c))
}

/// Items of `a` that `b` does not have, counting repeats.
fn missing<T: Hash + Eq + Clone>(a: &[T], b: &[T]) -> Vec<T> {
    let mut left: HashMap<&T, usize> = HashMap::new();
    b.iter().for_each(|item| *left.entry(item).or_default() += 1);
    a.iter()
        .filter(|item| match left.get_mut(item) {
            Some(n) if *n > 0 => {
                *n -= 1;
                false
            }
            _ => true,
        })
        .cloned()
        .collect()
}

/// True if a source file changed in more than comments, format, imports and types.
pub fn source_changed(old: &str, new: &str, path: &str) -> bool {
    if is_component(path) && markup(old) != markup(new) {
        return true;
    }
    let allocator = Allocator::default();
    let parse = |source| {
        let mut program = parse_runtime(&allocator, source, path)?;
        program
            .body
            .retain(|statement| !matches!(statement, Statement::ImportDeclaration(_)));
        Some(program.body)
    };
    match (parse(old), parse(new)) {
        (Some(old), Some(new)) => old.content_ne(&new),
        _ => false,
    }
}

/// `None` if the syntax of the file is broken.
fn scopes(source: &str, path: &str) -> Option<Vec<Scope>> {
    let allocator = Allocator::default();
    let program = parse_runtime(&allocator, source, path)?;
    let mut collector = Collector {
        scopes: vec![Scope::default()],
        ..Collector::default()
    };
    collector.visit_program(&program);
    Some(collector.scopes)
}

#[derive(Default)]
struct Collector {
    scopes: Vec<Scope>,
    current: usize,
    titles: Vec<String>,
    imported: HashSet<String>,
    /// Functions that come from `node:assert`.
    asserts: HashSet<String>,
    /// Inside a check or a mock, only a new check counts.
    in_check: bool,
    in_wiring: bool,
}

/// The code of a node, without comments and format.
fn text(print: impl FnOnce(&mut Codegen)) -> String {
    let mut codegen = Codegen::new().with_options(CodegenOptions {
        single_quote: true,
        comments: CommentOptions::disabled(),
        ..CodegenOptions::default()
    });
    print(&mut codegen);
    // A new indent in an inline snapshot is also only format.
    codegen
        .into_source_text()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn call_text(call: &CallExpression) -> String {
    text(|p| call.print_expr(p, Precedence::Lowest, Context::default()))
}

const TEST: [&str; 6] = ["it", "test", "fit", "xit", "xtest", "specify"];
const SUITE: [&str; 5] = ["describe", "suite", "context", "fdescribe", "xdescribe"];
/// Calls on `test` that do not make a test case.
const NOT_CASE: [&str; 9] = [
    "beforeEach",
    "beforeAll",
    "afterEach",
    "afterAll",
    "step",
    "extend",
    "override",
    "use",
    "setTimeout",
];
const MOCK_LIBRARY: [&str; 5] = ["vi", "vitest", "jest", "mock", "sinon"];
const MOCK_MAKERS: [&str; 13] = [
    "fn",
    "mock",
    "doMock",
    "spyOn",
    "hoisted",
    "stub",
    "spy",
    "fake",
    "method",
    "createStubInstance",
    "unstable_mockModule",
    "mockModule",
    "module",
];

impl Collector {
    fn wiring(&mut self, text: String) {
        if !self.in_check && !self.in_wiring {
            self.scopes[self.current].wiring.push(text);
        }
    }

    /// Visits the inside of a mock or fake, which can contain checks.
    fn inside_wiring(&mut self, walk: impl FnOnce(&mut Self)) {
        let outer = std::mem::replace(&mut self.in_wiring, true);
        walk(self);
        self.in_wiring = outer;
    }
}

impl<'a> Visit<'a> for Collector {
    fn visit_import_declaration(&mut self, import: &ImportDeclaration<'a>) {
        let names = import.specifiers.iter().flatten().map(|s| s.local().name.to_string());
        if matches!(
            import.source.value.as_str(),
            Some("assert" | "node:assert" | "assert/strict" | "node:assert/strict")
        ) {
            self.asserts.extend(names);
        } else {
            self.imported.extend(names);
        }
    }

    fn visit_new_expression(&mut self, new: &NewExpression<'a>) {
        if let Expression::Identifier(class) = &new.callee
            && self.imported.contains(class.name.as_str())
        {
            self.wiring(format!("new {} with {} arguments", class.name, new.arguments.len()));
        }
        walk::walk_new_expression(self, new);
    }

    fn visit_object_property(&mut self, property: &ObjectProperty<'a>) {
        if matches!(
            property.value,
            Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_)
        ) {
            self.wiring(text(|p| property.print(p, Context::default())));
            self.inside_wiring(|c| walk::walk_object_property(c, property));
        } else {
            walk::walk_object_property(self, property);
        }
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let mut names = vec![];
        chain(&call.callee, &mut names);
        let has = |options: &[&str]| options.iter().any(|o| names.contains(o));
        let root = names.last().copied().unwrap_or_default();

        let is_suite = has(&SUITE);
        if (TEST.contains(&root) || is_suite) && !has(&NOT_CASE) && has_body(call) {
            self.titles
                .push(text(|p| call.arguments[0].print(p, Context::default())));
            let outer = self.current;
            if !is_suite {
                self.current = self.scopes.len();
                self.scopes.push(Scope {
                    title: self.titles.join(" > "),
                    ..Scope::default()
                });
            }
            walk::walk_call_expression(self, call);
            self.current = outer;
            self.titles.pop();
        } else if MOCK_LIBRARY.contains(&root) && names.len() > 1 && has(&MOCK_MAKERS)
            || names[..names.len().max(1) - 1].iter().any(|n| {
                n.strip_prefix("mock")
                    .is_some_and(|rest| rest.starts_with(char::is_uppercase))
            })
        {
            let mut code = call_text(call);
            // A mocked file that only moved is still the same mock.
            if let Some(Argument::StringLiteral(path)) = call.arguments.first() {
                let path = path.value.display().to_string();
                code = code.replace(&path, path.rsplit('/').next().unwrap_or(&path));
            }
            self.wiring(code);
            self.inside_wiring(|c| walk::walk_call_expression(c, call));
        } else if ["expect", "assert"]
            .iter()
            // `expect` and `expectError`, but not `expected`
            .any(|word| root.strip_prefix(word).is_some_and(|rest| !rest.starts_with(char::is_lowercase)))
            || self.asserts.contains(root)
            // `sinon.assert.calledOnce(spy)`, `t.assert.equal(a, b)` and `request(app).get(url).expect(200)`
            || names.len() > 1 && has(&["assert", "expect"])
        {
            if !self.in_check {
                let mut mock_calls = MockCalls(false);
                mock_calls.visit_call_expression(call);
                let check = Check {
                    text: call_text(call),
                    on_calls: mock_calls.0,
                };
                self.scopes[self.current].checks.push(check);
            }
            let outer = std::mem::replace(&mut self.in_check, true);
            walk::walk_call_expression(self, call);
            self.in_check = outer;
        } else {
            walk::walk_call_expression(self, call);
        }
    }
}

/// True for `it('title', () => {})`, `it('title', withServer(() => {}))` and `it(row.title, row.run)`,
/// false for `it.each(table)`.
fn has_body(call: &CallExpression) -> bool {
    let is_function = |a: &Argument| {
        matches!(
            a,
            Argument::ArrowFunctionExpression(_) | Argument::FunctionExpression(_)
        )
    };
    let is_title = |a: &Argument| matches!(a, Argument::StringLiteral(_) | Argument::TemplateLiteral(_));
    matches!(call.callee, Expression::Identifier(_)) && call.arguments.len() > 1
        || call.arguments.iter().skip(1).any(is_function)
        || call.arguments.first().is_some_and(is_title)
            && matches!(
                call.arguments.get(1),
                Some(Argument::CallExpression(_) | Argument::Identifier(_))
            )
}

/// Finds out if a check looks at the calls of a mock.
struct MockCalls(bool);

impl<'a> Visit<'a> for MockCalls {
    fn visit_static_member_expression(&mut self, member: &StaticMemberExpression<'a>) {
        let name = member.property.name.as_str();
        self.0 |= matches!(
            name,
            "mock" | "callCount" | "notCalled" | "getCall" | "getCalls" | "firstCall" | "lastCall"
        ) || name.starts_with("called")
            || name.starts_with("lastCalled")
            || name.starts_with("nthCalled")
            || name.starts_with("to")
                && ["Called", "Returned", "HaveResolved"]
                    .iter()
                    .any(|part| name.contains(part));
        walk::walk_static_member_expression(self, member);
    }
}

/// Names in a call chain, last part first: `expect(a).not.toBe` gives `toBe, not, expect`.
fn chain<'b>(expression: &'b Expression, names: &mut Vec<&'b str>) {
    match expression {
        Expression::Identifier(id) => names.push(id.name.as_str()),
        Expression::StaticMemberExpression(member) => {
            names.push(member.property.name.as_str());
            chain(&member.object, names);
        }
        Expression::ComputedMemberExpression(member) => {
            names.push("[]");
            chain(&member.object, names);
        }
        Expression::ChainExpression(optional) => match &optional.expression {
            ChainElement::CallExpression(call) => chain(&call.callee, names),
            ChainElement::StaticMemberExpression(member) => {
                names.push(member.property.name.as_str());
                chain(&member.object, names);
            }
            _ => names.push("?"),
        },
        Expression::CallExpression(call) => chain(&call.callee, names),
        Expression::TaggedTemplateExpression(tagged) => chain(&tagged.tag, names),
        // The root is not a name, for example `(await load()).run()`.
        _ => names.push("?"),
    }
}
