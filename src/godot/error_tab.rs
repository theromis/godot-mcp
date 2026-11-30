//! The warnings and errors a game sends to its debugger: what the editor's Debugger > Errors tab
//! lists. Godot sends each one as an `error` message: engine `WARNING:` and `ERROR:` lines,
//! `push_warning` and `push_error`, script errors, and the GDScript analyzer's warnings for every
//! script the game loads (`UNUSED_VARIABLE` and the like), which go to the debugger only and are
//! never printed or passed to a `Logger`. Identical ones (same level, text, file and line) are
//! kept once with a count, so a warning a game repeats every frame does not crowd out the rest.
//!
//! The editor's addon keeps the same list for a game started with the editor's Play button
//! (`addons/godot_mcp/editor/game_relay.gd`); keep the two answers alike.

use serde_json::{Map, Value, json};
use std::collections::HashMap;

/// At most this many different warnings and errors are kept; later different ones are counted
/// in `ungrouped` only.
pub const MAX_GROUPS: usize = 2000;
/// At most this many groups are answered at once; `omitted_groups` says how many more match.
pub const PAGE_GROUPS: usize = 200;
/// The frames of a group's stack that are kept (the first occurrence's).
const MAX_STACK: usize = 8;
/// The characters of a text that are kept.
const MAX_TEXT: usize = 2000;

/// One warning or error from a debugger `error` message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DebuggerError {
    pub warning: bool,
    pub text: String,
    pub file: String,
    pub line: i64,
    pub function: String,
    pub stack: Vec<String>,
}

impl DebuggerError {
    pub fn level(&self) -> &'static str {
        if self.warning { "warning" } else { "error" }
    }
}

/// Reads the data of a debugger `error` message: hour, minute, second, millisecond, source file,
/// source function, source line, error, error description, warning, then the stack size times
/// three and that many file, function, line values.
pub fn parse(data: &[Value]) -> Option<DebuggerError> {
    if data.len() < 11 {
        return None;
    }
    let file = data.get(4)?.as_str().unwrap_or("").to_string();
    let function = data.get(5)?.as_str().unwrap_or("").to_string();
    let line = data.get(6)?.as_i64().unwrap_or(0);
    let error = data.get(7).and_then(Value::as_str).unwrap_or("");
    let detail = data.get(8).and_then(Value::as_str).unwrap_or("");
    let warning = data.get(9).and_then(Value::as_bool).unwrap_or(false);
    let stack_size = data.get(10).and_then(Value::as_i64).unwrap_or(0).max(0) / 3;
    let mut stack = Vec::new();
    for index in 0..stack_size {
        let base = 11 + (index as usize) * 3;
        if base + 2 >= data.len() {
            break;
        }
        stack.push(format!(
            "{}:{} in {}()",
            data[base].as_str().unwrap_or(""),
            data[base + 2].as_i64().unwrap_or(0),
            data[base + 1].as_str().unwrap_or("")
        ));
    }
    if stack.is_empty() && !file.is_empty() {
        stack.push(format!("{file}:{line} in {function}()"));
    }
    Some(DebuggerError {
        warning,
        text: message_text(error, detail),
        file,
        line,
        function,
        stack,
    })
}

/// The text the in-game logger writes too: the error and its description, either alone when the
/// other is empty or the same. An analyzer warning is `UNUSED_VARIABLE: The local variable ...`.
pub fn message_text(error: &str, detail: &str) -> String {
    let text = match (error.is_empty(), detail.is_empty()) {
        (true, _) => detail.to_string(),
        (false, true) => error.to_string(),
        (false, false) if error == detail => error.to_string(),
        (false, false) => format!("{error}: {detail}"),
    };
    text.chars().take(MAX_TEXT).collect()
}

struct Group {
    error: DebuggerError,
    count: u64,
}

/// The warnings and errors one game sent, grouped.
#[derive(Default)]
pub struct ErrorTab {
    groups: Vec<Group>,
    index: HashMap<(bool, String, String, i64), usize>,
    errors: u64,
    warnings: u64,
    ungrouped: u64,
}

impl ErrorTab {
    pub fn push(&mut self, mut error: DebuggerError) {
        if error.warning {
            self.warnings += 1;
        } else {
            self.errors += 1;
        }
        let key = (
            error.warning,
            error.text.clone(),
            error.file.clone(),
            error.line,
        );
        if let Some(&slot) = self.index.get(&key) {
            self.groups[slot].count += 1;
            return;
        }
        if self.groups.len() >= MAX_GROUPS {
            self.ungrouped += 1;
            return;
        }
        error.stack.truncate(MAX_STACK);
        self.index.insert(key, self.groups.len());
        self.groups.push(Group { error, count: 1 });
    }

    /// The counts, and with `groups` the groups that `level` selects (`error`: errors only;
    /// `warning` or `all`: both), in the order they first came.
    pub fn report(&self, level: &str, groups: bool) -> Value {
        let selected = self
            .groups
            .iter()
            .filter(|group| level != "error" || !group.error.warning);
        let group_count = selected.clone().count();
        let mut answer = json!({
            "error_count": self.errors,
            "warning_count": self.warnings,
            "group_count": group_count,
        });
        if groups {
            let page: Vec<Value> = selected.take(PAGE_GROUPS).map(group_json).collect();
            if group_count > page.len() {
                answer["omitted_groups"] = json!(group_count - page.len());
            }
            answer["groups"] = Value::Array(page);
        }
        if self.ungrouped > 0 {
            answer["ungrouped"] = json!(self.ungrouped);
        }
        answer
    }
}

fn group_json(group: &Group) -> Value {
    let error = &group.error;
    let mut entry = Map::new();
    entry.insert("level".into(), json!(error.level()));
    entry.insert("text".into(), json!(error.text));
    entry.insert("count".into(), json!(group.count));
    if !error.file.is_empty() {
        entry.insert("file".into(), json!(error.file));
        entry.insert("line".into(), json!(error.line));
    }
    if !error.function.is_empty() {
        entry.insert("function".into(), json!(error.function));
    }
    if !error.stack.is_empty() {
        entry.insert("stack".into(), json!(error.stack));
    }
    Value::Object(entry)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(
        file: &str,
        function: &str,
        line: i64,
        error: &str,
        detail: &str,
        warning: bool,
    ) -> Vec<Value> {
        vec![
            json!(1),
            json!(2),
            json!(3),
            json!(4),
            json!(file),
            json!(function),
            json!(line),
            json!(error),
            json!(detail),
            json!(warning),
            json!(0),
        ]
    }

    #[test]
    fn an_analyzer_warning_keeps_its_name_its_message_and_its_place() {
        let parsed = parse(&message(
            "res://main.gd",
            "",
            3,
            "UNUSED_VARIABLE",
            "The local variable \"unused_thing\" is declared but never used in the block.",
            true,
        ))
        .expect("parsed");
        assert_eq!(parsed.level(), "warning");
        assert_eq!(
            parsed.text,
            "UNUSED_VARIABLE: The local variable \"unused_thing\" is declared but never used in the block."
        );
        assert_eq!(parsed.file, "res://main.gd");
        assert_eq!(parsed.line, 3);
        assert_eq!(parsed.stack, vec!["res://main.gd:3 in ()".to_string()]);
    }

    #[test]
    fn an_engine_error_keeps_its_script_stack() {
        let mut data = message(
            "scene/main/node.cpp",
            "get_node",
            1994,
            "Method/function failed. Returning: nullptr",
            "Node not found: \"missing\".",
            false,
        );
        data[10] = json!(3);
        data.extend([json!("res://main.gd"), json!("_ready"), json!(4)]);
        let parsed = parse(&data).expect("parsed");
        assert_eq!(parsed.level(), "error");
        assert_eq!(
            parsed.text,
            "Method/function failed. Returning: nullptr: Node not found: \"missing\"."
        );
        assert_eq!(
            parsed.stack,
            vec!["res://main.gd:4 in _ready()".to_string()]
        );
        assert_eq!(message_text("", "only detail"), "only detail");
        assert_eq!(message_text("same", "same"), "same");
        assert!(parse(&data[..10]).is_none());
    }

    #[test]
    fn identical_warnings_are_counted_once_and_levels_filter_the_groups() {
        let mut tab = ErrorTab::default();
        let warning = parse(&message(
            "drivers/image.cpp",
            "f",
            10,
            "Image format BPTC_RGBA not supported by hardware, converting to RGBA8.",
            "",
            true,
        ))
        .unwrap();
        let error = parse(&message(
            "scene/x.cpp",
            "g",
            20,
            "Parameter \"material\" is null.",
            "",
            false,
        ))
        .unwrap();
        for _ in 0..467 {
            tab.push(warning.clone());
        }
        tab.push(error.clone());
        tab.push(error);
        let all = tab.report("all", true);
        assert_eq!(all["warning_count"], 467, "{all}");
        assert_eq!(all["error_count"], 2, "{all}");
        assert_eq!(all["group_count"], 2, "{all}");
        assert_eq!(all["groups"][0]["count"], 467, "{all}");
        assert_eq!(all["groups"][0]["level"], "warning", "{all}");
        assert_eq!(all["groups"][0]["file"], "drivers/image.cpp", "{all}");
        assert_eq!(all["groups"][1]["count"], 2, "{all}");
        let errors = tab.report("error", true);
        assert_eq!(errors["group_count"], 1, "{errors}");
        assert_eq!(errors["groups"][0]["level"], "error", "{errors}");
        assert_eq!(
            errors["warning_count"], 467,
            "the counts stay whole: {errors}"
        );
        let counts = tab.report("warning", false);
        assert!(counts.get("groups").is_none(), "{counts}");
        assert_eq!(counts["group_count"], 2, "{counts}");
    }

    #[test]
    fn groups_beyond_the_cap_are_counted_and_answers_are_paged() {
        let mut tab = ErrorTab::default();
        for line in 0..(MAX_GROUPS as i64 + 5) {
            tab.push(parse(&message("res://a.gd", "", line, "W", "", true)).unwrap());
        }
        let answer = tab.report("all", true);
        assert_eq!(answer["warning_count"], MAX_GROUPS + 5, "{answer}");
        assert_eq!(answer["ungrouped"], 5, "{answer}");
        assert_eq!(answer["group_count"], MAX_GROUPS, "{answer}");
        assert_eq!(answer["groups"].as_array().map(Vec::len), Some(PAGE_GROUPS));
        assert_eq!(
            answer["omitted_groups"],
            MAX_GROUPS - PAGE_GROUPS,
            "{answer}"
        );
    }
}
