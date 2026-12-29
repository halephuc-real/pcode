use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use super::memory::rehydrate_checkpoint;
const MAX_READ_BYTES: usize = 64 * 1024;
const MAX_OUTPUT_CHARS: usize = 16 * 1024;
const MAX_SEARCH_HITS: usize = 120;
#[derive(Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: Value,
}
#[derive(Clone)]
pub struct FileSnapshot {
    pub path: PathBuf,
    pub previous: Option<String>,
}
#[derive(Clone)]
pub struct PendingApproval {
    pub call: ToolCall,
    pub summary: String,
    pub diff_preview: Option<String>,
}
pub struct ToolOutcome {
    pub output: String,
    pub ok: bool,
    pub touched_file: Option<(String, String)>,
    pub snapshot: Option<FileSnapshot>,
    pub diff_preview: Option<String>,
    pub ran_command: Option<(String, bool)>,
}
pub fn is_mutating_tool(name: &str) -> bool {
    matches!(name, "write_file" | "edit_file" | "run_command" | "computer_action")
}
pub fn tool_definitions(plan_mode: bool) -> Vec<Value> {
    let mut defs = vec![
        json!({
            "name": "read_file",
            "description": "Read a text file from disk with optional 1-based start_line and end_line.",
            "parameters": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "start_line": { "type": "integer" },
                    "end_line": { "type": "integer" }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "list_dir",
            "description": "List files and folders inside a directory.",
            "parameters": {
                "type": "object",
                "properties": { "path": { "type": "string" } }
            }
        }),
        json!({
            "name": "find_files",
            "description": "Find files matching a substring pattern under a directory.",
            "parameters": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "path": { "type": "string" }
                },
                "required": ["pattern"]
            }
        }),
        json!({
            "name": "grep_search",
            "description": "Search text across workspace files.",
            "parameters": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "path": { "type": "string" }
                },
                "required": ["pattern"]
            }
        }),
        json!({
            "name": "get_diagnostics",
            "description": "Get current workspace diagnostics and compiler/LSP errors.",
            "parameters": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "read_checkpoint",
            "description": "Re-hydrate an immutable compaction checkpoint from .pcode/agent-memory/checkpoints by id (e.g. cp-001).",
            "parameters": {
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }
        }),
    ];
    if !plan_mode {
        defs.extend([
            json!({
                "name": "write_file",
                "description": "Create or overwrite a file with content.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    },
                    "required": ["path", "content"]
                }
            }),
            json!({
                "name": "edit_file",
                "description": "Replace an exact old_string with new_string in an existing file.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "old_string": { "type": "string" },
                        "new_string": { "type": "string" }
                    },
                    "required": ["path", "old_string", "new_string"]
                }
            }),
            json!({
                "name": "run_command",
                "description": "Execute a shell command directly on the computer and return stdout, stderr, and exit code.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" },
                        "cwd": { "type": "string" }
                    },
                    "required": ["command"]
                }
            }),
            json!({
                "name": "computer_action",
                "description": "Interact directly with the computer: open_app, open_url, clipboard_get, clipboard_set, screenshot, mouse_click, type_text, press_key.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string" },
                        "target": { "type": "string" },
                        "text": { "type": "string" },
                        "x": { "type": "integer" },
                        "y": { "type": "integer" }
                    },
                    "required": ["action"]
                }
            }),
        ]);
    }
    defs
}
pub fn prepare_approval(call: &ToolCall, workspace: &Path) -> PendingApproval {
    let summary = match call.name.as_str() {
        "write_file" => format!("Write {}", call.args["path"].as_str().unwrap_or("")),
        "edit_file" => format!("Edit {}", call.args["path"].as_str().unwrap_or("")),
        "run_command" => format!("Run: {}", call.args["command"].as_str().unwrap_or("")),
        "computer_action" => format!("Computer: {} {}", call.args["action"].as_str().unwrap_or(""), call.args["target"].as_str().unwrap_or("")),
        other => other.to_owned(),
    };
    let diff_preview = match call.name.as_str() {
        "write_file" => {
            let path = resolve_path(workspace, call.args["path"].as_str().unwrap_or(""));
            let old = fs::read_to_string(&path).unwrap_or_default();
            let new = call.args["content"].as_str().unwrap_or("");
            Some(build_diff(&path.display().to_string(), &old, new))
        }
        "edit_file" => {
            let path = resolve_path(workspace, call.args["path"].as_str().unwrap_or(""));
            let old = fs::read_to_string(&path).unwrap_or_default();
            let target = call.args["old_string"].as_str().unwrap_or("");
            let repl = call.args["new_string"].as_str().unwrap_or("");
            let new = if !target.is_empty() && old.contains(target) { old.replacen(target, repl, 1) } else { repl.to_owned() };
            Some(build_diff(&path.display().to_string(), &old, &new))
        }
        _ => None,
    };
    PendingApproval { call: call.clone(), summary, diff_preview }
}
pub fn execute_tool(call: &ToolCall, workspace: &Path, diagnostics_snapshot: &str, plan_mode: bool) -> ToolOutcome {
    if plan_mode && is_mutating_tool(&call.name) {
        return ToolOutcome {
            output: "Blocked: /plan mode only permits read-only tools.".into(),
            ok: false,
            touched_file: None,
            snapshot: None,
            diff_preview: None,
            ran_command: None,
        };
    }
    match call.name.as_str() {
        "read_file" => tool_read_file(&call.args, workspace),
        "write_file" => tool_write_file(&call.args, workspace),
        "edit_file" => tool_edit_file(&call.args, workspace),
        "list_dir" => tool_list_dir(&call.args, workspace),
        "find_files" => tool_find_files(&call.args, workspace),
        "grep_search" => tool_grep_search(&call.args, workspace),
        "run_command" => tool_run_command(&call.args, workspace),
        "computer_action" => tool_computer_action(&call.args, workspace),
        "get_diagnostics" => ToolOutcome {
            output: if diagnostics_snapshot.is_empty() { "No diagnostics.".into() } else { diagnostics_snapshot.to_owned() },
            ok: true,
            touched_file: None,
            snapshot: None,
            diff_preview: None,
            ran_command: None,
        },
        "read_checkpoint" => {
            let id = call.args["id"].as_str().unwrap_or("");
            match rehydrate_checkpoint(workspace, id) {
                Ok(text) => ToolOutcome { output: clamp_output(&text), ok: true, touched_file: None, snapshot: None, diff_preview: None, ran_command: None },
                Err(e) => ToolOutcome { output: e, ok: false, touched_file: None, snapshot: None, diff_preview: None, ran_command: None },
            }
        }
        other => ToolOutcome {
            output: format!("Unknown tool: {other}"),
            ok: false,
            touched_file: None,
            snapshot: None,
            diff_preview: None,
            ran_command: None,
        },
    }
}
pub fn apply_rollback(snapshot: &FileSnapshot) -> Result<String, String> {
    match &snapshot.previous {
        Some(prev) => {
            fs::write(&snapshot.path, prev).map_err(|e| e.to_string())?;
            Ok(format!("Reverted {}", snapshot.path.display()))
        }
        None => {
            if snapshot.path.exists() {
                fs::remove_file(&snapshot.path).map_err(|e| e.to_string())?;
            }
            Ok(format!("Removed {}", snapshot.path.display()))
        }
    }
}
fn resolve_path(workspace: &Path, raw: &str) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() { p } else { workspace.join(p) }
}
fn tool_read_file(args: &Value, workspace: &Path) -> ToolOutcome {
    let raw = args["path"].as_str().unwrap_or("");
    let path = resolve_path(workspace, raw);
    match fs::read(&path) {
        Ok(bytes) => {
            let sliced = &bytes[..bytes.len().min(MAX_READ_BYTES)];
            let text = String::from_utf8_lossy(sliced);
            let lines: Vec<&str> = text.lines().collect();
            let start = args["start_line"].as_u64().map(|v| v.saturating_sub(1) as usize).unwrap_or(0).min(lines.len());
            let end = args["end_line"].as_u64().map(|v| v as usize).unwrap_or(lines.len()).min(lines.len());
            let mut out = String::new();
            for (i, line) in lines[start..end].iter().enumerate() {
                out.push_str(&format!("{}: {}\n", start + i + 1, line));
            }
            ToolOutcome {
                output: clamp_output(&out),
                ok: true,
                touched_file: Some((raw.to_owned(), "read".into())),
                snapshot: None,
                diff_preview: None,
                ran_command: None,
            }
        }
        Err(e) => ToolOutcome { output: format!("read_file failed: {e}"), ok: false, touched_file: None, snapshot: None, diff_preview: None, ran_command: None },
    }
}
fn tool_write_file(args: &Value, workspace: &Path) -> ToolOutcome {
    let raw = args["path"].as_str().unwrap_or("");
    let content = args["content"].as_str().unwrap_or("");
    let path = resolve_path(workspace, raw);
    let previous = fs::read_to_string(&path).ok();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let diff = build_diff(raw, previous.as_deref().unwrap_or(""), content);
    match fs::write(&path, content) {
        Ok(()) => ToolOutcome {
            output: format!("Wrote {} ({} bytes)", path.display(), content.len()),
            ok: true,
            touched_file: Some((raw.to_owned(), if previous.is_some() { "overwritten".into() } else { "created".into() })),
            snapshot: Some(FileSnapshot { path, previous }),
            diff_preview: Some(diff),
            ran_command: None,
        },
        Err(e) => ToolOutcome { output: format!("write_file failed: {e}"), ok: false, touched_file: None, snapshot: None, diff_preview: None, ran_command: None },
    }
}
fn tool_edit_file(args: &Value, workspace: &Path) -> ToolOutcome {
    let raw = args["path"].as_str().unwrap_or("");
    let old_string = args["old_string"].as_str().unwrap_or("");
    let new_string = args["new_string"].as_str().unwrap_or("");
    let path = resolve_path(workspace, raw);
    let current = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => return ToolOutcome { output: format!("edit_file read failed: {e}"), ok: false, touched_file: None, snapshot: None, diff_preview: None, ran_command: None },
    };
    if old_string.is_empty() || !current.contains(old_string) {
        return ToolOutcome { output: "edit_file failed: old_string not found in file".into(), ok: false, touched_file: None, snapshot: None, diff_preview: None, ran_command: None };
    }
    let updated = current.replacen(old_string, new_string, 1);
    let diff = build_diff(raw, &current, &updated);
    match fs::write(&path, &updated) {
        Ok(()) => ToolOutcome {
            output: format!("Edited {}\n{}", path.display(), clamp_output(&diff)),
            ok: true,
            touched_file: Some((raw.to_owned(), "edited".into())),
            snapshot: Some(FileSnapshot { path, previous: Some(current) }),
            diff_preview: Some(diff),
            ran_command: None,
        },
        Err(e) => ToolOutcome { output: format!("edit_file write failed: {e}"), ok: false, touched_file: None, snapshot: None, diff_preview: None, ran_command: None },
    }
}
fn tool_list_dir(args: &Value, workspace: &Path) -> ToolOutcome {
    let raw = args["path"].as_str().unwrap_or(".");
    let path = resolve_path(workspace, raw);
    match fs::read_dir(&path) {
        Ok(entries) => {
            let mut items: Vec<String> = entries
                .flatten()
                .map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if e.file_type().map(|t| t.is_dir()).unwrap_or(false) { format!("{name}/") } else { name }
                })
                .collect();
            items.sort();
            ToolOutcome { output: clamp_output(&items.join("\n")), ok: true, touched_file: None, snapshot: None, diff_preview: None, ran_command: None }
        }
        Err(e) => ToolOutcome { output: format!("list_dir failed: {e}"), ok: false, touched_file: None, snapshot: None, diff_preview: None, ran_command: None },
    }
}
fn tool_find_files(args: &Value, workspace: &Path) -> ToolOutcome {
    let pattern = args["pattern"].as_str().unwrap_or("").to_lowercase();
    let root = resolve_path(workspace, args["path"].as_str().unwrap_or("."));
    let mut hits = Vec::new();
    walk_files(&root, &root, &mut |rel, _full| {
        if hits.len() < MAX_SEARCH_HITS && rel.to_lowercase().contains(&pattern) {
            hits.push(rel);
        }
    });
    ToolOutcome {
        output: if hits.is_empty() { "No matching files.".into() } else { hits.join("\n") },
        ok: true,
        touched_file: None,
        snapshot: None,
        diff_preview: None,
        ran_command: None,
    }
}
fn tool_grep_search(args: &Value, workspace: &Path) -> ToolOutcome {
    let pattern = args["pattern"].as_str().unwrap_or("");
    let root = resolve_path(workspace, args["path"].as_str().unwrap_or("."));
    if pattern.is_empty() {
        return ToolOutcome { output: "Empty pattern".into(), ok: false, touched_file: None, snapshot: None, diff_preview: None, ran_command: None };
    }
    if let Ok(out) = Command::new("rg").args(["-n", "--no-heading", "--max-count", "5", pattern]).arg(&root).output() {
        if out.status.success() || out.status.code() == Some(1) {
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            return ToolOutcome {
                output: if text.trim().is_empty() { "No matches.".into() } else { clamp_output(&text) },
                ok: true,
                touched_file: None,
                snapshot: None,
                diff_preview: None,
                ran_command: None,
            };
        }
    }
    let needle = pattern.to_lowercase();
    let mut hits = Vec::new();
    walk_files(&root, &root, &mut |rel, full| {
        if hits.len() >= MAX_SEARCH_HITS {
            return;
        }
        if let Ok(meta) = fs::metadata(full) {
            if meta.len() > 256 * 1024 {
                return;
            }
        }
        if let Ok(content) = fs::read_to_string(full) {
            for (idx, line) in content.lines().enumerate() {
                if line.to_lowercase().contains(&needle) {
                    hits.push(format!("{}:{}: {}", rel, idx + 1, line.trim()));
                    if hits.len() >= MAX_SEARCH_HITS {
                        break;
                    }
                }
            }
        }
    });
    ToolOutcome {
        output: if hits.is_empty() { "No matches.".into() } else { clamp_output(&hits.join("\n")) },
        ok: true,
        touched_file: None,
        snapshot: None,
        diff_preview: None,
        ran_command: None,
    }
}
fn tool_run_command(args: &Value, workspace: &Path) -> ToolOutcome {
    let cmd = args["command"].as_str().unwrap_or("");
    let cwd = args["cwd"].as_str().map(|c| resolve_path(workspace, c)).unwrap_or_else(|| workspace.to_path_buf());
    #[cfg(windows)]
    let out = Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", cmd]).current_dir(&cwd).output();
    #[cfg(not(windows))]
    let out = Command::new("sh").args(["-c", cmd]).current_dir(&cwd).output();
    match out {
        Ok(res) => {
            let code = res.status.code().unwrap_or(-1);
            let stdout = String::from_utf8_lossy(&res.stdout);
            let stderr = String::from_utf8_lossy(&res.stderr);
            let combined = format!("exit_code: {code}\n{stdout}{stderr}");
            let ok = res.status.success();
            ToolOutcome {
                output: clamp_output(&combined),
                ok,
                touched_file: None,
                snapshot: None,
                diff_preview: None,
                ran_command: Some((cmd.to_owned(), ok)),
            }
        }
        Err(e) => ToolOutcome {
            output: format!("run_command failed: {e}"),
            ok: false,
            touched_file: None,
            snapshot: None,
            diff_preview: None,
            ran_command: Some((cmd.to_owned(), false)),
        },
    }
}
fn tool_computer_action(args: &Value, workspace: &Path) -> ToolOutcome {
    let action = args["action"].as_str().unwrap_or("");
    let target = args["target"].as_str().unwrap_or("");
    #[cfg(not(windows))]
    let _ = workspace;
    #[cfg(windows)]
    let text = args["text"].as_str().unwrap_or("");
    #[cfg(windows)]
    let x = args["x"].as_i64().unwrap_or(0);
    #[cfg(windows)]
    let y = args["y"].as_i64().unwrap_or(0);
    #[cfg(windows)]
    let result: Result<String, String> = match action {
        "open_url" | "open_app" => Command::new("cmd")
            .args(["/C", "start", "", target])
            .output()
            .map(|_| format!("Opened {target}"))
            .map_err(|e| e.to_string()),
        "clipboard_get" => run_ps("Get-Clipboard"),
        "clipboard_set" => {
            let escaped = text.replace('\'', "''");
            run_ps(&format!("Set-Clipboard -Value '{escaped}'; 'Clipboard updated'"))
        }
        "screenshot" => {
            let out_dir = super::memory::AgentMemory::memory_dir(workspace);
            let _ = fs::create_dir_all(&out_dir);
            let dest = out_dir.join("screen.png");
            let dest_s = dest.display().to_string().replace('\'', "''");
            run_ps(&format!(
                "Add-Type -AssemblyName System.Windows.Forms,System.Drawing;$b=[System.Windows.Forms.SystemInformation]::VirtualScreen;$bmp=New-Object System.Drawing.Bitmap $b.Width,$b.Height;$g=[System.Drawing.Graphics]::FromImage($bmp);$g.CopyFromScreen($b.Location,[System.Drawing.Point]::Empty,$b.Size);$bmp.Save('{dest_s}',[System.Drawing.Imaging.ImageFormat]::Png);'{dest_s}'"
            ))
        }
        "mouse_click" => run_ps(&format!(
            "Add-Type -TypeDefinition 'using System;using System.Runtime.InteropServices;public class M{{[DllImport(\"user32.dll\")]public static extern bool SetCursorPos(int x,int y);[DllImport(\"user32.dll\")]public static extern void mouse_event(uint f,uint dx,uint dy,uint d,UIntPtr e);}}';[M]::SetCursorPos({x},{y});[M]::mouse_event(2,0,0,0,[UIntPtr]::Zero);[M]::mouse_event(4,0,0,0,[UIntPtr]::Zero);'Clicked {x},{y}'"
        )),
        "type_text" | "press_key" => {
            let escaped = text.replace('\'', "''");
            run_ps(&format!("Add-Type -AssemblyName System.Windows.Forms;[System.Windows.Forms.SendKeys]::SendWait('{escaped}');'Sent keys'"))
        }
        other => Err(format!("Unsupported computer_action: {other}")),
    };
    #[cfg(not(windows))]
    let result: Result<String, String> = match action {
        "open_url" | "open_app" => {
            #[cfg(target_os = "macos")]
            let opener = "open";
            #[cfg(not(target_os = "macos"))]
            let opener = "xdg-open";
            Command::new(opener).arg(target).output().map(|_| format!("Opened {target}")).map_err(|e| e.to_string())
        }
        other => Err(format!("computer_action '{other}' is implemented for Windows")),
    };
    match result {
        Ok(msg) => ToolOutcome { output: clamp_output(&msg), ok: true, touched_file: None, snapshot: None, diff_preview: None, ran_command: Some((format!("computer:{action}"), true)) },
        Err(err) => ToolOutcome { output: err, ok: false, touched_file: None, snapshot: None, diff_preview: None, ran_command: Some((format!("computer:{action}"), false)) },
    }
}
#[cfg(windows)]
fn run_ps(script: &str) -> Result<String, String> {
    let out = Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", script]).output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}
fn walk_files(root: &Path, dir: &Path, visit: &mut impl FnMut(String, &Path)) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if matches!(name.as_str(), ".git" | "target" | "node_modules" | "out-exthost" | ".pcode") {
            continue;
        }
        let path = entry.path();
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            walk_files(root, &path, visit);
        } else {
            let rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
            visit(rel, &path);
        }
    }
}
pub fn build_diff(label: &str, old: &str, new: &str) -> String {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut prefix = 0usize;
    while prefix < old_lines.len() && prefix < new_lines.len() && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }
    let mut old_end = old_lines.len();
    let mut new_end = new_lines.len();
    while old_end > prefix && new_end > prefix && old_lines[old_end - 1] == new_lines[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }
    let mut out = format!("--- {label}\n+++ {label}\n@@ -{},{} +{},{} @@\n", prefix + 1, old_end - prefix, prefix + 1, new_end - prefix);
    for line in old_lines[prefix..old_end].iter().take(40) {
        out.push_str(&format!("-{line}\n"));
    }
    for line in new_lines[prefix..new_end].iter().take(40) {
        out.push_str(&format!("+{line}\n"));
    }
    out
}
fn clamp_output(text: &str) -> String {
    if text.len() <= MAX_OUTPUT_CHARS {
        text.to_owned()
    } else {
        let head: String = text.chars().take(MAX_OUTPUT_CHARS).collect();
        format!("{head}\n...[truncated {} chars]", text.len() - MAX_OUTPUT_CHARS)
    }
}
