//! Import parameters: the `[params]` section of a file's `.import` sidecar, as the editor's
//! Import dock shows and stores it.
//!
//! The sidecar is read and written by Godot's own `ConfigFile`, through the addon's
//! `editor/import_ops.gd`. With the editor holding the project, the bridge edits it and reimports
//! the file through the editor's file system, so the Import dock and the loaded resource follow.
//! Without it, the same script runs in a throw-away project and `godot --headless --import`
//! reimports. The importer rewrites the sidecar with the options it has, so a name it does not
//! know is gone afterwards and is reported.
//!
//! The importer itself can change too, as the Import dock's "Import As" does: a PNG strip becomes a
//! Texture3D with the `3d_texture` importer. Godot replaces an importer name it does not have
//! with the file type's default one, so the name is checked against the built-in importers of
//! the file type first, and the importer the reimport used is checked after. Which importers the
//! project's plugins add is not known before the reimport, and by then Godot has written default
//! options over the file's own: the former sidecar is put back and imported again.
//!
//! Several files at once (`paths`, or a folder or a pattern as `path`) are handled in `batch`:
//! the same change on every matched file, one reimport, and a compact answer.

mod batch;

use super::export::{editor_has_project, exit_text, import_report, is_option_key, readable};
use super::{ToolManager, bridge_error_result, str_arg};
use crate::paths::{res_display, resolve_in_project};
use crate::protocol::{Tool, ToolResult};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const GET: &str = "godot_get_import_params";
pub const SET: &str = "godot_set_import_params";

const MAX_PARAMS: usize = 128;
const MAX_VALUE_CHARS: usize = 4096;
const DEFAULT_TIMEOUT_SECONDS: u64 = 300;
const MAX_IMPORTER_CHARS: usize = 64;

/// Source extensions of the image importers.
const IMAGES: &[&str] = &[
    "bmp", "dds", "exr", "hdr", "jpeg", "jpg", "ktx", "ktx2", "png", "svg", "tga", "webp",
];
const SCENES: &[&str] = &["blend", "dae", "fbx", "glb", "gltf", "obj"];
const FONTS: &[&str] = &["otc", "otf", "pfb", "pfm", "ttc", "ttf", "woff", "woff2"];

/// Godot's built-in importers: name, the source extensions it imports, the resource it makes.
/// `keep` and `skip` (the dock's "Keep File" and "Skip") take any file.
const IMPORTERS: &[(&str, &[&str], &str)] = &[
    ("texture", IMAGES, "Texture2D"),
    ("2d_array_texture", IMAGES, "Texture2DArray"),
    ("cubemap_texture", IMAGES, "Cubemap"),
    ("cubemap_array_texture", IMAGES, "CubemapArray"),
    ("3d_texture", IMAGES, "Texture3D"),
    ("texture_atlas", IMAGES, "AtlasTexture"),
    ("streamed_texture_2d", IMAGES, "StreamedTexture2D"),
    ("bitmap", IMAGES, "BitMap"),
    ("image", IMAGES, "Image"),
    ("font_data_image", IMAGES, "FontFile"),
    ("svg", &["svg"], "DPITexture"),
    ("font_data_dynamic", FONTS, "FontFile"),
    ("font_data_bmfont", &["fnt", "font"], "FontFile"),
    ("wav", &["wav"], "AudioStreamWAV"),
    ("mp3", &["mp3"], "AudioStreamMP3"),
    ("oggvorbisstr", &["ogg"], "AudioStreamOggVorbis"),
    ("scene", SCENES, "PackedScene"),
    ("animation_library", SCENES, "AnimationLibrary"),
    ("wavefront_obj", &["obj"], "Mesh"),
    ("csv_translation", &["csv"], "Translation"),
    ("glsl", &["glsl"], "RDShaderFile"),
];

pub fn catalog() -> Vec<Tool> {
    let project_path = json!({
        "type": "string",
        "description": "Default: editor's, else server's project."
    });
    let path = json!({
        "type": "string",
        "description": "The imported file (not its .import), res:// or project-relative."
    });
    vec![
        super::tool(
            GET,
            "Reads a file's import parameters ([params] of its .import): importer, type (imported class), params, and each option's Godot type in types; non-JSON values in Godot's text form. Refused for a file with no .import yet: import it with godot_resave_resources first.",
            json!({ "path": path, "project_path": project_path }),
            &["path"],
        ).read_only(),
        super::tool(
            SET,
            "Changes a file's import parameters (with importer, also the dock's \"Import As\") and reimports it. copy_from's parameters (same importer only) are copied first, then params. Options keep their type; strings such as \"Vector2(1, 1)\" are parsed. Uses the editor when it holds the project, else headless (waits for running godot_run_script calls). ignored_options: names the importer dropped (typo or other importer's); new_options: names new to the file. A new importer starts from its defaults; the answer gives importer, previous_importer and type. Refused for a file with no .import yet: run godot_resave_resources first. Batch (paths, or a folder or pattern as path): the same change on every matched imported file, one reimport, and counts, failures and changed_paths instead of params; refused when nothing matches, a matched file has no .import, or the files have different importers and importer is not given.",
            json!({
                "path": {"type": "string", "description": "The imported file (not its .import), res:// or project-relative. A folder or a pattern (* and ? in a name, ** for any folders) makes it a batch."},
                "paths": {"type": "array", "items": {"type": "string"}, "maxItems": batch::MAX_ENTRIES, "description": "Batch: files, folders or patterns such as res://art/**/*.png."},
                "params": {
                    "type": "object",
                    "description": "By .import name: string, number or boolean, such as {\"compress/mode\": 2}.",
                    "additionalProperties": {"type": ["string", "number", "boolean"]}
                },
                "importer": {"type": "string", "description": "Images: texture, 2d_array_texture, cubemap_texture, cubemap_array_texture, 3d_texture, texture_atlas, bitmap, image, font_data_image. Scenes: scene, animation_library. Any file: keep, skip. Omit to keep the current one."},
                "copy_from": {"type": "string", "description": "Imported file whose parameters are copied first."},
                "reimport": {"type": "boolean", "description": "Default true; false only edits the .import."},
                "timeout_seconds": {"type": "integer", "minimum": 1, "maximum": 3600, "description": "Headless import limit. Default 300."},
                "project_path": project_path
            }),
            &[],
        ).destructive_idempotent(),
    ]
}

pub async fn call(tools: &ToolManager, name: &str, args: Value) -> ToolResult {
    if name == GET {
        get(tools, &args).await
    } else {
        set(tools, &args).await
    }
}

/// The imported file and its sidecar, both inside the project.
struct Imported {
    source: PathBuf,
    sidecar: PathBuf,
    res: String,
}

async fn get(tools: &ToolManager, args: &Value) -> ToolResult {
    let project = match tools.resolve_project(args).await {
        Ok(project) => project.dir,
        Err(result) => return result,
    };
    let file = match imported(&project, str_arg(args, "path").unwrap_or_default(), "path") {
        Ok(file) => file,
        Err(result) => return result,
    };
    let (answer, source) = if editor_has_project(tools, &project).await {
        match tools
            .bridge
            .send_command("import_params", json!({"action": "get", "path": file.res}))
            .await
        {
            Ok(answer) => (answer, "editor"),
            Err(error) => return bridge_error_result(&error),
        }
    } else {
        let request = json!({"action": "get", "file": slashes(&file.sidecar)});
        match tools.cli.import_params(&request).await {
            Ok(answer) => (answer, "headless"),
            Err(error) => return godot_failed(&error),
        }
    };
    if let Some(result) = refusal(&answer, &project) {
        return result;
    }
    let mut report = json!({"path": file.res, "source": source});
    for key in ["importer", "type", "params", "types"] {
        report[key] = answer.get(key).cloned().unwrap_or(Value::Null);
    }
    ToolResult::text(serde_json::to_string_pretty(&report).unwrap_or_default())
}

async fn set(tools: &ToolManager, args: &Value) -> ToolResult {
    let params = match requested_params(args) {
        Ok(params) => params,
        Err(problem) => {
            return ToolResult::error(
                problem,
                &["Fix the parameter the message names; the shapes are in the tool's inputSchema"],
            );
        }
    };
    if params.is_empty()
        && ["copy_from", "importer"]
            .iter()
            .all(|key| str_arg(args, key).is_none_or(|value| value.trim().is_empty()))
    {
        return nothing_to_change();
    }
    let project = match tools.resolve_project(args).await {
        Ok(project) => project.dir,
        Err(result) => return result,
    };
    let path = str_arg(args, "path").unwrap_or_default();
    if args.get("paths").is_some_and(|paths| !paths.is_null())
        || batch::names_several(&project, path)
    {
        return batch::set_many(tools, args, &project, params).await;
    }
    if path.trim().is_empty() {
        return ToolResult::error(
            "Pass path (one imported file) or paths (files, folders or patterns)",
            &[
                "Pass path, such as res://assets/sky.png, or paths, such as [\"res://art/**/*.png\"]",
            ],
        );
    }
    let file = match imported(&project, path, "path") {
        Ok(file) => file,
        Err(result) => return result,
    };
    let copy_from = match str_arg(args, "copy_from").filter(|path| !path.trim().is_empty()) {
        None => None,
        Some(path) => match imported(&project, path, "copy_from") {
            Ok(other) if other.source == file.source => {
                return ToolResult::error(
                    format!("copy_from names {} itself", file.res),
                    &["Pass another imported file as copy_from, or drop it"],
                );
            }
            Ok(other) => Some(other),
            Err(result) => return result,
        },
    };
    let importer = match str_arg(args, "importer").map(str::trim) {
        None | Some("") => None,
        Some(name) => match check_importer(name, &file.source) {
            Ok(()) => Some(name.to_string()),
            Err(problem) => {
                return ToolResult::error(
                    format!("{problem}; nothing was changed"),
                    &[
                        "Pass one of the importers the message lists, as the Import dock's \"Import As\" names them",
                        "Omit importer to keep the file's current one",
                    ],
                );
            }
        },
    };
    let wants_reimport = wants_reimport(args);
    let former = match former_settings(&file) {
        Ok(former) => former,
        Err(result) => return result,
    };

    let through_editor = editor_has_project(tools, &project).await;
    let mut report = if through_editor {
        let mut command = json!({
            "action": "set", "path": file.res, "params": params, "reimport": wants_reimport
        });
        if let Some(other) = &copy_from {
            command["copy_from"] = json!(other.res);
        }
        if let Some(name) = &importer {
            command["importer"] = json!(name);
        }
        let bridge = tools.bridge.clone().with_timeout(Duration::from_secs(90));
        let answer = match bridge.send_command("import_params", command).await {
            Ok(answer) => answer,
            Err(error) => return bridge_error_result(&error),
        };
        if let Some(result) = refusal(&answer, &project) {
            return result;
        }
        let mut report = changes(&answer);
        report["source"] = json!("editor");
        report["reimported"] = answer.get("reimported").cloned().unwrap_or(json!(false));
        report["after"] = answer.get("after").cloned().unwrap_or(Value::Null);
        if answer.get("replaced_loaded") == Some(&json!(true)) {
            report["note"] = json!(
                "The editor had the file loaded as the old type; it now loads the new one, and an open scene that holds the old resource keeps it until the scene is reopened"
            );
        }
        report
    } else {
        let mut request =
            json!({"action": "set", "file": slashes(&file.sidecar), "params": params});
        if let Some(other) = &copy_from {
            request["copy_from"] = json!(slashes(&other.sidecar));
        }
        if let Some(name) = &importer {
            request["importer"] = json!(name);
        }
        let written_before = modified(&file.sidecar);
        let answer = match tools.cli.import_params(&request).await {
            Ok(answer) => answer,
            Err(error) => return godot_failed(&error),
        };
        if let Some(result) = refusal(&answer, &project) {
            return result;
        }
        let mut report = changes(&answer);
        report["source"] = json!("headless");
        let changed = report["importer_changed"] == json!(true)
            || report["changed"]
                .as_array()
                .is_some_and(|changed| !changed.is_empty());
        if wants_reimport && changed {
            if let Some(before) = written_before {
                newer_than(&file.sidecar, before);
            }
            let limit = import_limit(args);
            // The import rewrites .godot: it waits for the script runs working in the project.
            let alone = tools.gates.exclusive(&project).await;
            let run = match tools.cli.import_project_within(&project, limit).await {
                Ok(run) => readable(run),
                Err(error) => return godot_failed(&error),
            };
            drop(alone);
            report["import"] = import_report(&run);
            report["reimported"] = json!(!run.timed_out && run.exit_code == Some(0));
            if run.timed_out || run.exit_code != Some(0) {
                let what = if run.timed_out {
                    format!("did not finish within {}s", limit.as_secs())
                } else {
                    format!("failed (exit code {})", exit_text(run.exit_code))
                };
                report["path"] = json!(file.res);
                return ToolResult::error(
                    format!(
                        "The parameters of {} were stored, but the import {what}\n\nDetails:\n{}",
                        file.res,
                        serde_json::to_string_pretty(&report).unwrap_or_default()
                    ),
                    &[
                        "Read the import errors and log in the details and fix what they name; godot_resave_resources imports again",
                        "Raise timeout_seconds for a large project",
                    ],
                );
            }
        } else {
            report["reimported"] = json!(false);
        }
        let after = json!({"action": "get", "file": slashes(&file.sidecar)});
        report["after"] = match tools.cli.import_params(&after).await {
            Ok(answer) if answer.get("error").is_none() => answer,
            Ok(_) | Err(_) => Value::Null,
        };
        report
    };

    report["path"] = json!(file.res);
    if let Some(other) = &copy_from {
        report["copy_from"] = json!(other.res);
    }
    report["type"] = report["after"].get("type").cloned().unwrap_or(Value::Null);
    if report["reimported"] == json!(true)
        && let Some(stored) = str_arg(&report, "importer")
        && let Some(used) = replaced_importer(stored, &report["after"])
    {
        let restore = Restore {
            tools,
            args,
            project: &project,
            through_editor,
            missing: stored,
        };
        let kept = restore.run(&[(&file, &former)]).await.concat();
        return ToolResult::error(
            format!(
                "Godot has no {stored} importer for {}, so the reimport imported it with {used}; {kept}",
                file.res
            ),
            &[
                &format!(
                    "Pass an importer Godot has for this file: {}",
                    offered(&file.source)
                ),
                PLUGIN_IMPORTER,
            ],
        );
    }
    // A reimport rewrites the sidecar with the importer's own options only.
    let ignored: Vec<String> = match report["after"].get("params") {
        Some(Value::Object(stored)) if report["reimported"] == json!(true) => params
            .keys()
            .filter(|key| !stored.contains_key(*key))
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    if !ignored.is_empty() {
        report["warning"] = json!(format!(
            "The {} importer has no option named {}, so the reimport dropped it; godot_get_import_params lists the options it has",
            report["importer"].as_str().unwrap_or("file's"),
            ignored.join(", ")
        ));
    }
    report["ignored_options"] = json!(ignored);
    if report["reimported"] != json!(true) && report.get("import").is_none() {
        report["note"] = json!(if wants_reimport {
            "Nothing changed, so the file was not reimported"
        } else {
            "reimport false: the editor reimports the file on its next scan; godot_resave_resources does it now"
        });
    }
    ToolResult::text(serde_json::to_string_pretty(&report).unwrap_or_default())
}

const PLUGIN_IMPORTER: &str =
    "An importer from an editor plugin works only while that plugin is enabled in the project";

/// The importer Godot used instead of `stored`, the one the sidecar named before the reimport:
/// for a name it does not have, Godot takes the file type's default importer. A sidecar without a
/// name leaves the choice to Godot.
fn replaced_importer<'a>(stored: &str, after: &'a Value) -> Option<&'a str> {
    str_arg(after, "importer").filter(|used| !stored.is_empty() && *used != stored)
}

/// The file's `.import` as it is before the change.
fn former_settings(file: &Imported) -> Result<Vec<u8>, ToolResult> {
    std::fs::read(&file.sidecar).map_err(|error| {
        ToolResult::error(
            format!(
                "Could not read {}.import: {error}; nothing was changed",
                file.res
            ),
            &["Check that the .import file is readable, then call again"],
        )
    })
}

/// The importer the text of a `.import` file names, or "".
fn importer_in(sidecar: &str) -> &str {
    let mut in_remap = false;
    for line in sidecar.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_remap = line == "[remap]";
        } else if in_remap && let Some(value) = line.strip_prefix("importer=") {
            return value.trim().trim_matches('"');
        }
    }
    ""
}

/// Puts former `.import` files back after Godot replaced the importer `missing` and wrote that
/// other importer's default options over the files' own.
struct Restore<'a> {
    tools: &'a ToolManager,
    args: &'a Value,
    project: &'a Path,
    through_editor: bool,
    missing: &'a str,
}

impl Restore<'_> {
    /// Writes every former sidecar back and imports the files again. Answers what became of each
    /// file's settings, as the end of a sentence.
    async fn run(&self, files: &[(&Imported, &[u8])]) -> Vec<String> {
        let mut again = Vec::new();
        let written: Vec<Option<String>> = files
            .iter()
            .map(|(file, former)| {
                let replaced = modified(&file.sidecar);
                if let Err(error) = std::fs::write(&file.sidecar, former) {
                    return Some(format!(
                        "its former settings could not be written back to {}.import: {error}",
                        file.res
                    ));
                }
                if let Some(replaced) = replaced {
                    newer_than(&file.sidecar, replaced);
                }
                // Importing would only replace the settings once more.
                if importer_in(&String::from_utf8_lossy(former)) == self.missing {
                    return Some(format!(
                        "its former settings were put back, but they name the {} importer too: the next import replaces them unless the editor plugin that has this importer is enabled first",
                        self.missing
                    ));
                }
                again.push(*file);
                None
            })
            .collect();
        let imported = if again.is_empty() {
            Ok(())
        } else {
            self.import(&again).await
        };
        let rest = match imported {
            Ok(()) => "its former settings were put back and it was imported again".to_string(),
            Err(problem) => format!(
                "its former settings were put back, but importing it again failed: {problem}; run godot_resave_resources"
            ),
        };
        written
            .into_iter()
            .map(|note| note.unwrap_or_else(|| rest.clone()))
            .collect()
    }

    async fn import(&self, files: &[&Imported]) -> Result<(), String> {
        let limit = import_limit(self.args);
        if self.through_editor {
            let paths: Vec<&str> = files.iter().map(|file| file.res.as_str()).collect();
            let bridge = self.tools.bridge.clone().with_timeout(limit);
            let answer = bridge
                .send_command("resave_resources", json!({"paths": paths}))
                .await
                .map_err(|error| error.to_string())?;
            return match answer.get("timed_out") {
                Some(Value::Bool(true)) => Err("the editor did not finish in time".into()),
                _ => Ok(()),
            };
        }
        let alone = self.tools.gates.exclusive(self.project).await;
        let run = self
            .tools
            .cli
            .import_project_within(self.project, limit)
            .await
            .map_err(|error| error.to_string())?;
        drop(alone);
        if run.timed_out {
            Err(format!("it did not finish within {}s", limit.as_secs()))
        } else if run.exit_code != Some(0) {
            Err(format!("exit code {}", exit_text(run.exit_code)))
        } else {
            Ok(())
        }
    }
}

fn nothing_to_change() -> ToolResult {
    ToolResult::error(
        "Nothing to change: pass params, importer, copy_from or a mix",
        &[
            "Pass params, such as {\"compress/mode\": 2}",
            "Pass importer to import the file as another resource, such as 3d_texture",
            "Or pass copy_from: another imported file whose parameters to copy",
        ],
    )
}

fn wants_reimport(args: &Value) -> bool {
    args.get("reimport")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// How long a headless import may take.
fn import_limit(args: &Value) -> Duration {
    Duration::from_secs(
        args.get("timeout_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TIMEOUT_SECONDS),
    )
}

/// The report fields every set answer carries.
fn changes(answer: &Value) -> Value {
    json!({
        "importer": answer.get("importer").cloned().unwrap_or(Value::Null),
        "previous_importer": answer.get("previous_importer").cloned().unwrap_or(Value::Null),
        "importer_changed": answer.get("importer_changed").cloned().unwrap_or(json!(false)),
        "changed": answer.get("changed").cloned().unwrap_or(json!([])),
        "new_options": answer.get("new_options").cloned().unwrap_or(json!([])),
        "copied": answer.get("copied").cloned().unwrap_or(json!(0)),
    })
}

/// The options of a set call, checked: names a `.import` file can hold, plain values.
fn requested_params(args: &Value) -> Result<Map<String, Value>, String> {
    let Some(params) = args.get("params").filter(|value| !value.is_null()) else {
        return Ok(Map::new());
    };
    let Some(params) = params.as_object() else {
        return Err("params must be an object of option names and values".into());
    };
    if params.len() > MAX_PARAMS {
        return Err(format!("at most {MAX_PARAMS} params per call"));
    }
    for (key, value) in params {
        if !is_option_key(key) {
            return Err(format!(
                "option name {key:?} is not one an importer uses: letters, digits and _ / . - @ only, like compress/mode"
            ));
        }
        if !(value.is_string() || value.is_number() || value.is_boolean()) {
            return Err(format!(
                "option {key} must be a string, number or boolean; copy a Dictionary or Array option with copy_from"
            ));
        }
        if value
            .as_str()
            .is_some_and(|text| text.chars().count() > MAX_VALUE_CHARS)
        {
            return Err(format!(
                "option {key} is longer than {MAX_VALUE_CHARS} characters"
            ));
        }
    }
    Ok(params.clone())
}

/// Checks an importer name for `source`: a name of Godot's built-in importers must import the
/// file's extension. Another name (an editor plugin's importer) is let through; the importer the
/// reimport used is checked afterwards.
fn check_importer(name: &str, source: &Path) -> Result<(), String> {
    if name.is_empty()
        || name.chars().count() > MAX_IMPORTER_CHARS
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(format!(
            "importer {name:?} is not an importer name: letters, digits and _ only, like 3d_texture"
        ));
    }
    if name == "keep" || name == "skip" {
        return Ok(());
    }
    let extension = extension_of(source);
    match IMPORTERS.iter().find(|(known, _, _)| *known == name) {
        Some((_, extensions, _)) if !extensions.contains(&extension.as_str()) => Err(format!(
            "The {name} importer does not import .{extension} files; Godot offers {} for them",
            offered(source)
        )),
        _ => Ok(()),
    }
}

/// The built-in importers Godot offers for `source`, with what each makes.
fn offered(source: &Path) -> String {
    let extension = extension_of(source);
    let mut names: Vec<String> = IMPORTERS
        .iter()
        .filter(|(_, extensions, _)| extensions.contains(&extension.as_str()))
        .map(|(name, _, makes)| format!("{name} ({makes})"))
        .collect();
    names.push("keep".into());
    names.push("skip".into());
    names.join(", ")
}

fn extension_of(source: &Path) -> String {
    source
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Resolves an imported file of the project and checks that its `.import` sidecar exists.
fn imported(project: &Path, requested: &str, field: &str) -> Result<Imported, ToolResult> {
    let fix = [format!(
        "Pass {field}: an imported file inside the project, such as res://assets/sky.png"
    )];
    let fix: Vec<&str> = fix.iter().map(String::as_str).collect();
    let source = resolve_in_project(project, requested)
        .map_err(|problem| ToolResult::error(problem, &fix))?;
    let res = res_display(project, &source);
    if source
        .extension()
        .is_some_and(|extension| extension == "import")
    {
        return Err(ToolResult::error(
            format!("{field} {res} is a .import sidecar; name the file it imports"),
            &[&format!(
                "Pass {}",
                res.strip_suffix(".import").unwrap_or(&res)
            )],
        ));
    }
    if !source.is_file() {
        return Err(ToolResult::error(
            format!("{field} {res} is not a file of the project"),
            &fix,
        ));
    }
    let mut name = source.file_name().unwrap_or_default().to_os_string();
    name.push(".import");
    let sidecar = source.with_file_name(name);
    if !sidecar.is_file() {
        return Err(ToolResult::error(
            format!(
                "{res} has no .import file yet, so it has no import parameters: Godot has not imported it"
            ),
            &[
                &format!(
                    "Import it first with godot_resave_resources (paths: [\"{res}\"]), then call again"
                ),
                "A file Godot does not import (a script, a scene, a .tres) has no import parameters",
            ],
        ));
    }
    Ok(Imported {
        source,
        sidecar,
        res,
    })
}

/// The tool error for an answer that carries an error code; `None` for an answer to use.
fn refusal(answer: &Value, project: &Path) -> Option<ToolResult> {
    let (message, fixes) = refusal_parts(answer, project)?;
    Some(ToolResult::error(message, fixes))
}

/// The message and the recovery steps of an answer that carries an error code.
fn refusal_parts(answer: &Value, project: &Path) -> Option<(String, &'static [&'static str])> {
    let code = str_arg(answer, "error")?;
    let file = str_arg(answer, "file")
        .map(|file| res_display(project, Path::new(file)))
        .unwrap_or_default();
    Some(match code {
        "TYPE" => (
            format!(
                "Option {} holds a {} (now {}); a value of another type is not stored, and nothing was changed",
                str_arg(answer, "option").unwrap_or("?"),
                str_arg(answer, "expected").unwrap_or("value of another type"),
                answer
                    .get("current")
                    .map(Value::to_string)
                    .unwrap_or_default()
            ),
            &["Send a value of the type the option has (godot_get_import_params lists the types)"],
        ),
        "IMPORTER" => (
            format!(
                "copy_from is imported by the {} importer and the file by the {} importer, so their parameters do not match; nothing was changed",
                str_arg(answer, "source_importer").unwrap_or("?"),
                str_arg(answer, "importer").unwrap_or("?")
            ),
            &["Copy from a file of the same kind (a texture from a texture)"],
        ),
        "NO_IMPORT" => (
            format!(
                "{} has no .import file yet",
                str_arg(answer, "path").unwrap_or("The file")
            ),
            &["Import it first with godot_resave_resources, then call again"],
        ),
        _ => (
            format!(
                "Godot could not use {file}: {}",
                str_arg(answer, "message").unwrap_or(code)
            ),
            &[
                "Check that the .import file is readable and writable; godot_resave_resources rewrites a damaged one",
            ],
        ),
    })
}

fn godot_failed(error: &crate::error::McpError) -> ToolResult {
    ToolResult::error(
        error.to_string(),
        &["Verify GODOT_PATH points to a working Godot editor executable"],
    )
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
}

/// Godot's file system cache keeps a `.import` file's modification time in whole seconds and
/// reimports only when it differs, so an edit within the second of the last import would be
/// missed. Such a file is dated one second after `before`.
fn newer_than(path: &Path, before: SystemTime) {
    let seconds = |time: SystemTime| {
        time.duration_since(SystemTime::UNIX_EPOCH)
            .map(|since| since.as_secs())
            .unwrap_or_default()
    };
    let Some(now) = modified(path) else {
        return;
    };
    if seconds(now) > seconds(before) {
        return;
    }
    let later = before + Duration::from_secs(1);
    let dated = std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(later));
    if let Err(error) = dated {
        tracing::warn!(
            "could not date {} for the reimport: {error}",
            path.display()
        );
    }
}

/// The path as Godot reads it on every platform.
fn slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_are_plain_values_under_option_names() {
        let ok = requested_params(&json!({"params": {
            "compress/mode": 2, "compress/high_quality": true, "svg/scale": 1.5,
            "process/size_limit": 0, "editor/scale_with_editor_scale": false,
            "nodes/root_type": "Node3D"
        }}))
        .expect("params");
        assert_eq!(ok.len(), 6);
        assert!(requested_params(&json!({})).expect("none").is_empty());
        for bad in [
            json!({"params": {"a=b": 1}}),
            json!({"params": {"compress/mode": [1]}}),
            json!({"params": {"_subresources": {}}}),
            json!({"params": "compress/mode=2"}),
            json!({"params": {"x": "y".repeat(MAX_VALUE_CHARS + 1)}}),
        ] {
            assert!(requested_params(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn importers_are_checked_against_the_file_type() {
        let png = Path::new("lut.png");
        assert!(check_importer("3d_texture", png).is_ok());
        assert!(check_importer("texture", Path::new("SKY.PNG")).is_ok());
        assert!(check_importer("keep", Path::new("notes.txt")).is_ok());
        assert!(check_importer("my_plugin_importer", png).is_ok());
        assert!(check_importer("scene", Path::new("frog.glb")).is_ok());
        let wrong = check_importer("wav", png).expect_err("wav on a png");
        assert!(wrong.contains("3d_texture (Texture3D)"), "{wrong}");
        assert!(check_importer("svg", png).is_err());
        for bad in [
            "",
            "3d texture",
            "a/b",
            "x\"y",
            &"a".repeat(MAX_IMPORTER_CHARS + 1),
        ] {
            assert!(check_importer(bad, png).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_replaced_importer_is_one_the_sidecar_did_not_name() {
        let after = json!({"importer": "texture"});
        assert_eq!(replaced_importer("nope", &after), Some("texture"));
        assert_eq!(replaced_importer("texture", &after), None);
        assert_eq!(replaced_importer("", &after), None, "Godot chooses");
        assert_eq!(replaced_importer("nope", &json!({"error": "x"})), None);

        assert_eq!(importer_in("[remap]\n\nimporter=\"keep\"\n"), "keep");
        assert_eq!(importer_in("[remap]\r\n\r\nimporter=\"wav\"\r\n"), "wav");
        assert_eq!(importer_in("[params]\n\nimporter=\"wav\"\n"), "");
    }

    #[test]
    fn a_file_without_a_sidecar_names_the_resave_tool() {
        let project = tempfile::tempdir().expect("project");
        std::fs::write(project.path().join("project.godot"), "").expect("project.godot");
        std::fs::write(project.path().join("sky.png"), b"png").expect("sky.png");
        let refused = imported(project.path(), "res://sky.png", "path")
            .err()
            .expect("refused");
        let text = serde_json::to_string(&refused).expect("json");
        assert!(text.contains("godot_resave_resources"), "{text}");

        std::fs::write(project.path().join("sky.png.import"), "[remap]\n").expect("sidecar");
        let file = imported(project.path(), "sky.png", "path").expect("imported");
        assert_eq!(file.res, "res://sky.png");
        assert!(file.sidecar.ends_with("sky.png.import"));
        assert!(imported(project.path(), "res://sky.png.import", "path").is_err());
        assert!(imported(project.path(), "../sky.png", "path").is_err());
        assert!(imported(project.path(), "res://missing.png", "path").is_err());
    }
}
