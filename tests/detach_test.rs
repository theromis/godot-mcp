//! A process launched for the user (editor, game), or by a script that has ended, must not stay
//! tied to the MCP server, and one the server started for its own use (its private editor, a run of
//! a script or a pack, an import, an export) must not outlive it.

mod common;

use common::{
    Session, beating_godot, beats, free_port, leaving_godot, project_dir, sleeping_godot,
    tool_text, wait_for_file,
};
use serde_json::{Value, json};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::timeout;

/// An MCP client reads the server's stderr until it closes. A launched editor that inherited
/// the pipe keeps it open for as long as the editor runs, so the client would wait forever
/// after the server is gone.
#[tokio::test]
async fn launched_process_does_not_hold_the_servers_stderr_open() {
    let project = project_dir();
    let godot = sleeping_godot(project.path());
    let home = tempfile::tempdir().expect("hermetic home");

    let mut server = Command::new(env!("CARGO_BIN_EXE_godot-mcp"))
        .env("GODOT_PATH", &godot)
        .env("GODOT_DEBUG_PORT", free_port().to_string())
        .env_remove("GODOT_MCP_TOKEN")
        .env("APPDATA", home.path())
        .env("HOME", home.path())
        .env("XDG_DATA_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn godot-mcp");

    let mut stdin = server.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(server.stdout.take().expect("stdout")).lines();
    let mut stderr = server.stderr.take().expect("stderr");

    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "godot_launch_editor",
                   "arguments": {"project_path": project.path()}}});
    stdin
        .write_all(format!("{request}\n").as_bytes())
        .await
        .expect("send request");
    stdin.flush().await.expect("flush request");

    let line = timeout(Duration::from_secs(60), stdout.next_line())
        .await
        .expect("a response in time")
        .expect("read response")
        .expect("a response line");
    let response: Value = serde_json::from_str(&line).expect("JSON response");
    let reply = tool_text(&json!({ "result": response["result"] }));
    assert!(reply.contains("launched"), "{reply}");

    // The launched process now runs for several seconds; the server goes away first.
    server.kill().await.expect("kill server");

    let mut output = Vec::new();
    let closed = timeout(Duration::from_secs(5), stderr.read_to_end(&mut output)).await;
    assert!(
        closed.is_ok(),
        "the launched process still holds the server's stderr open"
    );
}

/// The editor behind the `godot_code_*` tools belongs to the server: nobody else sees it, so nobody
/// else would close it. A signal ends the server without running any of its code, and the editor
/// has to end all the same. Here it is still starting: the stand-in opens no language server.
#[tokio::test]
async fn a_private_editor_ends_with_a_killed_server() {
    let project = project_dir();
    std::fs::write(project.path().join("a.gd"), "extends Node\n").expect("write script");
    let (godot, record) = beating_godot(project.path());
    let lsp_port = free_port().to_string();
    let mut server =
        Session::start_with_env(free_port(), &godot, &[("GODOT_MCP_LSP_PORT", &lsp_port)]).await;
    server
        .send(&json!({"jsonrpc": "2.0", "id": 900, "method": "tools/call",
            "params": {"name": "godot_code_diagnostics",
                       "arguments": {"project_path": project.path(), "script_path": "res://a.gd"}}}))
        .await;
    wait_for_file(&record).await;

    server.kill().await;

    assert_it_ends(&record, "the private editor").await;
}

/// The time limit of a script run is kept by the server, so without the server nothing would ever
/// end a script that is stuck in a loop. It prints nothing either, so its closed output does not
/// end it.
#[tokio::test]
async fn a_script_run_ends_with_a_killed_server() {
    let project = project_dir();
    std::fs::write(project.path().join("stuck.gd"), "extends SceneTree\n").expect("write script");
    let (godot, record) = beating_godot(project.path());
    let mut server = Session::start(free_port(), &godot).await;
    server
        .send(&json!({"jsonrpc": "2.0", "id": 900, "method": "tools/call",
            "params": {"name": "godot_run_script",
                       "arguments": {"project_path": project.path(), "script": "res://stuck.gd"}}}))
        .await;
    wait_for_file(&record).await;

    server.kill().await;

    assert_it_ends(&record, "the script").await;
}

/// The game of a pack runs until the server stops it. Like the script above it prints nothing: a
/// game that does would end at its next line, once nobody reads it.
#[tokio::test]
async fn a_pack_run_ends_with_a_killed_server() {
    let project = project_dir();
    std::fs::write(project.path().join("game.pck"), "GDPC").expect("write pack");
    let (godot, record) = beating_godot(project.path());
    let mut server = Session::start(free_port(), &godot).await;
    server
        .send(&json!({"jsonrpc": "2.0", "id": 900, "method": "tools/call",
            "params": {"name": "godot_run_pack",
                       "arguments": {"project_path": project.path(), "pack_path": "game.pck",
                                     "seconds": 60}}}))
        .await;
    wait_for_file(&record).await;

    server.kill().await;

    assert_it_ends(&record, "the pack's game").await;
}

/// An import that hangs would stay for good, and one that works would go on writing the project
/// while the next server, which knows nothing of it, starts another.
#[cfg(unix)]
#[tokio::test]
async fn an_import_ends_with_a_killed_server() {
    assert_an_export_ends_at("--import").await;
}

/// The same for the export after it.
#[cfg(unix)]
#[tokio::test]
async fn an_export_ends_with_a_killed_server() {
    assert_an_export_ends_at("--export-pack").await;
}

/// Kills the server while the Godot that `godot_export_project` started with the option `step`
/// runs, and waits for that Godot to end.
#[cfg(unix)]
async fn assert_an_export_ends_at(step: &str) {
    let project = project_dir();
    let (program, record) = beating_godot(project.path());
    let godot = exporting_godot(project.path(), step, &program);
    let mut server = Session::start(free_port(), &godot).await;
    server
        .send(&json!({"jsonrpc": "2.0", "id": 900, "method": "tools/call",
            "params": {"name": "godot_export_project",
                       "arguments": {"project_path": project.path(), "preset": "Data",
                                     "output_path": "game.pck"}}}))
        .await;
    wait_for_file(&record).await;

    server.kill().await;

    assert_it_ends(&record, &format!("godot {step}")).await;
}

/// A stand-in for the Godot executable that knows one export preset, "Data", and becomes `program`
/// when it is started with the option `step`.
#[cfg(unix)]
fn exporting_godot(dir: &Path, step: &str, program: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join("exporting_godot.sh");
    let presets = r#"{"file_exists":true,"presets":[{"name":"Data","platform":"Linux"}]}"#;
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\ncase \" $* \" in\n  *' --script '*) echo 'GODOT_MCP_PRESETS={presets}' ;;\n  *' {step} '*) exec '{}' ;;\nesac\n",
            program.display()
        ),
    )
    .expect("write exporting godot");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

/// Waits for the stand-in of `beating_godot` to fall silent for longer than it ever pauses, and
/// panics when it goes on.
async fn assert_it_ends(record: &Path, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut seen = (beats(record), Instant::now());
    while seen.1.elapsed() < Duration::from_secs(3) {
        assert!(
            Instant::now() < deadline,
            "{what} still runs after its server was killed"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        let count = beats(record);
        if count != seen.0 {
            seen = (count, Instant::now());
        }
    }
}

/// The other side of the same rule: an editor opened for the person may hold unsaved work, so
/// it goes on whatever happens to the server.
#[tokio::test]
async fn a_launched_editor_outlives_a_killed_server() {
    let project = project_dir();
    let (godot, record) = beating_godot(project.path());
    let mut server = Session::start(free_port(), &godot).await;
    let reply = server
        .call_tool(
            "godot_launch_editor",
            json!({"project_path": project.path()}),
            Duration::from_secs(60),
        )
        .await;
    assert!(tool_text(&reply).contains("launched"), "{reply}");
    wait_for_file(&record).await;

    server.kill().await;

    assert_it_goes_on(&record, "the launched editor").await;
}

/// What a script started and left running when it quit (a local server for the next script, say)
/// is no part of the run. Here it is in the script's process group, as a shell run by `OS.execute`
/// leaves it. On Windows `run_script_leaves_alone_what_a_finished_script_started` checks this, with
/// real Godot.
#[cfg(unix)]
#[tokio::test]
async fn what_a_finished_script_left_running_goes_on() {
    use std::os::unix::fs::PermissionsExt;

    let project = project_dir();
    std::fs::write(project.path().join("start.gd"), "extends SceneTree\n").expect("write script");
    let (program, record) = beating_godot(project.path());
    let godot = project.path().join("starting_godot.sh");
    std::fs::write(
        &godot,
        format!(
            "#!/bin/sh\ncase \"$*\" in */start.gd*) '{}' > /dev/null 2>&1 & ;; esac\n",
            program.display()
        ),
    )
    .expect("write starting godot");
    std::fs::set_permissions(&godot, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let mut server = Session::start(free_port(), &godot).await;
    let reply = server
        .call_tool(
            "godot_run_script",
            json!({"project_path": project.path(), "script": "res://start.gd"}),
            Duration::from_secs(60),
        )
        .await;
    let reply = tool_text(&reply);
    assert!(reply.contains("\"exit_code\": 0"), "{reply}");
    wait_for_file(&record).await;

    server.kill().await;

    assert_it_goes_on(&record, "what the script started").await;
}

/// A program that a script started with `OS.create_process` writes to the script's own output, and
/// so it holds that output open for as long as it runs: for good when it is a local server. The
/// call is about the script. Its answer has all that Godot wrote and does not wait for the program,
/// which goes on and can still print.
#[tokio::test]
async fn a_finished_script_is_answered_while_its_output_is_held_open() {
    let project = project_dir();
    std::fs::write(project.path().join("start.gd"), "extends SceneTree\n").expect("write script");
    let (godot, record) = leaving_godot(project.path());
    let mut server = Session::start(free_port(), &godot).await;
    let reply = server
        .call_tool(
            "godot_run_script",
            json!({"project_path": project.path(), "script": "res://start.gd"}),
            // The program runs for half a minute.
            Duration::from_secs(15),
        )
        .await;

    let reply = tool_text(&reply);
    for part in [
        "\"exit_code\": 3",
        "\"timed_out\": false",
        "before it",
        "after it",
        "\"output_held_open\"",
    ] {
        assert!(reply.contains(part), "no {part} in {reply}");
    }
    assert_it_goes_on(&record, "what the script started").await;
}

/// The same for the game in a pack, which may start a program of its own too.
#[tokio::test]
async fn a_finished_pack_run_is_answered_while_its_output_is_held_open() {
    let project = project_dir();
    std::fs::write(project.path().join("game.pck"), "GDPC").expect("write pack");
    let (godot, record) = leaving_godot(project.path());
    let mut server = Session::start(free_port(), &godot).await;
    let reply = server
        .call_tool(
            "godot_run_pack",
            json!({"project_path": project.path(), "pack_path": "res://game.pck"}),
            // The program runs for half a minute.
            Duration::from_secs(15),
        )
        .await;

    let reply = tool_text(&reply);
    for part in [
        "\"exit_code\": 3",
        "\"ran_full_time\": false",
        "before it",
        "after it",
    ] {
        assert!(reply.contains(part), "no {part} in {reply}");
    }
    assert_it_goes_on(&record, "what the game started").await;
}

/// The client may give the call up while it still waits for more output. The script has ended by
/// then, so that ends nothing either.
#[tokio::test]
async fn a_call_cancelled_with_its_output_held_open_spares_the_program() {
    let project = project_dir();
    std::fs::write(project.path().join("start.gd"), "extends SceneTree\n").expect("write script");
    let (godot, record) = leaving_godot(project.path());
    let mut server = Session::start(free_port(), &godot).await;
    let call = json!({"jsonrpc": "2.0", "id": 100, "method": "tools/call",
        "params": {"name": "godot_run_script",
                   "arguments": {"project_path": project.path(), "script": "res://start.gd"}}});
    server.send(&call).await;
    wait_for_file(&record).await;
    // Time for the script to end, and less than the call waits after that.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let cancel = json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": {"requestId": 100}});
    server.send(&cancel).await;

    assert_it_goes_on(&record, "what the script started").await;
}

/// Waits for a few more signs of life of the stand-in of `beating_godot`, and panics when none
/// come.
async fn assert_it_goes_on(record: &Path, what: &str) {
    let before = beats(record);
    let deadline = Instant::now() + Duration::from_secs(20);
    while beats(record) < before + 3 {
        assert!(
            Instant::now() < deadline,
            "{what} ended with the run or the server"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
