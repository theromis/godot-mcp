//! Whether a script can be the main loop of `godot -s`: it must extend `SceneTree` or
//! `MainLoop`, directly or through its base scripts. Godot 4.8 prints an error and exits with
//! code 0 when it cannot use the script, so the check runs before Godot is started.

use crate::paths::{res_display, resolve_in_project};
use std::path::{Path, PathBuf};

const MAIN_LOOP_CLASSES: [&str; 2] = ["SceneTree", "MainLoop"];
/// Base scripts followed before giving up and letting Godot decide.
const MAX_BASE_DEPTH: usize = 16;
const GLOBAL_CLASS_CACHE: &str = ".godot/global_script_class_cache.cfg";

/// What a class's `extends` names.
#[derive(Debug, PartialEq)]
enum Base {
    /// No `extends`: the class extends `RefCounted`.
    Missing,
    /// `extends Name`, or `extends Name.Inner` for an inner class.
    Class(Vec<String>),
    /// `extends "path"`, or `extends "path".Inner`.
    Path(String, Vec<String>),
    /// Something this check does not follow (an unusual header); Godot decides.
    Unclear,
}

/// A class written in a script file: the script itself, or the inner class `inner` leads to.
struct Written {
    file: PathBuf,
    inner: Vec<String>,
}

/// What a class extends, followed one step.
enum Step {
    /// A class of the engine, or one the project's class list does not know.
    Named(String),
    Written(Written),
}

impl Written {
    fn script(file: PathBuf) -> Self {
        Self {
            file,
            inner: Vec::new(),
        }
    }

    fn shown(&self, project: &Path) -> String {
        let file = res_display(project, &self.file);
        if self.inner.is_empty() {
            file
        } else {
            format!("{} in {file}", self.inner.join("."))
        }
    }

    /// What the class extends, as written, and where that leads. The step is `None` when the
    /// class has no `extends`. `None` altogether when it cannot be followed.
    fn base(&self, project: &Path) -> Option<(String, Option<Step>)> {
        let source = std::fs::read_to_string(&self.file).ok()?;
        let base = if self.inner.is_empty() {
            declared_base(&source)
        } else {
            inner_base(&source, &self.inner)?
        };
        match base {
            Base::Unclear => None,
            Base::Missing => Some((String::new(), None)),
            Base::Path(path, inner) => {
                let file = extends_path(project, &self.file, &path)?;
                let written = [format!("\"{path}\"")].into_iter().chain(inner.clone());
                let written = written.collect::<Vec<_>>().join(".");
                Some((written, Some(Step::Written(Self { file, inner }))))
            }
            Base::Class(names) => {
                let written = names.join(".");
                let step = self.named(project, &source, names)?;
                Some((written, Some(step)))
            }
        }
    }

    /// Where a class name leads: an inner class of the classes around this one, a `class_name`
    /// of the project, or else a class of the engine.
    fn named(&self, project: &Path, source: &str, names: Vec<String>) -> Option<Step> {
        for depth in (0..self.inner.len()).rev() {
            let mut inner = self.inner[..depth].to_vec();
            inner.extend(names.iter().cloned());
            if inner_base(source, &inner).is_some() {
                return Some(Step::Written(Self {
                    file: self.file.clone(),
                    inner,
                }));
            }
        }
        let (first, rest) = names.split_first()?;
        if let Some(file) = global_class_script(project, first) {
            return Some(Step::Written(Self {
                file,
                inner: rest.to_vec(),
            }));
        }
        // A constant that holds a script is a name too, and only Godot knows its value.
        let constant = source
            .lines()
            .filter_map(|line| keyword(line.trim_start(), "const"))
            .any(|rest| keyword(rest.trim_start(), first).is_some());
        (rest.is_empty() && !constant).then(|| Step::Named(first.clone()))
    }
}

/// Why `godot -s` would not run `script`, or `None` when it extends `SceneTree` or `MainLoop`
/// or the check cannot tell (Godot's own load error is reported after the run then).
pub(super) fn main_loop_problem(project: &Path, script: &Path) -> Option<String> {
    let mut chain: Vec<String> = Vec::new();
    let mut current = Written::script(script.to_path_buf());
    for _ in 0..MAX_BASE_DEPTH {
        let shown = current.shown(project);
        let (written, step) = current.base(project)?;
        match step {
            None => {
                chain.push(format!(
                    "{shown} has no extends line, so it extends RefCounted"
                ));
                return Some(refusal(project, &chain, false));
            }
            Some(Step::Named(name)) if MAIN_LOOP_CLASSES.contains(&name.as_str()) => return None,
            Some(Step::Named(name)) => {
                chain.push(format!("{shown} extends {name}"));
                return Some(refusal(project, &chain, true));
            }
            Some(Step::Written(next)) => {
                chain.push(if written.starts_with('"') {
                    format!("{shown} extends {written}")
                } else {
                    format!(
                        "{shown} extends {written} ({})",
                        res_display(project, &next.file)
                    )
                });
                current = next;
            }
        }
    }
    None
}

/// The class at the end of the script's chain of bases, `RefCounted` for a script without
/// `extends`. It is the engine's class when the project's class list knows every class in the
/// chain; `None` when the chain cannot be followed.
pub(super) fn native_base(project: &Path, script: &Path) -> Option<String> {
    let mut current = Written::script(script.to_path_buf());
    for _ in 0..MAX_BASE_DEPTH {
        match current.base(project)?.1 {
            None => return Some("RefCounted".to_string()),
            Some(Step::Named(name)) => return Some(name),
            Some(Step::Written(next)) => current = next,
        }
    }
    None
}

fn refusal(project: &Path, chain: &[String], named_class: bool) -> String {
    let mut text = format!(
        "{}, not SceneTree or MainLoop. godot -s runs only a script that extends SceneTree or MainLoop; Godot would print an error and exit with code 0 without running this one, so it was not started.",
        chain.join("; ")
    );
    if named_class && !project.join(GLOBAL_CLASS_CACHE).is_file() {
        text.push_str(&format!(
            " The project has no {GLOBAL_CLASS_CACHE} yet, so no class_name is known: if the base is a class of the project, import it first (godot_resave_resources, or godot --headless --import)."
        ));
    }
    text
}

/// What the script's header declares: annotations, `class_name` and `extends` come before any
/// other statement.
fn declared_base(source: &str) -> Base {
    for raw in source.lines() {
        let mut line = raw.trim();
        loop {
            if line.is_empty() || line.starts_with('#') {
                break;
            }
            if let Some(rest) = line.strip_prefix('@') {
                let mut after = &rest[identifier_len(rest)..];
                if after.starts_with('(') {
                    let Some(close) = after.find(')') else {
                        return Base::Unclear;
                    };
                    after = &after[close + 1..];
                }
                line = after.trim_start();
                continue;
            }
            if let Some(rest) = keyword(line, "class_name") {
                let rest = rest.trim_start();
                let length = identifier_len(rest);
                if length == 0 {
                    return Base::Unclear;
                }
                let rest = rest[length..].trim_start();
                line = rest.strip_prefix(';').unwrap_or(rest).trim_start();
                continue;
            }
            if let Some(rest) = keyword(line, "extends") {
                return extends_target(rest.trim_start());
            }
            return Base::Missing;
        }
    }
    Base::Missing
}

fn extends_target(text: &str) -> Base {
    if let Some(quote) = text.chars().next().filter(|c| *c == '"' || *c == '\'') {
        let body = &text[1..];
        let Some(end) = body.find(quote) else {
            return Base::Unclear;
        };
        return match inner_names(&body[end + 1..]) {
            Some(inner) => Base::Path(body[..end].to_string(), inner),
            None => Base::Unclear,
        };
    }
    let length = identifier_len(text);
    if length == 0 {
        return Base::Unclear;
    }
    match inner_names(&text[length..]) {
        Some(inner) => {
            let mut names = vec![text[..length].to_string()];
            names.extend(inner);
            Base::Class(names)
        }
        None => Base::Unclear,
    }
}

/// The names in `.Inner.Deep` at the start of `text`; `None` when a dot has no name after it.
fn inner_names(text: &str) -> Option<Vec<String>> {
    let mut names = Vec::new();
    let mut rest = text.trim_start();
    while let Some(after) = rest.strip_prefix('.') {
        let after = after.trim_start();
        let length = identifier_len(after);
        if length == 0 {
            return None;
        }
        names.push(after[..length].to_string());
        rest = after[length..].trim_start();
    }
    Some(names)
}

/// What the inner class that `names` leads to extends. `None` when the source has no such class,
/// or more than one line that looks like it.
fn inner_base(source: &str, names: &[String]) -> Option<Base> {
    let lines: Vec<&str> = source
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .collect();
    let indent = |line: &str| line.len() - line.trim_start().len();
    let mut body = &lines[..];
    let mut found = None;
    for name in names {
        let level = indent(body.first()?);
        let mut declared = body.iter().enumerate().filter_map(|(at, line)| {
            let statement = without_annotations(line.trim_start());
            let rest = keyword(statement, "class")?.trim_start();
            (indent(line) == level).then_some(())?;
            Some((at, keyword(rest, name)?.trim_start()))
        });
        let (at, header) = declared.next()?;
        if declared.next().is_some() {
            return None;
        }
        let after = &body[at + 1..];
        let end = after
            .iter()
            .position(|line| indent(line) <= level)
            .unwrap_or(after.len());
        body = &after[..end];
        found = Some(header);
    }
    let header = found?;
    if let Some(target) = keyword(header, "extends") {
        return Some(extends_target(target.trim_start()));
    }
    let first = match header.strip_prefix(':')?.trim_start() {
        "" => body.first().map_or("", |line| line.trim_start()),
        rest if rest.starts_with('#') => body.first().map_or("", |line| line.trim_start()),
        rest => rest,
    };
    Some(match keyword(first, "extends") {
        Some(target) => extends_target(target.trim_start()),
        None => Base::Missing,
    })
}

/// `line` after its annotations, such as `@abstract`.
fn without_annotations(line: &str) -> &str {
    let mut line = line;
    while let Some(rest) = line.strip_prefix('@') {
        let after = &rest[identifier_len(rest)..];
        line = match after
            .strip_prefix('(')
            .and_then(|body| body.split_once(')'))
        {
            Some((_, after)) => after.trim_start(),
            None => after.trim_start(),
        };
    }
    line
}

fn keyword<'a>(line: &'a str, word: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(word)?;
    (identifier_len(rest) == 0).then_some(rest)
}

fn identifier_len(text: &str) -> usize {
    text.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(text.len())
}

/// The file an `extends "path"` names: a `res://` path, or one relative to the script.
fn extends_path(project: &Path, script: &Path, path: &str) -> Option<PathBuf> {
    let requested = if path.starts_with("res://") {
        path.to_string()
    } else {
        let directory = script.parent()?;
        res_display(project, &directory.join(path))
    };
    resolve_in_project(project, &requested)
        .ok()
        .filter(|file| file.is_file())
}

/// The script of a `class_name` listed in the project's global class cache.
fn global_class_script(project: &Path, name: &str) -> Option<PathBuf> {
    let cache = std::fs::read_to_string(project.join(GLOBAL_CLASS_CACHE)).ok()?;
    let path = cache.split('{').skip(1).find_map(|entry| {
        let entry = entry.split('}').next()?;
        if cache_value(entry, "class")? != name {
            return None;
        }
        cache_value(entry, "path")
    })?;
    resolve_in_project(project, path)
        .ok()
        .filter(|file| file.is_file())
}

/// A `"key": &"value"` or `"key": "value"` field of one cache entry.
fn cache_value<'a>(entry: &'a str, key: &str) -> Option<&'a str> {
    let rest = entry.split_once(&format!("\"{key}\":"))?.1.trim_start();
    let rest = rest.strip_prefix('&').unwrap_or(rest).strip_prefix('"')?;
    rest.split('"').next()
}
