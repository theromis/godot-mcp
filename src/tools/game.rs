//! Running-game inspection, input and screenshots.
//!
//! Process runs speak Godot's remote debugger. Editor Play is reached through the
//! plugin's debugger relay. Method calls require an explicit `permit` list.
//!
//! This file routes the tools and holds the log and method-call tools. The child modules hold the
//! catalog, input steps, screenshots, recordings, the debugger tools and the way a call reaches the
//! game (a managed run or the editor's Play session).

use super::{ToolManager, str_arg, string_list};

mod catalog;
mod debug;
mod input;
mod probe;
mod project;
mod record;
mod screenshot;
mod script;
mod session;

use crate::bridge_protocol::UNKNOWN_COMMAND;
use crate::error::McpError;
use crate::protocol::ToolResult;
pub use catalog::catalog;
pub(in crate::tools) use debug::{breakpoint_warning, check_breakpoint};
use debug::{breakpoints, debug_control, debug_state};
use input::game_input;
use probe::probe;
use record::record;
use screenshot::screenshot;
use script::run_script;
use serde_json::{Value, json};

const DENY_METHODS: &[&str] = &[
    "quit",
    "set_script",
    "call",
    "callv",
    "call_deferred",
    "call_thread_safe",
    "call_deferred_thread_group",
    "call_group",
    "call_group_flags",
    "propagate_call",
    "rpc",
    "rpc_id",
    "rpc_config",
    "set",
    "set_deferred",
    "set_thread_safe",
    "set_deferred_thread_group",
    "set_indexed",
    "emit_signal",
    "notification",
    "propagate_notification",
    "notify_thread_safe",
    "notify_deferred_thread_group",
    "free",
    "queue_free",
    "replace_by",
    "create_instance",
];

pub async fn call(tools: &ToolManager, name: &str, args: Value) -> ToolResult {
    match name {
        "godot_run_output" => output(tools, &args).await,
        "godot_game_tree" => runtime(tools, &args, "game.tree").await,
        "godot_game_get" => runtime(tools, &args, "game.get").await,
        "godot_game_set" => runtime(tools, &args, "game.set").await,
        "godot_game_call" => game_call(tools, &args).await,
        "godot_game_signals" => runtime(tools, &args, "game.signals").await,
        "godot_game_observe" => runtime(tools, &args, "game.observe").await,
        "godot_game_snapshot" => runtime(tools, &args, "game.snapshot").await,
        "godot_game_state" => project::state(tools, &args).await,
        "godot_game_command" => project::command(tools, &args).await,
        "godot_game_input" => game_input(tools, &args).await,
        "godot_game_input_release" => runtime(tools, &args, "input.release_all").await,
        "godot_game_wait" => wait(tools, &args).await,
        "godot_game_physics" => runtime(tools, &args, "game.physics").await,
        "godot_game_scenario" => crate::tools::scenario::call(tools, &args).await,
        "godot_game_run_script" => run_script(tools, &args).await,
        "godot_game_probe" => probe(tools, &args).await,
        "godot_game_screenshot" => screenshot(tools, &args).await,
        "godot_game_record" => record(tools, &args).await,
        "godot_debug_breakpoints" => breakpoints(tools, &args).await,
        "godot_debug_control" => debug_control(tools, &args).await,
        "godot_debug_state" => debug_state(tools, &args).await,
        _ => ToolResult::error(format!("Tool '{name}' has no handler"), &[]),
    }
}

fn params_without_run(args: &Value) -> Value {
    let mut copy = args.clone();
    if let Value::Object(map) = &mut copy {
        map.remove("run_id");
        map.remove("project_path");
    }
    copy
}

async fn runtime(tools: &ToolManager, args: &Value, method: &str) -> ToolResult {
    match tools
        .runtime_call(str_arg(args, "run_id"), method, params_without_run(args))
        .await
    {
        Ok(value) => ToolResult::text(serde_json::to_string_pretty(&value).unwrap_or_default()),
        Err(error) => runtime_error(&error),
    }
}

/// A wait. A runtime older than `seconds` ignores it and waits one frame; its answer then has no
/// `seconds`, and that is told instead of a wait that did not happen.
async fn wait(tools: &ToolManager, args: &Value) -> ToolResult {
    let in_seconds = args
        .get("seconds")
        .is_some_and(|seconds| !seconds.is_null());
    match tools
        .runtime_call(
            str_arg(args, "run_id"),
            "input.wait",
            params_without_run(args),
        )
        .await
    {
        Ok(value) if in_seconds && value.get("seconds").is_none() => ToolResult::error(
            "The game's MCP runtime is older than seconds in godot_game_wait: it waited frames instead (default 1), not the game seconds asked for.",
            &[
                "Update the project's addon with godot_update_addon (restart_editor: true while the editor has the project open), then start the game again",
                "Or wait in frames with frames and timeout",
            ],
        ),
        Ok(value) => ToolResult::text(serde_json::to_string_pretty(&value).unwrap_or_default()),
        Err(error) => runtime_error(&error),
    }
}

async fn output(tools: &ToolManager, args: &Value) -> ToolResult {
    let run_id = str_arg(args, "run_id");
    let level = level_of(args);
    // The grouped list comes with the first page; later pages carry its counts only.
    let groups = since_of(args) == 0;
    // The in-game logger copies the scene stamp when the line is written. Prefer it so an
    // old error keeps the script hash from that moment, not the file now on disk.
    let runtime_failure = match tools
        .runtime_call(run_id, "rt.output", params_without_run(args))
        .await
    {
        Ok(mut value) => {
            // Keep the process identity the debugger buffer already reported. The lines
            // themselves stay the logger's, each stamped when it was written.
            if let Ok(buffered) = tools.games.logs(run_id, since_of(args), level) {
                if let Some(run_id) = buffered.get("run_id") {
                    value["run_id"] = run_id.clone();
                }
                if let Some(running) = buffered.get("running") {
                    value["running"] = running.clone();
                }
            }
            add_debugger_errors(tools, run_id, &mut value, level, groups).await;
            return ToolResult::text(serde_json::to_string_pretty(&value).unwrap_or_default());
        }
        Err(error) => error,
    };
    match tools
        .games
        .logs_or_last_ended(run_id, since_of(args), level)
    {
        Ok(mut value) => {
            if let Some(lines) = value.get_mut("lines").and_then(Value::as_array_mut) {
                for line in lines.iter_mut() {
                    if let Some(entry) = line.as_object_mut() {
                        entry.insert(
                            "scene".into(),
                            json!({
                                "script_sha256": null,
                                "script_sha256_basis": "unavailable",
                            }),
                        );
                    }
                }
                if !lines.is_empty() {
                    value["script_sha256_note"] = json!(
                        "These lines were kept by the debugger buffer without a scene stamp from the moment they were written. script_sha256 is not the script currently on disk."
                    );
                }
            }
            add_debugger_errors(tools, run_id, &mut value, level, groups).await;
            ToolResult::text(serde_json::to_string_pretty(&value).unwrap_or_default())
        }
        // Asking what a run printed when none runs and no editor is connected is not a failure
        // of the question (TL-11).
        Err(_)
            if matches!(
                runtime_failure,
                McpError::BridgeUnavailable(_) | McpError::NoGame(_)
            ) =>
        {
            if run_id.is_none() {
                return ToolResult::text(
                    json!({
                        "running": false,
                        "lines": [],
                        "message": "Nothing is running, so there is no output. Start a game with godot_run_project.",
                    })
                    .to_string(),
                );
            }
            runtime_error(&runtime_failure)
        }
        Err(_) => {
            // The editor keeps what its last game sent to the debugger after that game ended:
            // what a game reported is what explains its end.
            if matches!(run_id, None | Some("editor"))
                && let Some(kept) = editor_debugger_errors(tools, level, groups).await
                && kept.get("session").and_then(Value::as_i64).unwrap_or(-1) >= 0
            {
                return ToolResult::text(
                    serde_json::to_string_pretty(&json!({
                        "run_id": "editor",
                        "running": false,
                        "lines": [],
                        "debugger_errors": kept,
                        "message": "The editor's game is not running. debugger_errors is what its last game sent to the editor's debugger (Debugger > Errors); its printed lines are gone.",
                    }))
                    .unwrap_or_default(),
                );
            }
            runtime_error(&runtime_failure)
        }
    }
}

/// Adds `debugger_errors`, the warnings and errors the game sent to its debugger, as the
/// editor's Debugger > Errors tab lists them: a process run's from this server's debugger
/// connection, the editor game's from the editor. The in-game logger cannot see them all: it
/// starts with the runtime, after the engine and the scripts before it loaded, and the GDScript
/// analyzer's warnings go to the debugger only.
async fn add_debugger_errors(
    tools: &ToolManager,
    run_id: Option<&str>,
    value: &mut Value,
    level: &str,
    groups: bool,
) {
    let answered = value
        .get("run_id")
        .and_then(Value::as_str)
        .filter(|id| *id != "editor")
        .map(str::to_string);
    if let Some(id) = answered
        && let Ok(Some(run)) = tools.games.select(Some(&id))
    {
        value["debugger_errors"] = run.debugger_errors(level, groups);
        return;
    }
    if !matches!(run_id, None | Some("editor")) {
        return;
    }
    if let Some(kept) = editor_debugger_errors(tools, level, groups).await {
        value["debugger_errors"] = kept;
    }
}

/// What the editor kept of its last game's debugger warnings and errors, or why it has none.
/// `None` when no editor is connected.
async fn editor_debugger_errors(tools: &ToolManager, level: &str, groups: bool) -> Option<Value> {
    match tools
        .bridge
        .send_command("game_errors", json!({"level": level, "groups": groups}))
        .await
    {
        Ok(kept) => Some(kept),
        Err(McpError::BridgeUnavailable(_)) => None,
        Err(error) if error.to_string().contains(UNKNOWN_COMMAND) => Some(json!({
            "unavailable": "The editor's addon is older than this server and does not keep what the game sends to the editor's debugger (Debugger > Errors). Update it with godot_update_addon (restart_editor: true), then run the game again.",
        })),
        Err(error) => Some(json!({
            "unavailable": format!("The editor did not list its debugger's warnings and errors: {error}. Read them in the editor's Debugger > Errors tab, or run the game with godot_run_project mode \"process\"."),
        })),
    }
}

async fn game_call(tools: &ToolManager, args: &Value) -> ToolResult {
    let Some(method) = str_arg(args, "method") else {
        return ToolResult::error("Missing method", &["Pass method and permit"]);
    };
    if !crate::paths::is_valid_identifier(method)
        || DENY_METHODS.contains(&method)
        || method.starts_with('_')
    {
        return ToolResult::error(
            format!("Method '{method}' is not allowed"),
            &["Call a normal gameplay method and list it in permit"],
        );
    }
    let permit = string_list(args.get("permit"));
    if !permit.iter().any(|item| item == method) {
        return ToolResult::error(
            format!("Method '{method}' is not in permit"),
            &["Pass permit: [\"the_method\"] for this call only"],
        );
    }
    runtime(tools, args, "game.call").await
}

fn since_of(args: &Value) -> u64 {
    args.get("since").and_then(Value::as_u64).unwrap_or(0)
}

fn level_of(args: &Value) -> &str {
    str_arg(args, "level").unwrap_or("all")
}

fn text_result(result: Result<Value, McpError>) -> ToolResult {
    match result {
        Ok(value) => ToolResult::text(
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()),
        ),
        Err(error) => runtime_error(&error),
    }
}

fn runtime_error(error: &McpError) -> ToolResult {
    match error {
        McpError::BridgeUnavailable(_)
        | McpError::Bridge(_)
        | McpError::ToolExecution(_)
        | McpError::CodedToolExecution { .. }
        | McpError::NoGame(_)
        | McpError::RunEnded(_) => super::bridge_error_result(error),
        McpError::Process(detail) if detail.contains("runtime protocol") => ToolResult::error(
            error.to_string(),
            &[
                "Update the project's addon with godot_update_addon (restart_editor: true while the editor has the project open), then start the game again",
                "Or start the game with godot_run_project mode \"process\": the server then gives it its own runtime",
            ],
        ),
        McpError::Process(detail) if detail.contains("is stopped in the debugger") => {
            ToolResult::error(
                error.to_string(),
                &[
                    "See where it stopped with godot_debug_state (stack and variables)",
                    "Let it go on with godot_debug_control (action resume), then call again",
                    "Or stop the run with godot_stop_project",
                ],
            )
        }
        McpError::Process(detail) if detail.contains("has not reported yet") => ToolResult::error(
            error.to_string(),
            &[
                "It may still be starting (a heavy scene, a busy machine): call again in a moment",
                "Read godot_run_output for errors at its start; a game that waits behind a message box on the desktop prints why",
                "Stop the run with godot_stop_project if it stays silent. The runtime needs Godot 4.5 or newer",
            ],
        ),
        McpError::Process(detail) if detail.contains("is still alive") => ToolResult::error(
            error.to_string(),
            &[
                "Read godot_run_output and godot_get_run_status to see what the game is doing",
                "Stop the run with godot_stop_project if it stays stuck, then start it again with godot_run_project",
            ],
        ),
        other => ToolResult::error(
            other.to_string(),
            &[
                "Start the game with godot_run_project",
                "For breakpoints, the server must launch the process (editor Play uses Godot's own debugger)",
            ],
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names `rt_live.gd` refuses, read from its source.
    fn runtime_deny_list() -> Vec<String> {
        let source = include_str!("../../addons/godot_mcp/runtime/ops/rt_live.gd");
        let start = source
            .find("const DENY: Array[String] = [")
            .expect("DENY list");
        let list = &source[start..];
        let list = &list[list.find("= [").expect("list start") + 3..];
        let list = &list[..list.find(']').expect("list end")];
        let mut names: Vec<String> = list
            .split(',')
            .map(|item| item.trim().trim_matches('"').to_string())
            .filter(|item| !item.is_empty())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn the_server_and_the_runtime_refuse_the_same_methods_and_the_ones_the_concept_names() {
        let mut server: Vec<String> = DENY_METHODS.iter().map(|name| name.to_string()).collect();
        server.sort();
        assert_eq!(server, runtime_deny_list(), "the two refusal lists differ");
        // RO-6: quit, evaluate, call by name (directly, on a group, through a signal or a
        // notification, on another thread), set by name, free or replace a node.
        for name in [
            "quit",
            "set_script",
            "call",
            "callv",
            "call_deferred",
            "call_group",
            "call_group_flags",
            "propagate_call",
            "rpc",
            "rpc_id",
            "set",
            "set_deferred",
            "set_indexed",
            "emit_signal",
            "notification",
            "propagate_notification",
            "free",
            "queue_free",
            "replace_by",
            // The thread-safe and thread-group variants of call, set and notification, the RPC
            // setup of a method by name, and an InstancePlaceholder replacing itself.
            "call_thread_safe",
            "call_deferred_thread_group",
            "set_thread_safe",
            "set_deferred_thread_group",
            "notify_thread_safe",
            "notify_deferred_thread_group",
            "rpc_config",
            "create_instance",
        ] {
            assert!(
                server.iter().any(|item| item == name),
                "{name} is not refused"
            );
        }
        // Changing the tree around a node stays allowed (RO-1: only the running game changes).
        for name in ["add_child", "remove_child", "reparent"] {
            assert!(!server.iter().any(|item| item == name), "{name} is refused");
        }
    }
}
