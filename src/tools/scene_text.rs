//! Text scenes (`.tscn`) written and changed without an editor: a new scene whose root carries
//! a script, and a script attached to or detached from a node the file declares.
//!
//! Only what these two edits need is read: the section headers and the lines that start
//! outside a string (a string value may span lines, and a line inside it that starts with `[`
//! is not a section). Everything else in the file is kept byte for byte.

use super::authoring::godot_string;
use std::path::Path;

/// A script as an `ext_resource` names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptRef {
    pub res_path: String,
    pub uid: Option<String>,
}

impl ScriptRef {
    /// The script at `res_path`, with the uid its `.uid` file holds when it has one.
    pub fn of_file(file: &Path, res_path: &str) -> Self {
        let mut uid_file = file.as_os_str().to_owned();
        uid_file.push(".uid");
        let uid = std::fs::read_to_string(uid_file)
            .ok()
            .map(|text| text.trim().to_string())
            .filter(|text| {
                text.strip_prefix("uid://").is_some_and(|rest| {
                    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric())
                })
            });
        Self {
            res_path: res_path.to_string(),
            uid,
        }
    }

    fn ext_resource(&self, id: &str) -> String {
        let uid = self
            .uid
            .as_deref()
            .map(|uid| format!(" uid={}", godot_string(uid)))
            .unwrap_or_default();
        format!(
            "[ext_resource type=\"Script\"{uid} path={} id={}]",
            godot_string(&self.res_path),
            godot_string(id)
        )
    }
}

/// The text of a new scene with one root node of `native_type`, named `root_name`, carrying
/// `script` when one is given.
pub fn new_scene(root_name: &str, native_type: &str, script: Option<&ScriptRef>) -> String {
    let node = format!(
        "[node name={} type={}]\n",
        godot_string(root_name),
        godot_string(native_type)
    );
    match script {
        None => format!("[gd_scene format=3]\n\n{node}"),
        Some(script) => {
            let id = "1_script";
            format!(
                "[gd_scene format=3]\n\n{}\n\n{node}script = ExtResource(\"{id}\")\n",
                script.ext_resource(id)
            )
        }
    }
}

/// What [`set_node_script`] changed.
#[derive(Debug, PartialEq, Eq)]
pub struct ScriptEdit {
    pub text: String,
    /// The node's path as the scene names it ("." for the root).
    pub node_path: String,
    /// The node's type, or `instance` for an instanced scene.
    pub node_type: String,
    /// False when the node already had exactly this script (or none, when detaching).
    pub changed: bool,
}

/// `text` with the node at `node_path` given `script`, or its script removed when `script` is
/// `None`. The node must be declared in this file with a type or an instance: a node that only
/// exists inside an instanced scene has no section to carry the script.
pub fn set_node_script(
    text: &str,
    node_path: &str,
    script: Option<&ScriptRef>,
) -> Result<ScriptEdit, String> {
    if !text.starts_with("[gd_scene") {
        return Err("the file is not a text scene: it does not start with [gd_scene".into());
    }
    let starts = line_starts_outside_strings(text);
    let sections: Vec<usize> = starts
        .iter()
        .copied()
        .filter(|&at| text[at..].starts_with('['))
        .collect();
    let section_end = |at: usize| {
        sections
            .iter()
            .copied()
            .find(|&next| next > at)
            .unwrap_or(text.len())
    };
    let wanted = normalize_node_path(node_path);
    let mut target: Option<(usize, Header)> = None;
    let mut found_paths = Vec::new();
    for &at in &sections {
        let header = Header::parse(header_line(text, at))?;
        if header.tag != "node" {
            continue;
        }
        let Some(name) = header.get("name") else {
            return Err("a [node] section has no name".into());
        };
        let path = match header.get("parent") {
            None => ".".to_string(),
            Some(".") => name.to_string(),
            Some(parent) => format!("{parent}/{name}"),
        };
        if path == wanted {
            target = Some((at, header));
            break;
        }
        found_paths.push(path);
    }
    let Some((node_at, header)) = target else {
        return Err(format!(
            "no node at path {wanted:?} is declared in the scene (it has {})",
            found_paths
                .iter()
                .take(12)
                .map(|path| format!("{path:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    };
    let node_type = match (header.get("type"), header.has("instance")) {
        (Some(kind), _) => kind.to_string(),
        (None, true) => "instance".to_string(),
        (None, false) => {
            return Err(format!(
                "the node at {wanted:?} belongs to an instanced scene (its section only overrides values), so its script is set in that scene or in the editor"
            ));
        }
    };

    // The node's current `script = ...` line, if any.
    let body_start = line_end(text, node_at);
    let body_end = section_end(node_at);
    let current = starts
        .iter()
        .copied()
        .filter(|&at| at >= body_start && at < body_end)
        .find(|&at| property_name(&text[at..line_end(text, at)]) == Some("script"))
        .map(|at| {
            let line = text[at..line_end(text, at)].trim_end();
            let value = line.split_once('=').map_or("", |(_, value)| value.trim());
            (at, ext_resource_id(value).map(str::to_string))
        });

    // The ext_resource sections, as (start, id, path).
    let mut ext = Vec::new();
    for &at in &sections {
        let header = Header::parse(header_line(text, at))?;
        if header.tag == "ext_resource"
            && let Some(id) = header.get("id")
        {
            ext.push((at, id.to_string(), header.get("path").map(str::to_string)));
        }
    }

    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut load_steps_delta: i64 = 0;
    let old_id = current.as_ref().and_then(|(_, id)| id.clone());
    match script {
        Some(script) => {
            let existing = ext
                .iter()
                .find(|(_, _, path)| path.as_deref() == Some(script.res_path.as_str()));
            let id = match existing {
                Some((_, id, _)) => id.clone(),
                None => {
                    let mut n = ext.len() + 1;
                    let id = loop {
                        let id = format!("{n}_script");
                        if !ext.iter().any(|(_, other, _)| *other == id) {
                            break id;
                        }
                        n += 1;
                    };
                    let line = script.ext_resource(&id);
                    match ext.last() {
                        Some((at, _, _)) => {
                            let end = line_end(text, *at);
                            edits.push((end, end, format!("{line}\n")));
                        }
                        None => {
                            // Right before the first section after the header.
                            let at = sections.get(1).copied().unwrap_or(text.len());
                            edits.push((at, at, format!("{line}\n\n")));
                        }
                    }
                    load_steps_delta += 1;
                    id
                }
            };
            if old_id.as_deref() == Some(id.as_str()) {
                return Ok(ScriptEdit {
                    text: text.to_string(),
                    node_path: wanted,
                    node_type,
                    changed: false,
                });
            }
            let line = format!("script = ExtResource(\"{id}\")\n");
            match &current {
                Some((at, _)) => edits.push((*at, line_end(text, *at), line)),
                None => edits.push((body_start, body_start, line)),
            }
        }
        None => match &current {
            None => {
                return Ok(ScriptEdit {
                    text: text.to_string(),
                    node_path: wanted,
                    node_type,
                    changed: false,
                });
            }
            Some((at, _)) => edits.push((*at, line_end(text, *at), String::new())),
        },
    }

    // Drop the old script's ext_resource once nothing refers to it.
    if let Some(old_id) = &old_id
        && let Some((at, _, _)) = ext.iter().find(|(_, id, _)| id == old_id)
    {
        let reference = format!("ExtResource(\"{old_id}\")");
        if text.matches(&reference).count() == 1 {
            // A resource alone between blank lines takes one of them along.
            let mut end = line_end(text, *at);
            if text[..*at].ends_with("\n\n") && text[end..].starts_with('\n') {
                end += 1;
            }
            edits.push((*at, end, String::new()));
            load_steps_delta -= 1;
        }
    }

    if load_steps_delta != 0 {
        let header_end = line_end(text, 0);
        if let Some((from, to, steps)) = load_steps(&text[..header_end]) {
            let next = (steps + load_steps_delta).max(1);
            edits.push((from, to, next.to_string()));
        }
    }

    edits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    let mut result = text.to_string();
    for (from, to, replacement) in edits {
        result.replace_range(from..to, &replacement);
    }
    Ok(ScriptEdit {
        text: result,
        node_path: wanted,
        node_type,
        changed: true,
    })
}

/// "." for the root, otherwise the path without a leading "./" or trailing "/".
fn normalize_node_path(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_prefix("./").unwrap_or(trimmed);
    if trimmed.is_empty() || trimmed == "." {
        ".".to_string()
    } else {
        trimmed.to_string()
    }
}

/// The byte offsets of every line that starts outside a string literal.
fn line_starts_outside_strings(text: &str) -> Vec<usize> {
    let mut starts = vec![0];
    let mut in_string = false;
    let mut escaped = false;
    for (at, c) in text.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
        }
        if c == '\n' && !in_string && at + 1 < text.len() {
            starts.push(at + 1);
        }
    }
    starts
}

/// The offset just past the line that starts at `at`, its line break included.
fn line_end(text: &str, at: usize) -> usize {
    text[at..].find('\n').map_or(text.len(), |end| at + end + 1)
}

fn header_line(text: &str, at: usize) -> &str {
    text[at..line_end(text, at)].trim_end()
}

/// The property a body line sets (`name = value`), if it is one.
fn property_name(line: &str) -> Option<&str> {
    let (name, _) = line.split_once('=')?;
    let name = name.trim();
    (!name.is_empty() && !name.contains(char::is_whitespace)).then_some(name)
}

/// The id of an `ExtResource("id")` value.
fn ext_resource_id(value: &str) -> Option<&str> {
    value
        .strip_prefix("ExtResource(\"")?
        .strip_suffix("\")")
        .filter(|id| !id.contains('"'))
}

/// The `load_steps` number of a `[gd_scene ...]` header, with the byte range of its digits.
fn load_steps(header: &str) -> Option<(usize, usize, i64)> {
    let key = " load_steps=";
    let from = header.find(key)? + key.len();
    let len = header[from..]
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(header.len() - from);
    let steps = header[from..from + len].parse().ok()?;
    Some((from, from + len, steps))
}

/// A section header: its tag and its `key=value` attributes, string values decoded.
struct Header {
    tag: String,
    attributes: Vec<(String, String)>,
}

impl Header {
    fn parse(line: &str) -> Result<Self, String> {
        let malformed = || format!("cannot read the section header {line:?}");
        let inner = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .ok_or_else(malformed)?;
        let chars: Vec<char> = inner.chars().collect();
        let mut i = 0;
        let word = |i: &mut usize| {
            let start = *i;
            while *i < chars.len() && (chars[*i].is_alphanumeric() || chars[*i] == '_') {
                *i += 1;
            }
            chars[start..*i].iter().collect::<String>()
        };
        let tag = word(&mut i);
        if tag.is_empty() {
            return Err(malformed());
        }
        let mut attributes = Vec::new();
        loop {
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            if i >= chars.len() {
                break;
            }
            let key = word(&mut i);
            if key.is_empty() || chars.get(i) != Some(&'=') {
                return Err(malformed());
            }
            i += 1;
            let value = if chars.get(i) == Some(&'"') {
                i += 1;
                let mut value = String::new();
                loop {
                    let Some(&c) = chars.get(i) else {
                        return Err(malformed());
                    };
                    i += 1;
                    match c {
                        '"' => break,
                        '\\' => {
                            let Some(&next) = chars.get(i) else {
                                return Err(malformed());
                            };
                            i += 1;
                            match next {
                                'n' => value.push('\n'),
                                't' => value.push('\t'),
                                'r' => value.push('\r'),
                                'u' => {
                                    let hex: String = chars.iter().skip(i).take(4).collect();
                                    let code =
                                        u32::from_str_radix(&hex, 16).map_err(|_| malformed())?;
                                    value.push(char::from_u32(code).ok_or_else(malformed)?);
                                    i += 4;
                                }
                                other => value.push(other),
                            }
                        }
                        other => value.push(other),
                    }
                }
                value
            } else {
                // A bare value such as 3 or ExtResource("1"): up to a space outside parentheses.
                let start = i;
                let mut depth = 0usize;
                let mut quoted = false;
                while i < chars.len() {
                    let c = chars[i];
                    if quoted {
                        if c == '\\' {
                            i += 1;
                        } else if c == '"' {
                            quoted = false;
                        }
                    } else if c == '"' {
                        quoted = true;
                    } else if c == '(' {
                        depth += 1;
                    } else if c == ')' {
                        depth = depth.saturating_sub(1);
                    } else if c.is_whitespace() && depth == 0 {
                        break;
                    }
                    i += 1;
                }
                chars[start..i.min(chars.len())].iter().collect()
            };
            attributes.push((key, value));
        }
        Ok(Self { tag, attributes })
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(path: &str, uid: Option<&str>) -> ScriptRef {
        ScriptRef {
            res_path: path.into(),
            uid: uid.map(str::to_string),
        }
    }

    #[test]
    fn a_new_scene_names_its_root_script_as_an_ext_resource() {
        assert_eq!(
            new_scene(
                "Shot",
                "Node",
                Some(&script("res://shot.gd", Some("uid://abc12")))
            ),
            "[gd_scene format=3]\n\n[ext_resource type=\"Script\" uid=\"uid://abc12\" path=\"res://shot.gd\" id=\"1_script\"]\n\n[node name=\"Shot\" type=\"Node\"]\nscript = ExtResource(\"1_script\")\n"
        );
        assert_eq!(
            new_scene("R", "Node2D", None),
            "[gd_scene format=3]\n\n[node name=\"R\" type=\"Node2D\"]\n"
        );
    }

    #[test]
    fn attaches_a_script_to_the_root_of_a_scene_without_resources() {
        let edit = set_node_script(
            "[gd_scene format=3]\n\n[node name=\"Root\" type=\"Node\"]\n",
            ".",
            Some(&script("res://a.gd", None)),
        )
        .expect("edit");
        assert!(edit.changed);
        assert_eq!(edit.node_type, "Node");
        assert_eq!(
            edit.text,
            "[gd_scene format=3]\n\n[ext_resource type=\"Script\" path=\"res://a.gd\" id=\"1_script\"]\n\n[node name=\"Root\" type=\"Node\"]\nscript = ExtResource(\"1_script\")\n"
        );
    }

    #[test]
    fn replaces_a_child_script_and_drops_the_unused_resource() {
        let text = "[gd_scene load_steps=3 format=3 uid=\"uid://s\"]\n\n[ext_resource type=\"Script\" path=\"res://old.gd\" id=\"1_old\"]\n[ext_resource type=\"Texture2D\" path=\"res://i.png\" id=\"2_tex\"]\n\n[node name=\"Root\" type=\"Node2D\"]\ntext = \"line\n[node name=\\\"Fake\\\"]\"\n\n[node name=\"Kid\" type=\"Sprite2D\" parent=\".\"]\nscript = ExtResource(\"1_old\")\ntexture = ExtResource(\"2_tex\")\n";
        let edit = set_node_script(text, "Kid", Some(&script("res://new.gd", None))).expect("edit");
        assert_eq!(
            edit.text,
            "[gd_scene load_steps=3 format=3 uid=\"uid://s\"]\n\n[ext_resource type=\"Texture2D\" path=\"res://i.png\" id=\"2_tex\"]\n[ext_resource type=\"Script\" path=\"res://new.gd\" id=\"3_script\"]\n\n[node name=\"Root\" type=\"Node2D\"]\ntext = \"line\n[node name=\\\"Fake\\\"]\"\n\n[node name=\"Kid\" type=\"Sprite2D\" parent=\".\"]\nscript = ExtResource(\"3_script\")\ntexture = ExtResource(\"2_tex\")\n"
        );
        // A line inside a string is not a node.
        assert!(set_node_script(text, "Fake", None).is_err());
    }

    #[test]
    fn detaches_and_reuses_and_refuses() {
        let text = "[gd_scene load_steps=2 format=3]\n\n[ext_resource type=\"Script\" path=\"res://a.gd\" id=\"1\"]\n\n[node name=\"Root\" type=\"Node\"]\nscript = ExtResource(\"1\")\n\n[node name=\"Inst\" parent=\".\" instance=ExtResource(\"9\")]\n\n[node name=\"Deep\" parent=\"Inst\"]\nvisible = false\n";
        let same = set_node_script(text, ".", Some(&script("res://a.gd", None))).expect("same");
        assert!(!same.changed);
        assert_eq!(same.text, text);

        let detached = set_node_script(text, "./", None).expect("detach");
        assert_eq!(
            detached.text,
            "[gd_scene load_steps=1 format=3]\n\n[node name=\"Root\" type=\"Node\"]\n\n[node name=\"Inst\" parent=\".\" instance=ExtResource(\"9\")]\n\n[node name=\"Deep\" parent=\"Inst\"]\nvisible = false\n"
        );

        let instance = set_node_script(text, "Inst", Some(&script("res://a.gd", None)))
            .expect("instance root");
        assert_eq!(instance.node_type, "instance");
        assert!(
            instance
                .text
                .contains("instance=ExtResource(\"9\")]\nscript = ExtResource(\"1\")\n")
        );

        let deep = set_node_script(text, "Inst/Deep", None).expect_err("override");
        assert!(deep.contains("instanced scene"), "{deep}");
        let missing = set_node_script(text, "Nope", None).expect_err("missing");
        assert!(missing.contains("\"Inst/Deep\""), "{missing}");
        assert!(set_node_script("RSRC", ".", None).is_err());
    }

    #[test]
    fn reads_the_uid_file_next_to_a_script() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("a.gd");
        std::fs::write(&file, "extends Node\n").expect("script");
        assert_eq!(ScriptRef::of_file(&file, "res://a.gd").uid, None);
        std::fs::write(dir.path().join("a.gd.uid"), "uid://b7x2\n").expect("uid");
        assert_eq!(
            ScriptRef::of_file(&file, "res://a.gd").uid.as_deref(),
            Some("uid://b7x2")
        );
        std::fs::write(dir.path().join("a.gd.uid"), "uid://\"x\n").expect("bad uid");
        assert_eq!(ScriptRef::of_file(&file, "res://a.gd").uid, None);
    }
}
