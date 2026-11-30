@tool
extends EditorDebuggerPlugin
## Relays mcp:* debugger messages between a game started from the editor and the MCP server.
## The editor's own debugger keeps every other prefix.

## The warnings and errors each game sent to the editor's debugger, as Debugger > Errors lists
## them: engine WARNING and ERROR lines, push_warning and push_error, script errors and the
## GDScript analyzer's warnings, which a game sends to the debugger only. Identical ones (level,
## text, file, line) are kept once with a count. src/godot/error_tab.rs keeps the same list for a
## process run; keep the two answers alike.
const MAX_GROUPS := 2000
const PAGE_GROUPS := 200
const MAX_STACK := 8
const MAX_TEXT := 2000

var broadcast: Callable
var _hello: Dictionary = {}
## Session id -> {groups, index, errors, warnings, ungrouped, running}.
var _tabs: Dictionary = {}
## The session that started last, whose list errors() answers.
var _latest := -1


func _has_capture(prefix: String) -> bool:
    return prefix == "mcp"


func _capture(message: String, data: Array, session_id: int) -> bool:
    if message == "mcp:hello" and not data.is_empty():
        _hello[session_id] = str(data[0])
    if broadcast.is_valid():
        broadcast.call("game.message", {"session": session_id, "message": message, "data": data})
    return true


func _setup_session(session_id: int) -> void:
    var session := get_session(session_id)
    session.started.connect(_on_started.bind(session_id))
    session.stopped.connect(_on_stopped.bind(session_id))
    # The editor adds its debugger tab before it sets up a plugin's session; wait a frame anyway.
    _watch_debugger.call_deferred(session_id)


func _on_started(session_id: int) -> void:
    # The editor's Errors tab starts empty for each game, and so does this list.
    _tabs[session_id] = _new_tab()
    _tabs[session_id]["running"] = true
    _latest = session_id
    var override_script: GDScript = load("res://addons/godot_mcp/core/runtime_override.gd")
    if override_script != null:
        override_script.call("restore")
    if broadcast.is_valid():
        broadcast.call("game.started", {"session": session_id})


func _on_stopped(session_id: int) -> void:
    _hello.erase(session_id)
    if _tabs.has(session_id):
        _tabs[session_id]["running"] = false
    if broadcast.is_valid():
        broadcast.call("game.stopped", {"session": session_id})


func send(session_id: int, command: String, data: Array) -> Dictionary:
    var session := _session(session_id)
    if session == null:
        return {"error": "No game started from the editor is running."}
    session.send_message(command, data)
    return {"result": {"sent": true}}


func status() -> Dictionary:
    var sessions: Array = []
    var all: Array = get_sessions()
    for index in range(all.size() - 1, -1, -1):
        var session: EditorDebuggerSession = all[index]
        if session == null or not session.is_active():
            continue
        sessions.append({"session": index, "breaked": session.is_breaked(), "hello": _hello.get(index, "")})
    return {"sessions": sessions}


func _session(session_id: int) -> EditorDebuggerSession:
    var all: Array = get_sessions()
    if session_id >= 0 and session_id < all.size():
        var session: EditorDebuggerSession = all[session_id]
        if session != null and session.is_active():
            return session
        return null
    for index in range(all.size() - 1, -1, -1):
        var session: EditorDebuggerSession = all[index]
        if session != null and session.is_active():
            return session
    return null


## The editor's ScriptEditorDebugger of a session: the tab at that index in the debugger's tabs.
## It is an editor class without a script API of its own, so it is found by class name.
func _script_debugger(session_id: int) -> Node:
    var base: Control = EditorInterface.get_base_control()
    if base == null:
        return null
    for found: Node in base.find_children("*", "ScriptEditorDebugger", true, false):
        if found.get_parent() is TabContainer and found.get_index() == session_id:
            return found
    return null


func _watch_debugger(session_id: int) -> void:
    var debugger: Node = _script_debugger(session_id)
    if debugger == null or not debugger.has_signal("debug_data"):
        push_warning("Godot MCP: the editor's debugger has no debug_data signal; godot_run_output cannot list the game's Debugger > Errors entries.")
        return
    var handler: Callable = _on_debug_data.bind(session_id)
    if not debugger.is_connected("debug_data", handler):
        debugger.connect("debug_data", handler)


func _on_debug_data(message: Variant, data: Variant, session_id: int) -> void:
    if str(message) != "error" or not data is Array:
        return
    var parsed: Dictionary = _parse_error(data)
    if parsed.is_empty():
        return
    if not _tabs.has(session_id):
        _tabs[session_id] = _new_tab()
        _tabs[session_id]["running"] = true
        _latest = session_id
    _push_error(_tabs[session_id], parsed)


func _new_tab() -> Dictionary:
    return {"groups": [], "index": {}, "errors": 0, "warnings": 0, "ungrouped": 0, "running": false}


## The fields of a debugger "error" message: hour, minute, second, msec, source file, function,
## line, error, description, warning, then the stack size times three and file, function, line
## for each frame.
static func _parse_error(data: Array) -> Dictionary:
    if data.size() < 11:
        return {}
    var file := str(data[4])
    var function := str(data[5])
    var line := int(data[6]) if (data[6] is int or data[6] is float) else 0
    var error := str(data[7])
    var detail := str(data[8])
    var warning: bool = data[9] == true
    var stack: Array = []
    var frames := int(float(data[10]) / 3.0) if (data[10] is int or data[10] is float) else 0
    for index in frames:
        var base := 11 + index * 3
        if base + 2 >= data.size() or stack.size() >= MAX_STACK:
            break
        stack.append("%s:%d in %s()" % [str(data[base]), int(data[base + 2]) if (data[base + 2] is int or data[base + 2] is float) else 0, str(data[base + 1])])
    if stack.is_empty() and not file.is_empty():
        stack.append("%s:%d in %s()" % [file, line, function])
    var text := detail
    if not error.is_empty():
        text = error if (detail.is_empty() or detail == error) else "%s: %s" % [error, detail]
    if text.length() > MAX_TEXT:
        text = text.substr(0, MAX_TEXT)
    return {"warning": warning, "text": text, "file": file, "line": line, "function": function, "stack": stack}


static func _push_error(tab: Dictionary, parsed: Dictionary) -> void:
    if parsed["warning"]:
        tab["warnings"] = int(tab["warnings"]) + 1
    else:
        tab["errors"] = int(tab["errors"]) + 1
    var key := "%s\n%s\n%s\n%d" % [parsed["warning"], parsed["text"], parsed["file"], parsed["line"]]
    var index: Dictionary = tab["index"]
    var groups: Array = tab["groups"]
    if index.has(key):
        var seen: Dictionary = groups[int(index[key])]
        seen["count"] = int(seen["count"]) + 1
        return
    if groups.size() >= MAX_GROUPS:
        tab["ungrouped"] = int(tab["ungrouped"]) + 1
        return
    index[key] = groups.size()
    var group := {"level": "warning" if parsed["warning"] else "error", "text": parsed["text"], "count": 1}
    if not str(parsed["file"]).is_empty():
        group["file"] = parsed["file"]
        group["line"] = parsed["line"]
    if not str(parsed["function"]).is_empty():
        group["function"] = parsed["function"]
    if not (parsed["stack"] as Array).is_empty():
        group["stack"] = parsed["stack"]
    groups.append(group)


## The list of the game that started last, running or not: the counts, and with groups the groups
## level selects (error: errors only; warning or all: both), oldest first, at most PAGE_GROUPS.
func errors(level: String, with_groups: bool) -> Dictionary:
    var answer := {"session": _latest, "running": false, "error_count": 0, "warning_count": 0, "group_count": 0}
    if not _tabs.has(_latest):
        if with_groups:
            answer["groups"] = []
        return answer
    var tab: Dictionary = _tabs[_latest]
    var selected: Array = []
    for group: Dictionary in tab["groups"]:
        if level == "error" and group["level"] != "error":
            continue
        selected.append(group)
    answer["running"] = tab["running"]
    answer["error_count"] = tab["errors"]
    answer["warning_count"] = tab["warnings"]
    answer["group_count"] = selected.size()
    if with_groups:
        var page: Array = selected.slice(0, PAGE_GROUPS).duplicate(true)
        answer["groups"] = page
        if selected.size() > page.size():
            answer["omitted_groups"] = selected.size() - page.size()
    if int(tab["ungrouped"]) > 0:
        answer["ungrouped"] = tab["ungrouped"]
    return answer
