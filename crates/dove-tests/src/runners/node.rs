//! Node test runners: vitest, jest and node's built-in `node --test`, one
//! project per `package.json` and runner. vitest and jest run through node
//! with the package's own copy (the `bin` script of `node_modules/vitest` or
//! `node_modules/jest`, looked up through parent folders for workspaces).
//!
//! A test's id is its file (relative to the package, `/`-separated), then
//! `\u{1f}`, then its title path (`describe` titles and the test's) joined
//! with " › ", which is also its name. Its package is the file's folder
//! (`src`, `test/unit`; the package name for files at the package root) and
//! its module the file name.
//!
//! Discovery: `vitest list --json` (falling back to reading the test files);
//! `jest --listTests` and then reading each file; for `node --test`, which
//! has no list mode, reading the files node's default patterns pick. Reading
//! a file finds the `describe` / `it` / `test` calls (and node's `t.test`
//! subtests) with literal titles.
//!
//! Runs: vitest with its verbose reporter (results live) and its JSON report
//! (failures), jest likewise (`--verbose`, `--json`), `node --test` with the
//! TAP reporter, one file per step (node's TAP doesn't name the file of a
//! passing test).

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};

use dove_build::{Diagnostic, Severity};
use regex::Regex;
use serde::Deserialize;

use crate::{
    Command, DebugTarget, Discovery, Failure, Kind, Location, OutputParser, Outcome, Project, RunPlan, Selection,
    TestCase, TestEvent, TestResult, TestRunner,
    formats::{
        junit::{assertion_values, relative_path, report_path},
        tap::{self, TapParser, TapResult},
    },
    resolve,
};

pub struct NodeRunner;

/// Between a test's file and its title path in its id.
const SEPARATOR: char = '\u{1f}';
/// Between the titles of a test's path in its name.
const TITLES: &str = " › ";
/// Name patterns longer than this are left out (the run is filtered to the
/// selection instead), below Windows' 32K command line limit.
const PATTERN_LIMIT: usize = 16_000;
/// Folders never searched for test files.
const SKIPPED_DIRS: &[&str] = &["node_modules", "dist", "build", "coverage", "out"];
/// Test frameworks whose packages aren't `node --test` projects.
const FRAMEWORKS: &[&str] = &[
    "vitest",
    "jest",
    "mocha",
    "ava",
    "jasmine",
    "tap",
    "uvu",
    "karma",
    "@playwright/test",
    "cypress",
    "react-scripts",
];

impl TestRunner for NodeRunner {
    fn kinds(&self) -> &'static [Kind] {
        &[Kind::Vitest, Kind::Jest, Kind::NodeTest]
    }

    fn detect(&self, dirs: &[PathBuf]) -> Vec<Project> {
        let Some(node) = dove_os::paths::find_program("node") else { return Vec::new() };
        let mut projects = Vec::new();
        for dir in dirs {
            let Some(manifest) = Manifest::read(dir) else { continue };
            let name = manifest.name.clone().unwrap_or_else(|| {
                dir.file_name().map_or_else(String::new, |name| name.to_string_lossy().into_owned())
            });
            let project = |kind: Kind, base_args: Vec<String>| Project {
                kind,
                root: dir.clone(),
                name: name.clone(),
                label: kind.label(),
                program: node.clone(),
                base_args,
                custom: None,
            };
            for (kind, package) in [(Kind::Vitest, "vitest"), (Kind::Jest, "jest")] {
                if manifest.uses(package)
                    && let Some(entry) = bin_entry(dir, package)
                {
                    projects.push(project(kind, vec![entry.to_string_lossy().into_owned()]));
                }
            }
            let framework = FRAMEWORKS.iter().any(|framework| manifest.uses(framework));
            if manifest.test_script.contains("node --test") || (!framework && has_node_tests(dir)) {
                projects.push(project(Kind::NodeTest, Vec::new()));
            }
        }
        projects
    }

    fn discover(&self, project: &Project) -> Result<Discovery, String> {
        let cases = match project.kind {
            Kind::Vitest => {
                let output = crate::output(&node(project).args(["list", "--json"]))?;
                match parse_vitest_list(&output.stdout, &project.root, &project.name) {
                    Some(cases) => cases,
                    None => {
                        let files = test_files(&project.root, is_vitest_file);
                        if files.is_empty() && !output.success {
                            return Err(format!("vitest could not list the tests:\n{}", tail(&output.stderr, 20)));
                        }
                        scan_files(project, &files)
                    }
                }
            }
            Kind::Jest => {
                let output = crate::output(&node(project).arg("--listTests"))?;
                let files: Vec<String> = output
                    .stdout
                    .lines()
                    .map(str::trim)
                    .filter(|line| Path::new(line).is_absolute())
                    .filter_map(|line| relative_path(&project.root, line))
                    .collect();
                if files.is_empty() && !output.success {
                    return Err(format!("jest could not list the tests:\n{}", tail(&output.stderr, 20)));
                }
                scan_files(project, &files)
            }
            _ => scan_files(project, &test_files(&project.root, is_node_test)),
        };
        Ok(Discovery { cases, ..Discovery::default() })
    }

    fn plan(&self, project: &Project, selection: Selection<'_>) -> Result<RunPlan, String> {
        let selected = match selection {
            Selection::All => None,
            Selection::Cases(cases) => Some(cases),
        };
        match project.kind {
            Kind::Vitest => {
                let report = report_path("vitest", "json");
                let mut command = node(project)
                    .args(["run", "--reporter=verbose", "--reporter=json"])
                    .arg(format!("--outputFile={}", report.display()));
                if let Some(cases) = selected {
                    command = command.args(files_of(cases));
                    if let Some(pattern) = name_pattern(cases, "(?: > | )") {
                        command = command.arg("-t").arg(pattern);
                    }
                }
                Ok(json_plan(project, Live::Vitest(VitestLive::default()), report, selected, command))
            }
            Kind::Jest => {
                let report = report_path("jest", "json");
                let mut command = node(project)
                    .args(["--ci", "--json", "--verbose", "--testLocationInResults"])
                    .arg(format!("--outputFile={}", report.display()));
                if let Some(cases) = selected {
                    command = command.arg("--runTestsByPath").args(files_of(cases));
                    if let Some(pattern) = name_pattern(cases, " ") {
                        command = command.arg("--testNamePattern").arg(pattern);
                    }
                }
                Ok(json_plan(project, Live::Jest(JestLive::default()), report, selected, command))
            }
            _ => {
                let files = match selected {
                    Some(cases) => files_of(cases),
                    None => test_files(&project.root, is_node_test),
                };
                if files.is_empty() && selected.is_none() {
                    return Err(format!("no test files in {}", project.root.display()));
                }
                let steps = files
                    .iter()
                    .map(|file| {
                        let mut command = node(project).args(["--test", "--test-reporter=tap"]);
                        if let Some(cases) = selected {
                            let names: Vec<&str> = cases
                                .iter()
                                .filter_map(|case| split_id(&case.id))
                                .filter(|(case_file, _)| case_file == file)
                                .map(|(_, name)| name)
                                .collect();
                            if let Some(pattern) = node_pattern(&project.root, file, &names) {
                                command = command.arg(format!("--test-name-pattern={pattern}"));
                            }
                        }
                        command.arg(file.as_str())
                    })
                    .collect();
                Ok(RunPlan {
                    steps,
                    parser: Box::new(NodeParser {
                        root: project.root.clone(),
                        package: project.name.clone(),
                        files,
                        tap: None,
                        results: Reported::new(selected),
                    }),
                })
            }
        }
    }

    fn debug(&self, project: &Project, case: &TestCase) -> Result<Command, String> {
        let Some((file, name)) = split_id(&case.id) else {
            return Err(format!("{} is not a test of {}", case.id, project.name));
        };
        let one = std::slice::from_ref(case);
        Ok(match project.kind {
            Kind::Vitest => {
                let pattern = name_pattern(one, "(?: > | )").unwrap_or_default();
                node(project).args(["run", "--inspect-brk", "--no-file-parallelism", file, "-t", pattern.as_str()])
            }
            Kind::Jest => {
                let pattern = name_pattern(one, " ").unwrap_or_default();
                Command::new(&project.program, &project.root)
                    .arg("--inspect-brk")
                    .args(&project.base_args)
                    .args(["--runInBand", "--runTestsByPath", file, "--testNamePattern", pattern.as_str()])
            }
            _ => {
                let pattern = node_pattern(&project.root, file, &[name]).unwrap_or_default();
                Command::new(&project.program, &project.root)
                    .args(["--inspect-brk", "--test"])
                    .arg(format!("--test-name-pattern={pattern}"))
                    .arg(file)
            }
        })
    }

    /// vitest and jest: their entry script with the debug command's
    /// arguments (one worker, so breakpoints bind in-process). `node --test`:
    /// the test file itself (node runs a `node:test` file's tests when it is
    /// the main script), filtered by a `--test-name-pattern` node option.
    fn debug_target(&self, project: &Project, case: &TestCase) -> Result<DebugTarget, String> {
        let Some((file, name)) = split_id(&case.id) else {
            return Err(format!("{} is not a test of {}", case.id, project.name));
        };
        let one = std::slice::from_ref(case);
        let entry = || {
            project
                .base_args
                .first()
                .map(PathBuf::from)
                .ok_or_else(|| format!("no {} script found for {}", project.kind.label(), project.name))
        };
        let strings = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let (program, runtime_args, args) = match project.kind {
            Kind::Vitest => {
                let pattern = name_pattern(one, "(?: > | )").unwrap_or_default();
                (entry()?, Vec::new(), strings(&["run", "--no-file-parallelism", file, "-t", &pattern]))
            }
            Kind::Jest => {
                let pattern = name_pattern(one, " ").unwrap_or_default();
                let args = ["--runInBand", "--runTestsByPath", file, "--testNamePattern", &pattern];
                (entry()?, Vec::new(), strings(&args))
            }
            _ => {
                let pattern = node_pattern(&project.root, file, &[name]).unwrap_or_default();
                (project.root.join(file), vec![format!("--test-name-pattern={pattern}")], Vec::new())
            }
        };
        Ok(DebugTarget::Node {
            program,
            runtime_args,
            args,
            cwd: project.root.clone(),
        })
    }
}

/// `node <runner entry>` (`node` alone for `node --test`) in the package.
fn node(project: &Project) -> Command {
    Command::new(&project.program, &project.root).args(&project.base_args)
}

fn tail(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|line| !line.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

/// What `package.json` says about testing.
struct Manifest {
    name: Option<String>,
    test_script: String,
    dependencies: Vec<String>,
}

impl Manifest {
    fn read(dir: &Path) -> Option<Manifest> {
        let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
        let json: serde_json::Value = serde_json::from_str(&text).ok()?;
        let dependencies = ["dependencies", "devDependencies"]
            .iter()
            .filter_map(|key| json.get(key)?.as_object())
            .flat_map(|map| map.keys().cloned())
            .collect();
        Some(Manifest {
            name: json.get("name").and_then(|name| name.as_str()).map(str::to_owned),
            test_script: json
                .pointer("/scripts/test")
                .and_then(|script| script.as_str())
                .unwrap_or("")
                .to_owned(),
            dependencies,
        })
    }

    /// Whether it depends on `package` or its test script runs it.
    fn uses(&self, package: &str) -> bool {
        self.dependencies.iter().any(|name| name == package)
            || self
                .test_script
                .split(|c: char| c.is_whitespace() || matches!(c, '&' | '|' | ';' | '(' | ')' | '"' | '\''))
                .any(|word| word == package)
    }
}

/// The script `package`'s `bin` names, in the `node_modules` of `dir` or of
/// a folder above it.
fn bin_entry(dir: &Path, package: &str) -> Option<PathBuf> {
    dir.ancestors().find_map(|folder| {
        let package_dir = folder.join("node_modules").join(package);
        let text = std::fs::read_to_string(package_dir.join("package.json")).ok()?;
        let json: serde_json::Value = serde_json::from_str(&text).ok()?;
        let bin = match json.get("bin")? {
            serde_json::Value::String(bin) => bin.as_str(),
            serde_json::Value::Object(bins) => bins.get(package).or_else(|| bins.values().next())?.as_str()?,
            _ => return None,
        };
        let entry = package_dir.join(bin.trim_start_matches("./"));
        entry.is_file().then_some(entry)
    })
}

/// Whether `dir` looks like it has tests for `node --test`: a `test`
/// folder, or test files at its root.
fn has_node_tests(dir: &Path) -> bool {
    dir.join("test").is_dir()
        || std::fs::read_dir(dir).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|entry| is_node_test(&entry.file_name().to_string_lossy()))
        })
}

const SCRIPT_EXTENSIONS: &[&str] = &["js", "mjs", "cjs", "ts", "mts", "cts"];

/// Whether node's default `--test` patterns pick `rel` (a `/`-separated
/// path): `*.test.*`, `*-test.*`, `*_test.*`, `test-*.*`, `test.*` and
/// anything in a `test` folder, for JavaScript and TypeScript files.
fn is_node_test(rel: &str) -> bool {
    let (folders, file) = rel.rsplit_once('/').unwrap_or(("", rel));
    let Some((stem, extension)) = file.rsplit_once('.') else { return false };
    SCRIPT_EXTENSIONS.contains(&extension)
        && (stem.ends_with(".test")
            || stem.ends_with("-test")
            || stem.ends_with("_test")
            || stem.starts_with("test-")
            || stem == "test"
            || folders.split('/').any(|folder| folder == "test"))
}

/// Whether vitest's default `include` picks `rel`: `*.test.*` and
/// `*.spec.*` JavaScript and TypeScript files.
fn is_vitest_file(rel: &str) -> bool {
    let file = rel.rsplit_once('/').map_or(rel, |(_, file)| file);
    let Some((stem, extension)) = file.rsplit_once('.') else { return false };
    (SCRIPT_EXTENSIONS.contains(&extension) || matches!(extension, "jsx" | "tsx"))
        && (stem.ends_with(".test") || stem.ends_with(".spec"))
}

/// The files under `root` that `wanted` picks, relative and `/`-separated,
/// sorted; dependency, output and hidden folders are skipped, and so is
/// what `.gitignore` leaves out (tests compiled into `dist-test/` would
/// list each test twice).
fn test_files(root: &Path, wanted: fn(&str) -> bool) -> Vec<String> {
    let walk = ignore::WalkBuilder::new(root)
        // Ten folders deep, as files at the bottom count too.
        .max_depth(Some(11))
        .hidden(false)
        .require_git(false)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            entry.depth() == 0 || !entry.file_type().is_some_and(|kind| kind.is_dir()) || !(name.starts_with('.') || SKIPPED_DIRS.contains(&name.as_ref()))
        })
        .build();
    let mut files: Vec<String> = walk
        .flatten()
        .filter(|entry| entry.file_type().is_some_and(|kind| !kind.is_dir()))
        .filter_map(|entry| {
            let rel = entry.path().strip_prefix(root).ok()?.to_string_lossy().replace('\\', "/");
            wanted(&rel).then_some(rel)
        })
        .collect();
    files.sort();
    files
}

/// The test of file `rel` named `name` (its titles joined with " › ").
fn case(rel: &str, name: String, package: &str, location: Option<Location>) -> TestCase {
    let (folder, module) = rel.rsplit_once('/').unwrap_or(("", rel));
    TestCase {
        id: format!("{rel}{SEPARATOR}{name}"),
        package: if folder.is_empty() { package.to_owned() } else { folder.to_owned() },
        module: module.to_owned(),
        name,
        location,
    }
}

/// An id's file and name.
fn split_id(id: &str) -> Option<(&str, &str)> {
    id.split_once(SEPARATOR)
}

/// The tests of `files` (relative to the project), read from their source.
fn scan_files(project: &Project, files: &[String]) -> Vec<TestCase> {
    let mut cases = Vec::new();
    for rel in files {
        let path = project.root.join(rel);
        let Ok(source) = std::fs::read_to_string(&path) else { continue };
        for test in scan(&source).into_iter().filter(|test| !test.suite) {
            let location = Location::new(&path, test.line, test.col);
            cases.push(case(rel, test.titles.join(TITLES), &project.name, Some(location)));
        }
    }
    cases
}

/// The unique files of `cases`, in order.
fn files_of(cases: &[TestCase]) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    for (file, _) in cases.iter().filter_map(|case| split_id(&case.id)) {
        if !files.iter().any(|known| known == file) {
            files.push(file.to_owned());
        }
    }
    files
}

/// A JavaScript regular expression matching exactly the full names of
/// `cases`, their titles joined by `joint` (a regex); `None` when there are
/// too many to put on a command line.
fn name_pattern(cases: &[TestCase], joint: &str) -> Option<String> {
    let names: Vec<String> = cases
        .iter()
        .filter_map(|case| split_id(&case.id))
        .map(|(_, name)| name.split(TITLES).map(js_escape).collect::<Vec<_>>().join(joint))
        .collect();
    let pattern = format!("^(?:{})$", names.join("|"));
    (pattern.len() <= PATTERN_LIMIT).then_some(pattern)
}

/// The `--test-name-pattern` that runs the tests named `names` in file
/// `rel`: node matches a test's titles joined with spaces, and a subtest
/// only runs when its parent test does, so parent tests (not suites) are
/// matched too.
fn node_pattern(root: &Path, rel: &str, names: &[&str]) -> Option<String> {
    let tests: HashSet<String> = std::fs::read_to_string(root.join(rel))
        .map(|source| {
            scan(&source)
                .into_iter()
                .filter(|test| !test.suite)
                .map(|test| test.titles.join(TITLES))
                .collect()
        })
        .unwrap_or_default();
    let mut alternatives: Vec<String> = Vec::new();
    let mut add = |titles: &[&str]| {
        let alternative = titles.iter().map(|title| js_escape(title)).collect::<Vec<_>>().join(" ");
        if !alternatives.contains(&alternative) {
            alternatives.push(alternative);
        }
    };
    for name in names {
        let titles: Vec<&str> = name.split(TITLES).collect();
        for end in 1..titles.len() {
            if tests.contains(&titles[..end].join(TITLES)) {
                add(&titles[..end]);
            }
        }
        add(&titles);
    }
    let pattern = format!("^(?:{})$", alternatives.join("|"));
    (pattern.len() <= PATTERN_LIMIT).then_some(pattern)
}

/// `text` with JavaScript regular expression syntax escaped.
fn js_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '^' | '$' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '/') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A `describe` / `it` / `test` call read from a test file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Scanned {
    /// The enclosing calls' titles and its own.
    titles: Vec<String>,
    line: u32,
    col: u32,
    /// A `describe` / `suite` (groups tests; not a test itself).
    suite: bool,
}

/// The test and suite calls in JavaScript or TypeScript `source` whose
/// title is a literal: `describe`, `suite`, `context`, `it`, `test`,
/// `specify` (with `.only`, `.skip`, `.todo`, … modifiers) and node's
/// subtests (`t.test`). `.each` tables are left to the run to report.
/// Comments, strings, template literals and regular expressions are
/// skipped so their contents don't count.
fn scan(source: &str) -> Vec<Scanned> {
    let bytes = source.as_bytes();
    let mut out = Vec::new();
    // The open calls: the nesting depth inside their parenthesis, title and kind.
    let mut open: Vec<(usize, String)> = Vec::new();
    let mut depth = 0usize;
    let mut line = 1u32;
    let mut line_start = 0usize;
    let mut previous = b'\n';
    let mut index = 0;
    let count_lines = |from: usize, to: usize, line: &mut u32, line_start: &mut usize| {
        for (offset, byte) in bytes[from..to].iter().enumerate() {
            if *byte == b'\n' {
                *line += 1;
                *line_start = from + offset + 1;
            }
        }
    };
    while index < bytes.len() {
        let byte = bytes[index];
        let next = bytes.get(index + 1).copied();
        let end = match byte {
            b'\n' => {
                line += 1;
                line_start = index + 1;
                index += 1;
                continue;
            }
            b' ' | b'\t' | b'\r' => {
                index += 1;
                continue;
            }
            b'/' if next == Some(b'/') => {
                index = memchr(bytes, index, b'\n');
                continue;
            }
            b'/' if next == Some(b'*') => {
                let end = find(bytes, index + 2, b"*/").map_or(bytes.len(), |at| at + 2);
                count_lines(index, end, &mut line, &mut line_start);
                index = end;
                continue;
            }
            b'\'' | b'"' => skip_string(bytes, index).1,
            b'`' => skip_template(bytes, index),
            b'/' if b"(,=:[!&|?{};+-*%<>~^\n".contains(&previous) => skip_regex(bytes, index),
            b'(' | b'[' | b'{' => {
                depth += 1;
                index + 1
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                while open.last().is_some_and(|(inside, _)| *inside > depth) {
                    open.pop();
                }
                index + 1
            }
            _ if byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$' => {
                let word_end = ident_end(bytes, index);
                if previous != b'.'
                    && let Some(call) = test_call(bytes, index, word_end)
                {
                    let mut titles: Vec<String> = open.iter().map(|(_, title)| title.clone()).collect();
                    titles.push(call.title.clone());
                    out.push(Scanned {
                        titles,
                        line,
                        col: (index - line_start) as u32 + 1,
                        suite: call.suite,
                    });
                    count_lines(index, call.paren, &mut line, &mut line_start);
                    depth += 1;
                    open.push((depth, call.title));
                    previous = b'(';
                    index = call.paren + 1;
                    continue;
                }
                previous = b'a';
                index = word_end;
                continue;
            }
            _ => index + 1,
        };
        count_lines(index, end, &mut line, &mut line_start);
        previous = match byte {
            b'\'' | b'"' | b'`' => b'"',
            b'/' => b'a',
            other => other,
        };
        index = end;
    }
    out
}

/// A test or suite call: its title, kind and where its `(` is.
struct Call {
    title: String,
    suite: bool,
    paren: usize,
}

/// The call starting with the identifier at `start..end`, when it is a test
/// or suite call with a literal title.
fn test_call(bytes: &[u8], start: usize, end: usize) -> Option<Call> {
    const MODIFIERS: &[&str] = &["only", "skip", "todo", "concurrent", "sequential", "shuffle", "fails", "failing"];
    let word = |from: usize, to: usize| std::str::from_utf8(&bytes[from..to]).unwrap_or("");
    let mut chain = vec![word(start, end)];
    let mut at = skip_space(bytes, end);
    while bytes.get(at) == Some(&b'.') {
        let from = skip_space(bytes, at + 1);
        let to = ident_end(bytes, from);
        if to == from {
            return None;
        }
        chain.push(word(from, to));
        at = skip_space(bytes, to);
    }
    if bytes.get(at) != Some(&b'(') {
        return None;
    }
    let modifiers_from = |skip: usize| chain[skip..].iter().all(|modifier| MODIFIERS.contains(modifier));
    let suite = match chain[0] {
        "t" | "ctx" | "context" | "s" if chain.get(1) == Some(&"test") && modifiers_from(2) => false,
        "describe" | "suite" | "context" if modifiers_from(1) => true,
        "it" | "test" | "specify" if modifiers_from(1) => false,
        _ => return None,
    };
    let quote_at = skip_space(bytes, at + 1);
    let title = match bytes.get(quote_at)? {
        b'\'' | b'"' => skip_string(bytes, quote_at).0?,
        b'`' => {
            let end = skip_template(bytes, quote_at);
            let raw = word(quote_at + 1, end.saturating_sub(1).max(quote_at + 1));
            if raw.contains("${") {
                return None;
            }
            raw.to_owned()
        }
        _ => return None,
    };
    Some(Call { title, suite, paren: at })
}

fn ident_end(bytes: &[u8], start: usize) -> usize {
    bytes[start..]
        .iter()
        .position(|byte| !(byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'$'))
        .map_or(bytes.len(), |offset| start + offset)
}

/// Past spaces, line breaks and comments.
fn skip_space(bytes: &[u8], mut at: usize) -> usize {
    loop {
        match (bytes.get(at), bytes.get(at + 1)) {
            (Some(b' ' | b'\t' | b'\r' | b'\n'), _) => at += 1,
            (Some(b'/'), Some(b'/')) => at = memchr(bytes, at, b'\n'),
            (Some(b'/'), Some(b'*')) => at = find(bytes, at + 2, b"*/").map_or(bytes.len(), |end| end + 2),
            _ => return at,
        }
    }
}

fn memchr(bytes: &[u8], from: usize, needle: u8) -> usize {
    bytes[from..].iter().position(|byte| *byte == needle).map_or(bytes.len(), |offset| from + offset)
}

fn find(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    bytes.get(from..)?.windows(needle.len()).position(|window| window == needle).map(|offset| from + offset)
}

/// The string literal starting at `start` (a quote): its value (`None` when
/// it isn't closed on its line) and where it ends.
fn skip_string(bytes: &[u8], start: usize) -> (Option<String>, usize) {
    let quote = bytes[start];
    let mut value = Vec::new();
    let mut at = start + 1;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => {
                match bytes.get(at + 1) {
                    Some(b'n') => value.push(b'\n'),
                    Some(b't') => value.push(b'\t'),
                    Some(&other) => value.push(other),
                    None => {}
                }
                at += 2;
            }
            b'\n' => return (None, at),
            byte if byte == quote => return (Some(String::from_utf8_lossy(&value).into_owned()), at + 1),
            byte => {
                value.push(byte);
                at += 1;
            }
        }
    }
    (None, bytes.len())
}

/// Where the template literal starting at `start` ends, past `${…}`
/// substitutions (with their own strings and templates).
fn skip_template(bytes: &[u8], start: usize) -> usize {
    let mut at = start + 1;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b'`' => return at + 1,
            b'$' if bytes.get(at + 1) == Some(&b'{') => {
                let mut depth = 1;
                at += 2;
                while at < bytes.len() && depth > 0 {
                    match bytes[at] {
                        b'{' => depth += 1,
                        b'}' => depth -= 1,
                        b'\'' | b'"' => {
                            at = skip_string(bytes, at).1;
                            continue;
                        }
                        b'`' => {
                            at = skip_template(bytes, at);
                            continue;
                        }
                        _ => {}
                    }
                    at += 1;
                }
            }
            _ => at += 1,
        }
    }
    bytes.len()
}

/// Where the regular expression literal starting at `start` ends.
fn skip_regex(bytes: &[u8], start: usize) -> usize {
    let mut at = start + 1;
    let mut class = false;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 1,
            b'[' => class = true,
            b']' => class = false,
            b'/' if !class => return at + 1,
            b'\n' => return at,
            _ => {}
        }
        at += 1;
    }
    bytes.len()
}

#[derive(Deserialize)]
struct Listed {
    name: String,
    file: String,
    #[serde(default)]
    location: Option<JsonLocation>,
}

#[derive(Deserialize)]
struct JsonLocation {
    line: u32,
    column: u32,
}

/// The tests `vitest list --json` printed (`[{name: "a > b", file}]`),
/// `None` when it printed no list.
fn parse_vitest_list(text: &str, root: &Path, package: &str) -> Option<Vec<TestCase>> {
    let start = if text.trim_start().starts_with('[') {
        text.len() - text.trim_start().len()
    } else {
        text.find("\n[")? + 1
    };
    let listed = serde_json::Deserializer::from_str(&text[start..])
        .into_iter::<Vec<Listed>>()
        .next()?
        .ok()?;
    Some(
        listed
            .into_iter()
            .map(|test| {
                let rel = relative_path(root, &test.file).unwrap_or_else(|| test.file.replace('\\', "/"));
                let location = test
                    .location
                    .map(|at| Location::new(resolve(root, &test.file), at.line, at.column));
                case(&rel, test.name.split(" > ").collect::<Vec<_>>().join(TITLES), package, location)
            })
            .collect(),
    )
}

#[derive(Deserialize)]
struct JsonReport {
    #[serde(rename = "testResults", default)]
    files: Vec<JsonFile>,
}

#[derive(Deserialize)]
struct JsonFile {
    name: String,
    #[serde(rename = "assertionResults", default)]
    tests: Vec<JsonTest>,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct JsonTest {
    #[serde(rename = "ancestorTitles", default)]
    ancestors: Vec<String>,
    title: String,
    status: String,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(rename = "failureMessages", default)]
    failures: Vec<String>,
    #[serde(default)]
    location: Option<JsonLocation>,
}

/// What a jest (or vitest, which copies it) JSON report says: each test's
/// case and result, and files that failed to run, as diagnostics.
struct Report {
    results: Vec<(TestCase, TestResult)>,
    diagnostics: Vec<Diagnostic>,
}

fn parse_report(json: &str, root: &Path, package: &str, source: &'static str) -> Result<Report, String> {
    let report: JsonReport = serde_json::from_str(json).map_err(|err| format!("could not read the {source} report: {err}"))?;
    let mut results = Vec::new();
    let mut diagnostics = Vec::new();
    for file in report.files {
        let path = resolve(root, &file.name);
        let rel = relative_path(root, &file.name).unwrap_or_else(|| file.name.replace('\\', "/"));
        if file.tests.is_empty() && !file.message.trim().is_empty() {
            diagnostics.push(file_error(&file.message, path.clone(), source));
        }
        for test in file.tests {
            let Some(outcome) = Outcome::from_word(&test.status) else { continue };
            let mut titles = test.ancestors;
            titles.push(test.title);
            let location = test.location.map(|at| Location::new(&path, at.line, at.column));
            let case = case(&rel, titles.join(TITLES), package, location);
            let mut result = TestResult::new(case.id.clone(), outcome);
            result.duration = test
                .duration
                .filter(|ms| ms.is_finite() && *ms >= 0.0)
                .map(|ms| Duration::from_secs_f64(ms / 1000.0));
            if outcome == Outcome::Failed {
                let message = dove_build::ansi::strip(&test.failures.join("\n\n")).into_owned();
                let (expected, actual) = assertion_values(&message).unzip();
                let frames: String = message
                    .lines()
                    .filter(|line| line.trim_start().starts_with("at "))
                    .collect::<Vec<_>>()
                    .join("\n");
                result.failure = Some(Failure {
                    location: tap::stack_location(&frames, root),
                    message,
                    expected,
                    actual,
                });
            }
            results.push((case, result));
        }
    }
    Ok(Report { results, diagnostics })
}

/// A test file that failed to run (a syntax error, a failed import), from
/// its report message.
fn file_error(message: &str, path: PathBuf, source: &'static str) -> Diagnostic {
    static PLACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\((\d+):(\d+)\)|:(\d+):(\d+)").expect("valid regex"));
    let message = dove_build::ansi::strip(message);
    let first = message
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('●'))
        .unwrap_or("test file failed to run");
    let (line, col) = PLACE.captures(first).map_or((0, 0), |captures| {
        let number = |a: usize, b: usize| {
            captures.get(a).or_else(|| captures.get(b)).and_then(|m| m.as_str().parse().ok()).unwrap_or(0)
        };
        (number(1, 3), number(2, 4))
    });
    Diagnostic {
        path: Some(path),
        line,
        col,
        end: None,
        severity: Severity::Error,
        code: None,
        message: first.to_owned(),
        source,
        related: Vec::new(),
    }
}

/// Reports results: only for the selection when there is one (vitest and
/// jest report the tests a name filter left out as skipped), each id not
/// selected announced as [`TestEvent::Discovered`] first.
struct Reported {
    selected: Option<HashSet<String>>,
    announced: HashSet<String>,
}

impl Reported {
    fn new(selection: Option<&[TestCase]>) -> Self {
        let selected: Option<HashSet<String>> = selection.map(|cases| cases.iter().map(|case| case.id.clone()).collect());
        Self {
            announced: selected.clone().unwrap_or_default(),
            selected,
        }
    }

    fn report(&mut self, case: TestCase, result: TestResult, out: &mut Vec<TestEvent>) {
        if self.selected.as_ref().is_some_and(|selected| !selected.contains(&result.id)) {
            return;
        }
        if !self.announced.contains(&case.id) {
            self.announced.insert(case.id.clone());
            out.push(TestEvent::Discovered(case));
        }
        out.push(TestEvent::Finished(result));
    }
}

fn json_plan(
    project: &Project,
    live: Live,
    report: PathBuf,
    selection: Option<&[TestCase]>,
    command: Command,
) -> RunPlan {
    RunPlan {
        steps: vec![command],
        parser: Box::new(JsonParser {
            root: project.root.clone(),
            package: project.name.clone(),
            source: project.kind.label(),
            report,
            live,
            output: HashMap::new(),
            results: Reported::new(selection),
        }),
    }
}

/// Reads a vitest or jest run: results live from the verbose reporter, then
/// the JSON report for failures (and output vitest printed per test).
struct JsonParser {
    root: PathBuf,
    package: String,
    source: &'static str,
    report: PathBuf,
    live: Live,
    /// Lines vitest printed for a test (`stdout | file > test`), by id.
    output: HashMap<String, Vec<String>>,
    results: Reported,
}

enum Live {
    Vitest(VitestLive),
    Jest(JestLive),
}

/// A result line of a verbose reporter: the test's file, titles, outcome and
/// duration.
struct LiveResult {
    file: String,
    titles: Vec<String>,
    outcome: Outcome,
    duration: Option<Duration>,
}

/// Outcome of a verbose reporter's mark (both runners print `√` / `×` on
/// Windows' older consoles and `✓` / `✕` elsewhere).
fn mark(c: char) -> Option<Outcome> {
    match c {
        '✓' | '√' | '✔' => Some(Outcome::Passed),
        '×' | '✕' | '✗' | '✖' => Some(Outcome::Failed),
        '↓' | '○' | '□' | '✎' => Some(Outcome::Skipped),
        _ => None,
    }
}

/// ` 12ms`, ` (12 ms)` or ` 1.2s` at the end of `text`, split off.
fn trailing_duration(text: &str) -> (&str, Option<Duration>) {
    static DURATION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r" \(?(\d+(?:\.\d+)?) ?(ms|s)\)?$").expect("valid regex"));
    match DURATION.captures(text) {
        Some(captures) => {
            let value: f64 = captures[1].parse().unwrap_or(0.0);
            let seconds = if &captures[2] == "s" { value } else { value / 1000.0 };
            (&text[..captures.get(0).map_or(text.len(), |m| m.start())], Some(Duration::from_secs_f64(seconds)))
        }
        None => (text, None),
    }
}

/// vitest's verbose reporter: ` ✓ src/a.test.js > suite > test 3ms`, and
/// `stdout | src/a.test.js > suite > test` followed by what it printed.
#[derive(Default)]
struct VitestLive {
    /// The test whose printed lines are being read.
    capture: Option<String>,
}

impl VitestLive {
    fn line(&mut self, text: &str, output: &mut HashMap<String, Vec<String>>) -> Option<LiveResult> {
        if let Some(id) = &self.capture {
            if text.trim().is_empty() {
                self.capture = None;
            } else {
                output.entry(id.clone()).or_default().push(text.to_owned());
            }
            return None;
        }
        if let Some(path) = text.strip_prefix("stdout | ").or_else(|| text.strip_prefix("stderr | ")) {
            let mut parts = path.split(" > ");
            let file = parts.next().unwrap_or("").replace('\\', "/");
            let name = parts.collect::<Vec<_>>().join(TITLES);
            if !name.is_empty() {
                self.capture = Some(format!("{file}{SEPARATOR}{name}"));
            }
            return None;
        }
        let trimmed = text.trim_start();
        let mut chars = trimmed.chars();
        let outcome = mark(chars.next()?)?;
        let rest = chars.as_str().strip_prefix(' ')?;
        let (path, duration) = trailing_duration(rest);
        let mut parts = path.split(" > ");
        let file = parts.next()?.replace('\\', "/");
        let titles: Vec<String> = parts.map(str::to_owned).collect();
        (!titles.is_empty()).then_some(LiveResult {
            file,
            titles,
            outcome,
            duration,
        })
    }
}

/// jest's verbose reporter: a `PASS` / `FAIL file` header, then the file's
/// tests as an indented tree of `describe` titles and marked tests.
#[derive(Default)]
struct JestLive {
    file: Option<String>,
    /// The `describe` titles above the next line, outermost first.
    describes: Vec<String>,
}

impl JestLive {
    fn line(&mut self, text: &str) -> Option<LiveResult> {
        static HEADER: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^(?:PASS|FAIL) (.+?)(?: \(\d.*\))?$").expect("valid regex"));
        if let Some(captures) = HEADER.captures(text) {
            self.file = Some(captures[1].trim().replace('\\', "/"));
            self.describes.clear();
            return None;
        }
        let content = text.trim_start();
        let indent = text.len() - content.len();
        if content.is_empty() || indent < 2 {
            self.describes.clear();
            return None;
        }
        let level = (indent - 2) / 2;
        let mut chars = content.chars();
        let first = chars.next()?;
        let Some(outcome) = mark(first) else {
            // A describe title, unless it's a failure's details (`● …`) or
            // deeper than the tree so far (console output, code frames).
            if first != '●' && level <= self.describes.len() {
                self.describes.truncate(level);
                self.describes.push(content.to_owned());
            }
            return None;
        };
        if level > self.describes.len() {
            return None;
        }
        let rest = chars.as_str().trim_start();
        let rest = match first {
            '○' => rest.strip_prefix("skipped ").unwrap_or(rest),
            '✎' => rest.strip_prefix("todo ").unwrap_or(rest),
            _ => rest,
        };
        let (title, duration) = trailing_duration(rest);
        let mut titles: Vec<String> = self.describes[..level].to_vec();
        titles.push(title.to_owned());
        Some(LiveResult {
            file: self.file.clone()?,
            titles,
            outcome,
            duration,
        })
    }
}

impl OutputParser for JsonParser {
    fn line(&mut self, line: &str, out: &mut Vec<TestEvent>) {
        out.push(TestEvent::Line(line.to_owned()));
        let text = dove_build::ansi::strip(line);
        let text = text.trim_end();
        let live = match &mut self.live {
            Live::Vitest(vitest) => vitest.line(text, &mut self.output),
            Live::Jest(jest) => jest.line(text),
        };
        if let Some(live) = live {
            let case = case(&live.file, live.titles.join(TITLES), &self.package, None);
            let mut result = TestResult::new(case.id.clone(), live.outcome);
            result.duration = live.duration;
            self.results.report(case, result, out);
        }
    }

    fn finish(&mut self, out: &mut Vec<TestEvent>) {
        let Ok(json) = std::fs::read_to_string(&self.report) else { return };
        let _ = std::fs::remove_file(&self.report);
        match parse_report(&json, &self.root, &self.package, self.source) {
            Ok(report) => {
                out.extend(report.diagnostics.into_iter().map(TestEvent::Diagnostic));
                for (case, mut result) in report.results {
                    if let Some(lines) = self.output.remove(&result.id) {
                        result.output = lines;
                    }
                    self.results.report(case, result, out);
                }
            }
            Err(err) => out.push(TestEvent::Line(err)),
        }
    }
}

/// Reads `node --test --test-reporter=tap`, one file per step.
struct NodeParser {
    root: PathBuf,
    package: String,
    /// The file each step runs.
    files: Vec<String>,
    /// The running step's file and TAP parser.
    tap: Option<(String, TapParser)>,
    results: Reported,
}

impl NodeParser {
    fn report(&mut self, file: &str, tap: Vec<TapResult>, out: &mut Vec<TestEvent>) {
        for result in tap {
            // A file that failed to load is reported as a test named after it.
            if result.name.replace('\\', "/") == file {
                let line = result.output.first().and_then(|first| tap::location(first, &self.root));
                let message = result
                    .output
                    .iter()
                    .find(|line| line.contains("Error"))
                    .cloned()
                    .or_else(|| result.failure.map(|failure| failure.message))
                    .unwrap_or_default();
                out.push(TestEvent::Diagnostic(Diagnostic {
                    path: Some(self.root.join(file)),
                    line: line.as_ref().map_or(0, |at| at.line),
                    col: line.as_ref().map_or(0, |at| at.col),
                    end: None,
                    severity: Severity::Error,
                    code: None,
                    message,
                    source: "node --test",
                    related: Vec::new(),
                }));
                continue;
            }
            let case = case(file, result.name, &self.package, result.location);
            let mut test = TestResult::new(case.id.clone(), result.outcome);
            test.duration = result.duration;
            test.failure = result.failure;
            test.output = result.output;
            self.results.report(case, test, out);
        }
    }

    fn flush(&mut self, out: &mut Vec<TestEvent>) {
        if let Some((file, mut tap)) = self.tap.take() {
            let mut results = Vec::new();
            tap.finish(&mut results);
            self.report(&file, results, out);
        }
    }
}

impl OutputParser for NodeParser {
    fn step(&mut self, index: usize, out: &mut Vec<TestEvent>) {
        self.flush(out);
        if let Some(file) = self.files.get(index) {
            self.tap = Some((file.clone(), TapParser::new(&self.root)));
        }
    }

    fn line(&mut self, line: &str, out: &mut Vec<TestEvent>) {
        out.push(TestEvent::Line(line.to_owned()));
        let Some((file, tap)) = &mut self.tap else { return };
        let mut results = Vec::new();
        tap.line(&dove_build::ansi::strip(line), &mut results);
        if !results.is_empty() {
            let file = file.clone();
            self.report(&file, results, out);
        }
    }

    fn finish(&mut self, out: &mut Vec<TestEvent>) {
        self.flush(out);
    }
}

#[cfg(test)]
mod tests {
    //! `math.test.js` (with `fixtures/tap/node-math.tap`), `cart.test.js`,
    //! `vitest-list.json`, `vitest-run.txt` and `vitest-report.json` are real:
    //! node 24's `node --test` and vitest 5.0.5 run on those files. jest
    //! isn't installed here: `jest-list.txt`, `jest-run.txt` and
    //! `jest-report.json` are hand-written after jest 29's documented
    //! `--listTests`, `--verbose` and `--json --testLocationInResults`
    //! output.

    use super::*;

    const VITEST_ROOT: &str = "C:/Users/dev/AppData/Local/Temp/dove-script-fixtures/vit";

    fn project(kind: Kind, root: &str) -> Project {
        Project {
            kind,
            root: PathBuf::from(root),
            name: "shop".into(),
            label: kind.label(),
            program: PathBuf::from("C:/Program Files/nodejs/node.exe"),
            base_args: match kind {
                Kind::Vitest => vec!["C:/shop/node_modules/vitest/vitest.mjs".into()],
                Kind::Jest => vec!["C:/shop/node_modules/jest/bin/jest.js".into()],
                _ => Vec::new(),
            },
            custom: None,
        }
    }

    fn names(scanned: &[Scanned]) -> Vec<(String, u32, bool)> {
        scanned.iter().map(|test| (test.titles.join(TITLES), test.line, test.suite)).collect()
    }

    #[test]
    fn scans_node_tests_with_subtests() {
        let scanned = scan(include_str!("../../fixtures/node/math.test.js"));
        let expected = [
            ("adds numbers", 4, false),
            ("totals the cart", 8, false),
            ("skipped one", 13, false),
            ("todo one", 15, false),
            ("orders", 17, true),
            ("orders › creates an order", 18, false),
            ("orders › refunds", 21, true),
            ("orders › refunds › refunds in full", 22, false),
            ("parent with subtests", 28, false),
            ("parent with subtests › first child", 29, false),
            ("parent with subtests › second child", 30, false),
        ];
        let expected: Vec<(String, u32, bool)> =
            expected.iter().map(|(name, line, suite)| (name.to_string(), *line, *suite)).collect();
        assert_eq!(names(&scanned), expected);
        assert_eq!(scanned[5].col, 3);
    }

    #[test]
    fn scans_vitest_like_vitest_lists() {
        let scanned = scan(include_str!("../../fixtures/node/cart.test.js"));
        let tests: Vec<(String, u32)> = scanned
            .iter()
            .filter(|test| !test.suite)
            .map(|test| (test.titles.join(TITLES), test.line))
            .collect();
        let listed = parse_vitest_list(include_str!("../../fixtures/node/vitest-list.json"), Path::new(VITEST_ROOT), "vit")
            .expect("a list");
        // vitest lists neither skipped nor todo tests; reading the file finds them too.
        for case in &listed {
            let line = case.location.as_ref().map(|at| at.line);
            assert!(tests.iter().any(|(name, at)| *name == case.name && Some(*at) == line), "{}", case.name);
        }
        assert!(tests.iter().any(|(name, _)| name == "cart › discounts › stacks"));
        assert!(tests.iter().any(|(name, _)| name == "later"));
    }

    #[test]
    fn scanning_ignores_lookalikes() {
        let source = r#"
// it('in a comment')
/* test('in a block') */
const text = "test('in a string')";
const re = /it\('in a regex'\)/;
const t2 = `describe('in a template ${x}')`;
expect(/x/.test('abc')).toBe(true);
test.each([1, 2])('case %d', () => {});
test(`dynamic ${name}`, () => {});
describe.skip("outer", function () {
  it.only(`inner`, () => { if (a / b > 1) {} });
});
it("after")
"#;
        let found: Vec<(String, u32, bool)> = names(&scan(source));
        assert_eq!(
            found,
            [
                ("outer".to_string(), 10, true),
                ("outer › inner".to_string(), 11, false),
                ("after".to_string(), 13, false),
            ]
        );
    }

    #[test]
    fn vitest_list() {
        let cases = parse_vitest_list(include_str!("../../fixtures/node/vitest-list.json"), Path::new(VITEST_ROOT), "vit")
            .expect("a list");
        assert_eq!(cases.len(), 4);
        let percent = &cases[2];
        assert_eq!(percent.id, "src/cart.test.js\u{1f}cart › discounts › applies percent");
        assert_eq!(
            (percent.package.as_str(), percent.module.as_str(), percent.name.as_str()),
            ("src", "cart.test.js", "cart › discounts › applies percent")
        );
        assert_eq!(percent.location.as_ref().map(|at| (at.line, at.col)), Some((14, 5)));
        assert_eq!(parse_vitest_list("Error: no config", Path::new(VITEST_ROOT), "vit"), None);
    }

    fn run(parser: &mut dyn OutputParser, steps: &[&str]) -> Vec<TestEvent> {
        let mut events = Vec::new();
        for (index, text) in steps.iter().enumerate() {
            parser.step(index, &mut events);
            for line in text.lines() {
                parser.line(line, &mut events);
            }
        }
        parser.finish(&mut events);
        events
    }

    fn finished(events: &[TestEvent]) -> Vec<&TestResult> {
        events
            .iter()
            .filter_map(|event| match event {
                TestEvent::Finished(result) => Some(result),
                _ => None,
            })
            .collect()
    }

    fn json_parser(kind: Kind, root: &str, report: &str, selection: Option<&[TestCase]>) -> Box<dyn OutputParser> {
        let path = report_path("node-test", "json");
        std::fs::write(&path, report).expect("writes the report");
        let live = match kind {
            Kind::Vitest => Live::Vitest(VitestLive::default()),
            _ => Live::Jest(JestLive::default()),
        };
        json_plan(&project(kind, root), live, path, selection, Command::new("node", root)).parser
    }

    #[test]
    fn vitest_run() {
        let mut parser = json_parser(Kind::Vitest, VITEST_ROOT, include_str!("../../fixtures/node/vitest-report.json"), None);
        let text = include_str!("../../fixtures/node/vitest-run.txt");
        let events = run(parser.as_mut(), &[text]);
        let lines = events.iter().filter(|event| matches!(event, TestEvent::Line(_))).count();
        assert_eq!(lines, text.lines().count());
        let discovered = events.iter().filter(|event| matches!(event, TestEvent::Discovered(_))).count();
        assert_eq!(discovered, 6);
        let results = finished(&events);
        assert_eq!(results.len(), 12, "6 live, 6 from the report");
        let live: Vec<(&str, Outcome)> = results[..6].iter().map(|r| (r.id.as_str(), r.outcome)).collect();
        assert_eq!(live[0], ("src/cart.test.js\u{1f}cart › adds items", Outcome::Passed));
        assert_eq!(live[1], ("src/cart.test.js\u{1f}cart › totals", Outcome::Failed));
        assert_eq!(live[3], ("src/cart.test.js\u{1f}cart › discounts › stacks", Outcome::Skipped));
        assert_eq!(live[5], ("src/cart.test.js\u{1f}later", Outcome::Skipped));
        assert!(results[1].duration.is_some());

        let totals = results[7];
        assert_eq!(totals.id, "src/cart.test.js\u{1f}cart › totals");
        assert_eq!(totals.output, ["computing total"]);
        let failure = totals.failure.as_ref().expect("failure");
        assert!(failure.message.starts_with("AssertionError: expected 9976 to be 10000"));
        assert_eq!((failure.expected.as_deref(), failure.actual.as_deref()), (Some("10000"), Some("9976")));
        let location = failure.location.as_ref().expect("location");
        assert_eq!((location.line, location.col), (10, 18));
        // vitest names the file by its absolute path, `C:/…` here.
        #[cfg(windows)]
        assert_eq!(location.path, PathBuf::from(format!("{VITEST_ROOT}/src/cart.test.js")));
        let percent = results[8].failure.as_ref().expect("failure");
        assert_eq!((percent.expected.as_deref(), percent.actual.as_deref()), (Some("{ a: 2 }"), Some("{ a: 1 }")));
    }

    #[test]
    fn selected_runs_report_only_the_selection() {
        let listed = parse_vitest_list(include_str!("../../fixtures/node/vitest-list.json"), Path::new(VITEST_ROOT), "vit")
            .expect("a list");
        let selection = [listed[1].clone()];
        let mut parser = json_parser(
            Kind::Vitest,
            VITEST_ROOT,
            include_str!("../../fixtures/node/vitest-report.json"),
            Some(&selection),
        );
        let events = run(parser.as_mut(), &[include_str!("../../fixtures/node/vitest-run.txt")]);
        assert!(!events.iter().any(|event| matches!(event, TestEvent::Discovered(_))));
        let ids: Vec<&str> = finished(&events).iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, [listed[1].id.as_str(), listed[1].id.as_str()]);
    }

    #[test]
    fn jest_run() {
        let root = "C:/work/shop";
        let mut parser = json_parser(Kind::Jest, root, include_str!("../../fixtures/node/jest-report.json"), None);
        let events = run(parser.as_mut(), &[include_str!("../../fixtures/node/jest-run.txt")]);
        let results = finished(&events);
        let live: Vec<(&str, Outcome)> = results.iter().take(7).map(|r| (r.id.as_str(), r.outcome)).collect();
        assert_eq!(
            live,
            [
                ("src/cart.test.js\u{1f}cart › adds items", Outcome::Passed),
                ("src/cart.test.js\u{1f}cart › totals", Outcome::Failed),
                ("src/cart.test.js\u{1f}cart › discounts › applies percent", Outcome::Failed),
                ("src/cart.test.js\u{1f}cart › discounts › stacks", Outcome::Skipped),
                ("src/cart.test.js\u{1f}top level", Outcome::Passed),
                ("src/cart.test.js\u{1f}later", Outcome::Skipped),
                ("test/orders.test.js\u{1f}creates an order", Outcome::Passed),
            ]
        );
        assert_eq!(results[1].duration, Some(Duration::from_millis(4)));
        assert_eq!(results.len(), 14);
        let totals = results[8];
        assert_eq!(totals.id, "src/cart.test.js\u{1f}cart › totals");
        let failure = totals.failure.as_ref().expect("failure");
        assert_eq!((failure.expected.as_deref(), failure.actual.as_deref()), (Some("10000"), Some("9976")));
        let location = failure.location.as_ref().expect("location");
        assert_eq!((location.line, location.col), (10, 18));
        // jest names files by their absolute paths, `C:\…` here.
        #[cfg(windows)]
        assert_eq!(location.path, PathBuf::from(r"C:\work\shop\src\cart.test.js"));
        let discovered: Vec<&TestCase> = events
            .iter()
            .filter_map(|event| match event {
                TestEvent::Discovered(case) => Some(case),
                _ => None,
            })
            .collect();
        assert_eq!(discovered.len(), 7);
        let diagnostic = events
            .iter()
            .find_map(|event| match event {
                TestEvent::Diagnostic(diagnostic) => Some(diagnostic),
                _ => None,
            })
            .expect("the broken file");
        #[cfg(windows)]
        assert_eq!(diagnostic.path, Some(PathBuf::from(r"C:\work\shop\test\broken.test.js")));
        assert_eq!((diagnostic.line, diagnostic.col), (1, 10));
        assert!(diagnostic.message.starts_with("SyntaxError:"));
    }

    #[test]
    fn jest_listed_files() {
        let root = Path::new("C:/work/shop");
        let files: Vec<String> = include_str!("../../fixtures/node/jest-list.txt")
            .lines()
            .filter_map(|line| relative_path(root, line.trim()))
            .collect();
        assert_eq!(files, ["src/cart.test.js", "test/orders.test.js"]);
    }

    #[test]
    fn node_run_by_file() {
        let root = "C:/Users/dev/AppData/Local/Temp/dove-script-fixtures/nodet";
        let mut parser = NodeParser {
            root: PathBuf::from(root),
            package: "nodet".into(),
            files: vec!["test/math.test.js".into(), "bad/broken.test.js".into()],
            tap: None,
            results: Reported::new(None),
        };
        let events = run(
            &mut parser,
            &[include_str!("../../fixtures/tap/node-math.tap"), include_str!("../../fixtures/tap/node-syntax-error.tap")],
        );
        let results = finished(&events);
        assert_eq!(results.len(), 9);
        assert_eq!(results[5].id, "test/math.test.js\u{1f}orders › refunds › refunds in full");
        assert_eq!(results[5].outcome, Outcome::Failed);
        let scanned: HashSet<String> = scan(include_str!("../../fixtures/node/math.test.js"))
            .into_iter()
            .filter(|test| !test.suite)
            .map(|test| format!("test/math.test.js{SEPARATOR}{}", test.titles.join(TITLES)))
            .collect();
        assert!(results.iter().all(|result| scanned.contains(&result.id)), "run ids match discovery");
        let diagnostic = events
            .iter()
            .find_map(|event| match event {
                TestEvent::Diagnostic(diagnostic) => Some(diagnostic),
                _ => None,
            })
            .expect("the broken file");
        assert_eq!(diagnostic.message, "SyntaxError: Unexpected token ';'");
        assert_eq!(diagnostic.line, 1);
    }

    #[test]
    fn plans() {
        let listed = parse_vitest_list(include_str!("../../fixtures/node/vitest-list.json"), Path::new(VITEST_ROOT), "vit")
            .expect("a list");
        let vitest = project(Kind::Vitest, VITEST_ROOT);
        let all = NodeRunner.plan(&vitest, Selection::All).expect("plans");
        assert_eq!(&all.steps[0].args[..4], ["C:/shop/node_modules/vitest/vitest.mjs", "run", "--reporter=verbose", "--reporter=json"]);
        assert_eq!(all.steps[0].args.len(), 5);
        let some = NodeRunner.plan(&vitest, Selection::Cases(&listed[1..3])).expect("plans");
        assert_eq!(
            &some.steps[0].args[5..],
            ["src/cart.test.js", "-t", r"^(?:cart(?: > | )totals|cart(?: > | )discounts(?: > | )applies percent)$"]
        );

        let jest = project(Kind::Jest, VITEST_ROOT);
        let some = NodeRunner.plan(&jest, Selection::Cases(&listed[1..2])).expect("plans");
        assert_eq!(
            &some.steps[0].args[6..],
            ["--runTestsByPath", "src/cart.test.js", "--testNamePattern", "^(?:cart totals)$"]
        );
        let debug = NodeRunner.debug(&jest, &listed[1]).expect("debugs");
        assert_eq!(&debug.args[..2], ["--inspect-brk", "C:/shop/node_modules/jest/bin/jest.js"]);
        assert!(debug.args.contains(&"--runInBand".to_owned()));

        let node = project(Kind::NodeTest, "C:/missing");
        let case = case("test/math.test.js", "parent with subtests › second child".into(), "x", None);
        let some = NodeRunner.plan(&node, Selection::Cases(std::slice::from_ref(&case))).expect("plans");
        assert_eq!(
            some.steps[0].args,
            ["--test", "--test-reporter=tap", r"--test-name-pattern=^(?:parent with subtests second child)$", "test/math.test.js"]
        );
        let debug = NodeRunner.debug(&node, &case).expect("debugs");
        assert_eq!(
            debug.display(),
            r#"node --inspect-brk --test "--test-name-pattern=^(?:parent with subtests second child)$" test/math.test.js"#
        );
        assert!(NodeRunner.plan(&node, Selection::All).is_err());
    }

    #[test]
    fn debug_targets() {
        let listed = parse_vitest_list(include_str!("../../fixtures/node/vitest-list.json"), Path::new(VITEST_ROOT), "vit")
            .expect("a list");
        let strings = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<String>>();
        let vitest = NodeRunner.debug_target(&project(Kind::Vitest, VITEST_ROOT), &listed[1]).expect("a target");
        assert_eq!(
            vitest,
            DebugTarget::Node {
                program: PathBuf::from("C:/shop/node_modules/vitest/vitest.mjs"),
                runtime_args: Vec::new(),
                args: strings(&["run", "--no-file-parallelism", "src/cart.test.js", "-t", "^(?:cart(?: > | )totals)$"]),
                cwd: PathBuf::from(VITEST_ROOT),
            }
        );

        let jest = NodeRunner.debug_target(&project(Kind::Jest, "C:/work/shop"), &listed[1]).expect("a target");
        assert_eq!(
            jest,
            DebugTarget::Node {
                program: PathBuf::from("C:/shop/node_modules/jest/bin/jest.js"),
                runtime_args: Vec::new(),
                args: strings(&["--runInBand", "--runTestsByPath", "src/cart.test.js", "--testNamePattern", "^(?:cart totals)$"]),
                cwd: PathBuf::from("C:/work/shop"),
            }
        );

        let case = case("test/math.test.js", "orders › creates an order".into(), "x", None);
        let node = NodeRunner.debug_target(&project(Kind::NodeTest, "C:/missing"), &case).expect("a target");
        assert_eq!(
            node,
            DebugTarget::Node {
                program: PathBuf::from("C:/missing/test/math.test.js"),
                runtime_args: strings(&["--test-name-pattern=^(?:orders creates an order)$"]),
                args: Vec::new(),
                cwd: PathBuf::from("C:/missing"),
            }
        );
    }

    #[test]
    fn node_pattern_runs_parent_tests_of_subtests() {
        let dir = std::env::temp_dir().join(format!("dove-node-pattern-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("test")).expect("creates the folder");
        std::fs::write(dir.join("test/math.test.js"), include_str!("../../fixtures/node/math.test.js")).expect("writes");
        let pattern = node_pattern(
            &dir,
            "test/math.test.js",
            &["parent with subtests › second child", "orders › refunds › refunds in full", "a.b"],
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            pattern.as_deref(),
            Some(r"^(?:parent with subtests|parent with subtests second child|orders refunds refunds in full|a\.b)$")
        );
    }

    #[test]
    fn test_file_patterns() {
        for file in ["a.test.js", "src/a-test.mjs", "a_test.cjs", "test-a.ts", "test.js", "test/unit/a.js"] {
            assert!(is_node_test(file), "{file}");
        }
        for file in ["a.js", "src/testing.js", "a.test.json", "tests/a.js"] {
            assert!(!is_node_test(file), "{file}");
        }
        assert!(is_vitest_file("src/a.spec.tsx") && is_vitest_file("a.test.mts") && !is_vitest_file("a.tests.js"));
    }

    /// A TypeScript project compiles its tests into a gitignored folder:
    /// each test is listed once, from its source.
    #[test]
    fn gitignored_copies_of_tests_are_not_listed() {
        let dir = std::env::temp_dir().join(format!("dove-node-ignored-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for file in ["test/a.test.ts", "dist-test/test/a.test.js", "node_modules/x/a.test.js", ".cache/a.test.js"] {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).expect("creates the folder");
            std::fs::write(path, "").expect("writes");
        }
        std::fs::write(dir.join(".gitignore"), "dist-test/\n").expect("writes");
        let files = test_files(&dir, is_node_test);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(files, ["test/a.test.ts"]);
    }

    #[test]
    fn verbose_durations() {
        assert_eq!(trailing_duration("adds items 12ms"), ("adds items", Some(Duration::from_millis(12))));
        assert_eq!(trailing_duration("adds items (3 ms)"), ("adds items", Some(Duration::from_millis(3))));
        assert_eq!(trailing_duration("adds items"), ("adds items", None));
    }
}
