use std::{
    collections::HashMap,
    ffi::OsString,
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    str::Split,
    sync::OnceLock,
    thread,
};

use rayon::prelude::*;

pub struct FileChange {
    /// The folder of the submodule that contains the file, or empty.
    pub module: String,
    /// The path is a submodule and not a file.
    is_module: bool,
    pub status: u8,
    pub old_path: String,
    pub path: String,
    pub old_oid: String,
    pub oid: String,
}

pub struct Commit {
    pub hash: String,
    pub subject: String,
    pub files: Vec<FileChange>,
}

/// A Git command that can also read the commits of all checked-out submodules.
fn git() -> Command {
    static MODULES: OnceLock<OsString> = OnceLock::new();
    let modules = MODULES.get_or_init(|| {
        let mut found = vec![];
        if let Ok(out) = Command::new("git")
            .args(["rev-parse", "--git-path", "modules"])
            .output()
        {
            find_objects(Path::new(String::from_utf8_lossy(&out.stdout).trim()), &mut found);
        }
        std::env::join_paths(found).unwrap_or_default()
    });
    let mut command = Command::new("git");
    command.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", modules);
    command
}

fn find_objects(folder: &Path, found: &mut Vec<PathBuf>) {
    let objects = folder.join("objects");
    if objects.is_dir() {
        found.extend(fs::canonicalize(objects));
        return find_objects(&folder.join("modules"), found);
    }
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        find_objects(&entry.path(), found);
    }
}

pub fn run(args: &[&str]) -> Result<String, String> {
    let out = git().args(args).output().map_err(|e| format!("cannot run git: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The files and links (symlinks) of a commit: path and blob id. Also the folders of its submodules.
#[derive(Default)]
pub struct Files {
    pub blobs: HashMap<String, String>,
    pub links: HashMap<String, String>,
    pub modules: Vec<String>,
}

/// Every regular file in `rev`, also in the submodules that are checked out.
pub fn tree(rev: &str) -> Result<Files, String> {
    let mut files = Files::default();
    let out = run(&["ls-tree", "-r", "-z", "--full-tree", rev])?;
    for (meta, path) in out.split('\0').filter_map(|entry| entry.split_once('\t')) {
        let oid = meta.rsplit(' ').next().unwrap_or_default();
        if meta.starts_with("100") {
            files.blobs.insert(path.into(), oid.into());
        } else if meta.starts_with("120000") {
            files.links.insert(path.into(), oid.into());
        } else if meta.starts_with("160000")
            && let Ok(module) = tree(oid)
        {
            let inside = |(p, oid)| (format!("{path}/{p}"), oid);
            files.blobs.extend(module.blobs.into_iter().map(inside));
            files.links.extend(module.links.into_iter().map(inside));
            files.modules.push(format!("{path}/"));
        }
    }
    Ok(files)
}

/// Commits that landed on `rev`, newest first. A merge counts as one change, like a squash merge.
pub fn log(rev: &str) -> Result<Vec<Commit>, String> {
    let out = run(&[
        "log",
        rev,
        "--first-parent",
        "-m",
        "-M",
        "--raw",
        "-z",
        "--no-abbrev",
        "--no-show-signature",
        "--format=%x01%H %s",
    ])?;
    let mut commits: Vec<Commit> = vec![];
    let mut tokens = out.split('\0');
    while let Some(token) = tokens.next() {
        let token = token.trim_start_matches('\n');
        if let Some((hash, subject)) = token.strip_prefix('\x01').and_then(|t| t.split_once(' ')) {
            commits.push(Commit {
                hash: hash.into(),
                subject: subject.into(),
                files: vec![],
            });
        } else if let (Some(raw), Some(commit)) = (token.strip_prefix(':'), commits.last_mut()) {
            commit.files.push(file_change(raw, &mut tokens));
        }
    }
    commits.par_iter_mut().for_each(|commit| {
        let inside: Vec<_> = commit.files.iter().flat_map(module_changes).collect();
        commit.files.extend(inside);
    });
    Ok(commits)
}

/// Reads one change in the format of `--raw -z`.
fn file_change(raw: &str, tokens: &mut Split<char>) -> FileChange {
    let meta: Vec<&str> = raw.split(' ').collect();
    let status = meta[4].as_bytes()[0];
    let old_path = tokens.next().unwrap_or_default().to_string();
    let path = if status == b'R' {
        tokens.next().unwrap_or_default().into()
    } else {
        old_path.clone()
    };
    FileChange {
        module: String::new(),
        is_module: meta[0] == "160000" && meta[1] == "160000",
        status,
        old_path,
        path,
        old_oid: meta[2].into(),
        oid: meta[3].into(),
    }
}

/// If a change moves a submodule to another commit: the files that differ between the two commits.
fn module_changes(change: &FileChange) -> Vec<FileChange> {
    if !change.is_module {
        return vec![];
    }
    let range = [change.old_oid.as_str(), change.oid.as_str()];
    let args = ["diff-tree", "-r", "-M", "--raw", "-z", "--no-abbrev"];
    // An error means that the submodule is not checked out.
    let out = run(&[&args[..], &range].concat()).unwrap_or_default();
    let mut tokens = out.split('\0');
    let mut files = vec![];
    while let Some(raw) = tokens.next().and_then(|t| t.strip_prefix(':')) {
        let mut inside = file_change(raw, &mut tokens);
        inside.old_path = format!("{}/{}", change.path, inside.old_path);
        inside.path = format!("{}/{}", change.path, inside.path);
        inside.module = format!("{}/", change.path);
        files.extend(module_changes(&inside));
        files.push(inside);
    }
    files
}

/// Contents of many blobs, read by several `git cat-file` processes at once.
pub fn blobs(mut oids: Vec<&str>) -> Result<HashMap<String, String>, String> {
    oids.sort_unstable();
    oids.dedup();
    let size = oids.len().div_ceil(rayon::current_num_threads()).max(200);
    let parts: Result<Vec<_>, String> = oids
        .par_chunks(size)
        .map(|part| cat_file(part).map_err(|e| format!("git cat-file: {e}")))
        .collect();
    Ok(parts?.into_iter().flatten().collect())
}

fn cat_file(oids: &[&str]) -> std::io::Result<Vec<(String, String)>> {
    let mut child = git()
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    thread::scope(|scope| {
        scope.spawn(move || stdin.write_all((oids.join("\n") + "\n").as_bytes()));
        let mut found = vec![];
        for oid in oids {
            let mut header = String::new();
            stdout.read_line(&mut header)?;
            // A partial clone can miss blobs: "<oid> missing".
            let Some(size) = header.trim_end().rsplit(' ').next().and_then(|s| s.parse().ok()) else {
                continue;
            };
            let mut content = vec![0; size];
            stdout.read_exact(&mut content)?;
            stdout.read_exact(&mut [0])?;
            found.push((oid.to_string(), String::from_utf8_lossy(&content).into_owned()));
        }
        child.wait()?;
        Ok(found)
    })
}
