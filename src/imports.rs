use std::{
    cmp::Reverse,
    collections::{BTreeSet, HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_resolver::{
    FileMetadata, FileSystem, PathUtil, ResolveError, ResolveOptions, ResolverGeneric, TsconfigDiscovery,
    TsconfigOptions, TsconfigReferences,
};
use oxc_syntax::module_record::{ExportExportName, ExportImportName, ImportImportName};

use crate::syntax::{is_component, parse};

const ROOT: &str = "/repo";
const MODULE_MOCKS: [&str; 5] = ["mock", "doMock", "module", "mockModule", "unstable_mockModule"];
const EXTENSIONS: [&str; 10] = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "vue", "svelte"];

/// The committed files, shown to the resolver as if every workspace package was installed and built:
/// `node_modules/<package>` leads to its folder, and a missing `dist/x.js` leads to `src/x.ts`.
#[derive(Clone)]
pub struct Tree(Arc<TreeData>);

struct TreeData {
    files: HashMap<String, String>,
    folders: HashSet<String>,
    packages: HashMap<String, String>,
    /// Names of all dependencies in the `package.json` files.
    dependencies: HashSet<String>,
    /// From the path of a link (symlink) to the path that it leads to.
    links: HashMap<String, String>,
}

impl Tree {
    pub fn new(files: HashMap<String, String>, links: HashMap<String, String>) -> Self {
        let links: HashMap<String, String> = links
            .into_iter()
            .filter_map(|(path, target)| {
                let target = inside_root(Path::new(&path).parent()?, &target)?;
                Some((path, target))
            })
            .collect();
        let folders = files
            .keys()
            .chain(links.keys())
            .flat_map(|f| f.match_indices('/').map(|(i, _)| f[..i].to_string()))
            .collect();
        let mut packages: Vec<(String, String)> = vec![];
        let mut local = vec![];
        let mut dependencies = HashSet::new();
        for (path, text) in &files {
            let Some(folder) = path.strip_suffix("package.json") else {
                continue;
            };
            let Ok(json) = serde_json::from_str::<serde_json::Value>(text) else {
                continue;
            };
            if let Some(name) = json["name"].as_str() {
                packages.push((name.to_string(), folder.to_string()));
            }
            // A dependency such as `"shared": "file:../shared"` can have another name than the package.
            let kinds = ["dependencies", "devDependencies"].map(|kind| json[kind].as_object());
            for (name, version) in kinds.into_iter().flatten().flatten() {
                dependencies.insert(name.clone());
                let version = version.as_str().unwrap_or_default();
                if let Some(inside) = ["file:", "link:"].iter().find_map(|kind| version.strip_prefix(kind))
                    && let Some(target) = inside_root(Path::new(folder), inside)
                {
                    local.push((name.clone(), format!("{target}/")));
                }
            }
        }
        local.sort();
        // If packages have the same name, the last one wins: the one with the shortest path, but not the root.
        packages.sort_by_key(|(_, folder)| (!folder.is_empty(), Reverse((folder.len(), folder.clone()))));
        let packages = local.into_iter().chain(packages).collect();
        Self(Arc::new(TreeData {
            files,
            folders,
            packages,
            dependencies,
            links,
        }))
    }

    fn real(&self, path: &Path) -> Option<String> {
        let path = path.strip_prefix(ROOT).ok()?.to_str()?.replace('\\', "/");
        let path = match path.rsplit_once("node_modules") {
            // The folder itself, or the folder of a scope.
            Some((_, inside)) if inside.trim_matches('/').is_empty() => String::new(),
            Some((_, inside)) if inside.starts_with("/@") && inside.matches('/').count() == 1 => String::new(),
            Some((_, inside)) => {
                let inside = &inside[1..];
                let split = inside
                    .match_indices('/')
                    .nth(inside.starts_with('@') as usize)
                    .map(|(i, _)| i);
                let (name, rest) = inside.split_at(split.unwrap_or(inside.len()));
                format!("{}{}", self.0.packages.get(name)?, rest.trim_start_matches('/'))
            }
            None => path,
        };
        let mut path = path.trim_end_matches('/').to_string();
        // A link can lead to another link, but not in a circle.
        for _ in 0..8 {
            let ends = path.match_indices('/').map(|(i, _)| i).chain([path.len()]);
            let Some((target, end)) = ends.into_iter().find_map(|i| Some((self.0.links.get(&path[..i])?, i))) else {
                break;
            };
            path = format!("{target}{}", &path[end..]);
        }
        let path = path.as_str();
        if path.is_empty() || self.0.files.contains_key(path) || self.0.folders.contains(path) {
            return Some(path.to_string());
        }
        let (before, built) = ["dist", "build", "lib"].iter().find_map(|out| {
            let (before, built) = path.split_once(&format!("{out}/"))?;
            (before.is_empty() || before.ends_with('/')).then_some((before, built))
        })?;
        let stem = EXTENSIONS.iter().find_map(|e| built.strip_suffix(&format!(".{e}")))?;
        let stem = stem.strip_suffix(".d").unwrap_or(stem);
        let stem = ["esm/", "cjs/", "modern/", "legacy/"]
            .iter()
            .find_map(|f| stem.strip_prefix(f))
            .unwrap_or(stem);
        ["src/", ""]
            .iter()
            .flat_map(|folder| {
                [
                    format!("{before}{folder}{stem}"),
                    format!("{before}{folder}{stem}/index"),
                ]
            })
            .flat_map(|stem| EXTENSIONS.iter().map(move |e| format!("{stem}.{e}")))
            .find(|p| self.0.files.contains_key(p))
    }
}

/// The path in the repository for a path relative to a folder. `None` if it leads out of the repository.
fn inside_root(folder: &Path, relative: &str) -> Option<String> {
    let path = Path::new(ROOT).join(folder).join(relative).normalize();
    Some(path.strip_prefix(ROOT).ok()?.to_str()?.to_string())
}

impl FileSystem for Tree {
    fn new() -> Self {
        Self::new(HashMap::new(), HashMap::new())
    }
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.read_to_string(path).map(String::into_bytes)
    }
    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        self.real(path)
            .and_then(|p| self.0.files.get(&p).cloned())
            .ok_or(io::ErrorKind::NotFound.into())
    }
    fn metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        let is_file = self
            .0
            .files
            .contains_key(&self.real(path).ok_or(io::ErrorKind::NotFound)?);
        Ok(FileMetadata::new(is_file, !is_file, false))
    }
    fn symlink_metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        self.metadata(path)
    }
    fn read_link(&self, _: &Path) -> Result<PathBuf, ResolveError> {
        Err(io::Error::from(io::ErrorKind::InvalidInput).into())
    }
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        self.real(path)
            .map(|p| Path::new(ROOT).join(p))
            .ok_or(io::ErrorKind::NotFound.into())
    }
}

pub struct Imports {
    tree: Tree,
    resolver: ResolverGeneric<Tree>,
    /// Resolvers for files such as `tsconfig.test.json`, with their folder. They can have more path aliases.
    others: Vec<(String, ResolverGeneric<Tree>)>,
    /// Aliases from the config files of build tools: folder of the config, alias, path.
    aliases: Vec<(String, String, String)>,
}

impl Imports {
    pub fn new(tree: Tree) -> Self {
        let extension = |js: &str, ts: &[&str]| (js.into(), ts.iter().map(|e| e.to_string()).collect());
        let options = ResolveOptions {
            tsconfig: Some(TsconfigDiscovery::Auto),
            extensions: EXTENSIONS.iter().map(|e| format!(".{e}")).collect(),
            extension_alias: vec![
                extension(".js", &[".ts", ".tsx", ".js"]),
                extension(".jsx", &[".tsx", ".jsx"]),
                extension(".mjs", &[".mts", ".mjs"]),
                extension(".cjs", &[".cts", ".cjs"]),
            ],
            condition_names: [
                "source",
                "import",
                "module",
                "module-sync",
                "node",
                "default",
                "require",
                "types",
            ]
            .map(String::from)
            .into(),
            main_fields: ["source", "module", "main", "types"].map(String::from).into(),
            ..ResolveOptions::default()
        };
        let resolver = ResolverGeneric::new_with_file_system(tree.clone(), options.clone());
        let mut configs: Vec<(&str, &String)> = tree
            .0
            .files
            .iter()
            .filter(|(_, text)| text.contains("\"paths\""))
            .filter_map(|(path, _)| Some((&path[..path.rfind("tsconfig.")?], path)))
            .filter(|(folder, path)| path.ends_with(".json") && *path != &format!("{folder}tsconfig.json"))
            .collect();
        configs.sort_by_key(|(folder, path)| (Reverse(folder.len()), *path));
        let others = configs
            .into_iter()
            .map(|(folder, path)| {
                let tsconfig = Some(TsconfigDiscovery::Manual(TsconfigOptions {
                    config_file: Path::new(ROOT).join(path),
                    references: TsconfigReferences::Disabled,
                }));
                let options = ResolveOptions {
                    tsconfig,
                    ..options.clone()
                };
                (folder.to_string(), resolver.clone_with_options(options))
            })
            .collect();
        let mut aliases = vec![];
        for (path, text) in &tree.0.files {
            let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
            if name.starts_with("docusaurus.config.") {
                aliases.push((folder.to_string(), "@site".to_string(), folder.to_string()));
            } else if name.contains("vite") && name.contains(".config.") {
                let allocator = Allocator::default();
                let Some(parsed) = parse(&allocator, text, path) else {
                    continue;
                };
                let mut found = Aliases::default();
                found.visit_program(&parsed.program);
                aliases.extend(found.0.into_iter().filter_map(|(alias, target)| {
                    let target = inside_root(Path::new(folder), &target)?;
                    Some((folder.to_string(), alias, target))
                }));
            }
        }
        // One build can replace an installed package, but other code still gets the package.
        aliases.retain(|(_, alias, _)| !tree.0.dependencies.contains(alias));
        // The nearest config and the longest alias come first.
        aliases.sort_by_key(|(folder, alias, target)| Reverse((folder.len(), alias.len(), target.clone())));
        Self {
            resolver,
            others,
            aliases,
            tree,
        }
    }

    /// The source files that a test checks: the one with the same name, or else everything it imports.
    pub fn sources(&self, test: &str) -> Vec<String> {
        let mut found = BTreeSet::new();
        let requests = self.requests(test);
        let mocked: HashSet<_> = requests.mocked.iter().filter_map(|s| self.resolve(test, s)).collect();
        for (specifier, name) in &requests.imports {
            if let Some(file) = self.resolve(test, specifier).filter(|f| !mocked.contains(f)) {
                self.follow(&file, name, &mut found, &mut HashSet::new());
            }
        }
        found.retain(|f| f != test && !mocked.contains(f) && !is_support_file(f));
        let named = plain(test.rsplit('/').next().unwrap_or(test));
        let longest = |f: &String| {
            let (folder, file) = f.rsplit_once('/').unwrap_or(("", f));
            let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
            let stem = if stem == "index" {
                folder.rsplit('/').next().unwrap_or(folder)
            } else {
                stem
            };
            let stem = plain(stem);
            if named.starts_with(&format!("{stem}.")) {
                stem.len()
            } else {
                0
            }
        };
        let best = found.iter().map(longest).max().unwrap_or(0);
        if best > 0 {
            found.retain(|f| longest(f) == best);
        }
        found.into_iter().collect()
    }

    fn resolve(&self, from: &str, specifier: &str) -> Option<String> {
        let file = Path::new(ROOT).join(from);
        // SvelteKit has a built-in alias for the `src/lib` folder of the app.
        if let Some(inside) = specifier.strip_prefix("$lib") {
            let (app, _) = from.rsplit_once("src/")?;
            return self.resolve(from, &format!("{ROOT}/{app}src/lib{inside}"));
        }
        let found = self.resolver.resolve_file(&file, specifier).ok().or_else(|| {
            self.others
                .iter()
                .filter(|(folder, _)| from.starts_with(folder) && !specifier.starts_with(['.', '/']))
                .find_map(|(_, other)| other.resolve_file(&file, specifier).ok())
        });
        let found = found.or_else(|| {
            let mut aliases = self
                .aliases
                .iter()
                // A name such as `@shop/app` is the same everywhere, but `@` is different in each folder.
                .filter(|(folder, alias, _)| {
                    Path::new(from).starts_with(folder) || alias.starts_with('@') && alias.contains('/')
                });
            aliases.find_map(|(_, alias, target)| {
                let inside = specifier.strip_prefix(alias.as_str())?;
                let path = format!("{ROOT}/{target}{inside}");
                let is_match = inside.is_empty() || inside.starts_with('/');
                is_match.then(|| self.resolver.resolve_file(&file, &path).ok())?
            })
        })?;
        let path = self.tree.real(found.path())?;
        EXTENSIONS
            .iter()
            .any(|e| path.ends_with(&format!(".{e}")))
            .then_some(path)
    }

    /// Follows re-exports, so that a barrel file is not mistaken for the code under test.
    fn follow(&self, file: &str, name: &str, found: &mut BTreeSet<String>, seen: &mut HashSet<String>) -> bool {
        if !seen.insert(file.to_string()) {
            return false;
        }
        let exports = self.requests(file);
        if name == "*" || exports.local.iter().any(|n| n == name) || exports.is_script || is_component(file) {
            found.insert(file.to_string());
            return true;
        }
        let mut next = exports
            .reexports
            .iter()
            .filter(|(_, _, exported)| exported == name || exported == "*");
        next.any(|(specifier, original, exported)| {
            let original = if exported == "*" { name } else { original };
            self.resolve(file, specifier)
                .is_some_and(|f| self.follow(&f, original, found, seen))
        })
    }

    fn requests(&self, path: &str) -> Requests {
        let Some(source) = self.tree.0.files.get(path) else {
            return Requests::default();
        };
        let allocator = Allocator::default();
        let Some(parsed) = parse(&allocator, source, path) else {
            return Requests::default();
        };
        let mut out = Requests::default();
        if let Some(record) = &parsed.module_record {
            for entry in record.import_entries.iter().filter(|e| !e.is_type) {
                let name = match &entry.import_name {
                    ImportImportName::Name(name) => name.name.to_string(),
                    ImportImportName::Default(_) => "default".into(),
                    _ => "*".into(),
                };
                out.imports.push((entry.module_request.name.to_string(), name));
            }
            for entry in &record.local_export_entries {
                out.local.push(export_name(&entry.export_name));
            }
            for entry in record.indirect_export_entries.iter().chain(&record.star_export_entries) {
                let Some(request) = &entry.module_request else { continue };
                let (original, exported) = match &entry.import_name {
                    ExportImportName::Name(name) => (name.name.to_string(), export_name(&entry.export_name)),
                    ExportImportName::AllButDefault => ("*".into(), "*".into()),
                    _ => ("*".into(), export_name(&entry.export_name)),
                };
                out.reexports.push((request.name.to_string(), original, exported));
            }
            out.is_script = !record.has_module_syntax;
        }
        let mut calls = Calls { out: &mut out };
        calls.visit_program(&parsed.program);
        out
    }
}

fn export_name(name: &ExportExportName) -> String {
    match name {
        ExportExportName::Name(name) => name.name.to_string(),
        _ => "default".into(),
    }
}

/// Lower-case letters, digits and dots, so that `foo-bar.test.ts` matches `FooBar.ts`.
fn plain(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric() || *c == '.')
        .flat_map(char::to_lowercase)
        .collect()
}

/// Helpers, fixtures and other tests. A change to these is not a change of the code under test.
fn is_support_file(path: &str) -> bool {
    is_test_name(path)
        || path.split('/').any(|part| {
            let part = part.trim_matches('_');
            ["test", "tests", "mocks", "fixtures", "testing", "e2e"].contains(&part)
                || ["test-", "mock-"].iter().any(|p| part.starts_with(p))
                || ["fixture", ".test-", "test-util", ".mock.", "testing.", "vitest", "jest"]
                    .iter()
                    .any(|p| part.contains(p))
        })
}

pub fn is_test_name(path: &str) -> bool {
    let Some((name, extension)) = path.rsplit_once('.') else {
        return false;
    };
    EXTENSIONS.contains(&extension)
        && (["test", "spec"]
            .iter()
            .any(|k| name.ends_with(&format!(".{k}")) || name.ends_with(&format!("-{k}")))
            || path.contains("__tests__/"))
}

pub fn is_code(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, e)| EXTENSIONS.contains(&e))
}

#[derive(Default)]
struct Requests {
    /// Specifier and imported name; `*` is the whole module.
    imports: Vec<(String, String)>,
    mocked: Vec<String>,
    local: Vec<String>,
    /// Specifier, original name, exported name.
    reexports: Vec<(String, String, String)>,
    is_script: bool,
}

struct Calls<'r> {
    out: &'r mut Requests,
}

impl<'a> Visit<'a> for Calls<'_> {
    fn visit_import_expression(&mut self, import: &ImportExpression<'a>) {
        if let Some(path) = constant(&import.source) {
            self.out.imports.push((path, "*".into()));
        }
    }
    fn visit_ts_external_module_reference(&mut self, require: &TSExternalModuleReference<'a>) {
        let path = require.expression.value.display().to_string();
        self.out.imports.push((path, "*".into()));
    }
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let first = call.arguments.first().and_then(Argument::as_expression);
        match &call.callee {
            Expression::Identifier(id) if id.name == "require" => {
                self.out
                    .imports
                    .extend(first.and_then(constant).map(|path| (path, "*".into())));
            }
            Expression::StaticMemberExpression(m) if MODULE_MOCKS.contains(&m.property.name.as_str()) => {
                // `vi.mock('./x')` or `vi.mock(import('./x'))`
                let path = match first {
                    Some(Expression::ImportExpression(import)) => constant(&import.source),
                    other => other.and_then(constant),
                };
                self.out.mocked.extend(path);
                // The import above is not a use of the module, but the mock can contain other imports.
                call.arguments.iter().skip(1).for_each(|a| self.visit_argument(a));
                return;
            }
            _ => {}
        }
        walk::walk_call_expression(self, call);
    }
}

/// Collects `alias: { '@': resolve(__dirname, 'src') }` as alias and relative path, without running the config.
#[derive(Default)]
struct Aliases(Vec<(String, String)>);

impl<'a> Visit<'a> for Aliases {
    fn visit_object_property(&mut self, property: &ObjectProperty<'a>) {
        if property.key.is_specific_static_name("alias")
            && let Expression::ObjectExpression(aliases) = &property.value
        {
            for entry in aliases.properties.iter().filter_map(ObjectPropertyKind::as_property) {
                if let (Some(alias), Some(path)) = (entry.key.static_name(), folder_path(&entry.value)) {
                    self.0.push((alias.display().to_string(), path));
                }
            }
        }
        walk::walk_object_property(self, property);
    }
}

/// The path, relative to the folder of the file, of `'/src'`, `resolve(__dirname, 'src')` or
/// `fileURLToPath(new URL('./src', import.meta.url))`. `None` for all other code.
fn folder_path(value: &Expression) -> Option<String> {
    if let Some(path) = constant(value) {
        return path
            .starts_with(['.', '/'])
            .then(|| path.trim_start_matches('/').to_string());
    }
    match value {
        Expression::NewExpression(url) if url.callee.is_specific_id("URL") => {
            constant(url.arguments.first()?.as_expression()?)
        }
        Expression::CallExpression(call) => {
            let mut parts = call.arguments.iter().map(Argument::as_expression);
            match parts.next()?? {
                url @ Expression::NewExpression(_) => folder_path(url),
                Expression::Identifier(name) if name.name == "__dirname" => join(parts),
                Expression::StaticMemberExpression(member)
                    if member.property.name == "dirname" && matches!(member.object, Expression::ImportMeta(_)) =>
                {
                    join(parts)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn join<'b, 'a: 'b>(parts: impl Iterator<Item = Option<&'b Expression<'a>>>) -> Option<String> {
    let parts: Option<Vec<_>> = parts.map(|part| constant(part?)).collect();
    Some(parts?.join("/"))
}

/// The value of a string without variables.
fn constant(expression: &Expression) -> Option<String> {
    match expression {
        Expression::StringLiteral(s) => Some(s.value.display().to_string()),
        Expression::TemplateLiteral(t) => t.single_quasi().map(|s| s.display().to_string()),
        _ => None,
    }
}
