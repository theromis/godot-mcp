//! A process launched for the user (editor, game) must not stay tied to the MCP server, and an
//! editor the server started for its own use must not outlive it.

mod common;

use common::{
    Session, beating_godot, beats, free_port, project_dir, sleeping_godot, tool_text, wait_for_file,
};
use serde_json::{Value, json};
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

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut seen = (beats(&record), Instant::now());
    while seen.1.elapsed() < Duration::from_secs(3) {
        assert!(
            Instant::now() < deadline,
            "the private editor still runs after its server was killed"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        let count = beats(&record);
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

    let before = beats(&record);
    let deadline = Instant::now() + Duration::from_secs(20);
    while beats(&record) < before + 3 {
        assert!(
            Instant::now() < deadline,
            "the launched editor ended with the server"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
