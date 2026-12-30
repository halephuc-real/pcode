use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use serde_json::{Value, json};
use super::tools::{ToolCall, tool_definitions};
use super::{ChatMessage, Effort, ModelSpec, Provider, Role, StreamEvent, env_key_name};
pub fn stream_chat(
    model: &'static ModelSpec,
    effort: Effort,
    system_prompt: String,
    messages: Vec<ChatMessage>,
    plan_mode: bool,
    api_key: String,
    cancel: Arc<AtomicBool>,
    tx: Sender<StreamEvent>,
) {
    if api_key.trim().is_empty() {
        let _ = tx.send(StreamEvent::Error(format!("Missing {} or agent.apiKey", env_key_name(model.provider))));
        let _ = tx.send(StreamEvent::Done);
        return;
    }
    let tools = tool_definitions(plan_mode);
    let result = match model.provider {
        Provider::Anthropic => stream_anthropic(model, effort, &system_prompt, &messages, &tools, &api_key, &cancel, &tx),
        Provider::OpenAI => stream_openai(model, effort, &system_prompt, &messages, &tools, &api_key, &cancel, &tx),
        Provider::Gemini => stream_gemini(model, effort, &system_prompt, &messages, &tools, &api_key, &cancel, &tx),
    };
    if let Err(err) = result {
        if !cancel.load(Ordering::Relaxed) {
            let _ = tx.send(StreamEvent::Error(err));
        }
    }
    let _ = tx.send(StreamEvent::Done);
}
fn stream_openai(
    model: &'static ModelSpec,
    effort: Effort,
    system_prompt: &str,
    messages: &[ChatMessage],
    tools: &[Value],
    api_key: &str,
    cancel: &AtomicBool,
    tx: &Sender<StreamEvent>,
) -> Result<(), String> {
    let mut msgs = vec![json!({ "role": "system", "content": system_prompt })];
    for m in messages {
        match m.role {
            Role::User => msgs.push(json!({ "role": "user", "content": m.text })),
            Role::Assistant => {
                let mut obj = json!({ "role": "assistant", "content": m.text });
                if !m.tool_calls.is_empty() {
                    obj["tool_calls"] = json!(m.tool_calls.iter().map(|tc| json!({
                        "id": tc.id,
                        "type": "function",
                        "function": { "name": tc.name, "arguments": tc.args.to_string() }
                    })).collect::<Vec<_>>());
                }
                msgs.push(obj);
            }
            Role::Tool => {
                msgs.push(json!({
                    "role": "tool",
                    "tool_call_id": m.tool_call_id.as_deref().unwrap_or("call_0"),
                    "content": m.text
                }));
            }
        }
    }
    let oa_tools: Vec<Value> = tools.iter().map(|t| json!({ "type": "function", "function": t })).collect();
    let mut body = json!({
        "model": model.id,
        "messages": msgs,
        "tools": oa_tools,
        "stream": true,
        "stream_options": { "include_usage": true }
    });
    if model.supports_effort {
        body["reasoning_effort"] = json!(effort.api_value());
    }
    let payload = serde_json::to_string(&body).map_err(|e| e.to_string())?;
    let resp = ureq::post("https://api.openai.com/v1/chat/completions")
        .header("Authorization", &format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .send(&payload)
        .map_err(|e| e.to_string())?;
    let mut pending_calls: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
    read_sse(resp.into_body().into_reader(), cancel, |data| {
        if data == "[DONE]" {
            return Ok(false);
        }
        let v: Value = serde_json::from_str(data).map_err(|e| e.to_string())?;
        if let Some(delta) = v["choices"][0]["delta"]["content"].as_str() {
            if !delta.is_empty() {
                let _ = tx.send(StreamEvent::Delta(delta.to_owned()));
            }
        }
        if let Some(tcs) = v["choices"][0]["delta"]["tool_calls"].as_array() {
            for tc in tcs {
                let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                let entry = pending_calls.entry(idx).or_insert_with(|| (String::new(), String::new(), String::new()));
                if let Some(id) = tc["id"].as_str() {
                    entry.0.push_str(id);
                }
                if let Some(name) = tc["function"]["name"].as_str() {
                    entry.1.push_str(name);
                }
                if let Some(args) = tc["function"]["arguments"].as_str() {
                    entry.2.push_str(args);
                }
            }
        }
        if let Some(total) = v["usage"]["total_tokens"].as_u64() {
            let _ = tx.send(StreamEvent::Usage(total as usize));
        }
        Ok(true)
    })?;
    if !pending_calls.is_empty() && !cancel.load(Ordering::Relaxed) {
        let calls: Vec<ToolCall> = pending_calls
            .into_iter()
            .map(|(i, (id, name, args_str))| ToolCall {
                id: if id.is_empty() { format!("call_{i}") } else { id },
                name,
                args: serde_json::from_str(&args_str).unwrap_or_else(|_| json!({})),
            })
            .collect();
        let _ = tx.send(StreamEvent::ToolCalls(calls));
    }
    Ok(())
}
fn stream_anthropic(
    model: &'static ModelSpec,
    effort: Effort,
    system_prompt: &str,
    messages: &[ChatMessage],
    tools: &[Value],
    api_key: &str,
    cancel: &AtomicBool,
    tx: &Sender<StreamEvent>,
) -> Result<(), String> {
    let mut msgs = Vec::new();
    for m in messages {
        match m.role {
            Role::User => msgs.push(json!({ "role": "user", "content": m.text })),
            Role::Assistant => {
                let mut blocks = Vec::new();
                if !m.text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": m.text }));
                }
                for tc in &m.tool_calls {
                    blocks.push(json!({ "type": "tool_use", "id": tc.id, "name": tc.name, "input": tc.args }));
                }
                if blocks.is_empty() {
                    blocks.push(json!({ "type": "text", "text": " " }));
                }
                msgs.push(json!({ "role": "assistant", "content": blocks }));
            }
            Role::Tool => {
                msgs.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": m.tool_call_id.as_deref().unwrap_or("toolu_0"),
                        "content": m.text
                    }]
                }));
            }
        }
    }
    let an_tools: Vec<Value> = tools
        .iter()
        .map(|t| json!({ "name": t["name"], "description": t["description"], "input_schema": t["parameters"] }))
        .collect();
    let mut body = json!({
        "model": model.id,
        "system": system_prompt,
        "max_tokens": 8192,
        "messages": msgs,
        "tools": an_tools,
        "stream": true
    });
    if model.supports_effort {
        let budget = match effort {
            Effort::Low => 2048,
            Effort::Medium => 8192,
            Effort::High => 16384,
        };
        body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
        body["max_tokens"] = json!(budget + 8192);
    }
    let payload = serde_json::to_string(&body).map_err(|e| e.to_string())?;
    let resp = ureq::post("https://api.anthropic.com/v1/messages")
        .header("x-api-key", api_key)
        .header("anthropic-version", "2023-06-01")
        .header("Content-Type", "application/json")
        .send(&payload)
        .map_err(|e| e.to_string())?;
    let mut input_tokens = 0usize;
    let mut pending_calls: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
    read_sse(resp.into_body().into_reader(), cancel, |data| {
        let v: Value = serde_json::from_str(data).map_err(|e| e.to_string())?;
        match v["type"].as_str() {
            Some("message_start") => {
                if let Some(t) = v["message"]["usage"]["input_tokens"].as_u64() {
                    input_tokens = t as usize;
                    let _ = tx.send(StreamEvent::Usage(input_tokens));
                }
            }
            Some("content_block_start") => {
                if v["content_block"]["type"].as_str() == Some("tool_use") {
                    let idx = v["index"].as_u64().unwrap_or(0) as usize;
                    let id = v["content_block"]["id"].as_str().unwrap_or("").to_owned();
                    let name = v["content_block"]["name"].as_str().unwrap_or("").to_owned();
                    pending_calls.insert(idx, (id, name, String::new()));
                }
            }
            Some("content_block_delta") => match v["delta"]["type"].as_str() {
                Some("text_delta") => {
                    if let Some(delta) = v["delta"]["text"].as_str() {
                        let _ = tx.send(StreamEvent::Delta(delta.to_owned()));
                    }
                }
                Some("input_json_delta") => {
                    let idx = v["index"].as_u64().unwrap_or(0) as usize;
                    if let (Some(entry), Some(partial)) = (pending_calls.get_mut(&idx), v["delta"]["partial_json"].as_str()) {
                        entry.2.push_str(partial);
                    }
                }
                _ => {}
            },
            Some("message_delta") => {
                if let Some(out) = v["usage"]["output_tokens"].as_u64() {
                    let _ = tx.send(StreamEvent::Usage(input_tokens + out as usize));
                }
            }
            Some("message_stop") => return Ok(false),
            Some("error") => return Err(v["error"]["message"].as_str().unwrap_or("Anthropic error").to_owned()),
            _ => {}
        }
        Ok(true)
    })?;
    if !pending_calls.is_empty() && !cancel.load(Ordering::Relaxed) {
        let calls: Vec<ToolCall> = pending_calls
            .into_iter()
            .map(|(i, (id, name, args_str))| ToolCall {
                id: if id.is_empty() { format!("toolu_{i}") } else { id },
                name,
                args: serde_json::from_str(&args_str).unwrap_or_else(|_| json!({})),
            })
            .collect();
        let _ = tx.send(StreamEvent::ToolCalls(calls));
    }
    Ok(())
}
fn stream_gemini(
    model: &'static ModelSpec,
    effort: Effort,
    system_prompt: &str,
    messages: &[ChatMessage],
    tools: &[Value],
    api_key: &str,
    cancel: &AtomicBool,
    tx: &Sender<StreamEvent>,
) -> Result<(), String> {
    let mut contents = Vec::new();
    for m in messages {
        match m.role {
            Role::User => contents.push(json!({ "role": "user", "parts": [{ "text": m.text }] })),
            Role::Assistant => {
                let mut parts = Vec::new();
                if !m.text.is_empty() {
                    parts.push(json!({ "text": m.text }));
                }
                for tc in &m.tool_calls {
                    parts.push(json!({ "functionCall": { "name": tc.name, "args": tc.args } }));
                }
                if !parts.is_empty() {
                    contents.push(json!({ "role": "model", "parts": parts }));
                }
            }
            Role::Tool => {
                contents.push(json!({
                    "role": "user",
                    "parts": [{
                        "functionResponse": {
                            "name": m.tool_name.as_deref().unwrap_or("tool"),
                            "response": { "result": m.text }
                        }
                    }]
                }));
            }
        }
    }
    let mut body = json!({
        "systemInstruction": { "parts": [{ "text": system_prompt }] },
        "contents": contents,
        "tools": [{ "functionDeclarations": tools }]
    });
    if model.supports_effort {
        let budget = match effort {
            Effort::Low => 1024,
            Effort::Medium => 8192,
            Effort::High => 24576,
        };
        body["generationConfig"] = json!({ "thinkingConfig": { "thinkingBudget": budget } });
    }
    let url = format!("https://generativelanguage.googleapis.com/v1beta/models/{}:streamGenerateContent?alt=sse&key={}", model.id, api_key);
    let payload = serde_json::to_string(&body).map_err(|e| e.to_string())?;
    let resp = ureq::post(&url)
        .header("Content-Type", "application/json")
        .send(&payload)
        .map_err(|e| e.to_string())?;
    let mut calls = Vec::new();
    read_sse(resp.into_body().into_reader(), cancel, |data| {
        let v: Value = serde_json::from_str(data).map_err(|e| e.to_string())?;
        if let Some(parts) = v["candidates"][0]["content"]["parts"].as_array() {
            for part in parts {
                if part["thought"].as_bool() == Some(true) {
                    continue;
                }
                if let Some(text) = part["text"].as_str() {
                    let _ = tx.send(StreamEvent::Delta(text.to_owned()));
                }
                if let Some(fc) = part.get("functionCall") {
                    if let Some(name) = fc["name"].as_str() {
                        calls.push(ToolCall {
                            id: format!("gem_{}", calls.len()),
                            name: name.to_owned(),
                            args: fc.get("args").cloned().unwrap_or_else(|| json!({})),
                        });
                    }
                }
            }
        }
        if let Some(total) = v["usageMetadata"]["totalTokenCount"].as_u64() {
            let _ = tx.send(StreamEvent::Usage(total as usize));
        }
        Ok(true)
    })?;
    if !calls.is_empty() && !cancel.load(Ordering::Relaxed) {
        let _ = tx.send(StreamEvent::ToolCalls(calls));
    }
    Ok(())
}
fn read_sse<R: std::io::Read>(reader: R, cancel: &AtomicBool, mut on_data: impl FnMut(&str) -> Result<bool, String>) -> Result<(), String> {
    let mut lines = BufReader::new(reader).lines();
    let mut data_buf = String::new();
    while !cancel.load(Ordering::Relaxed) {
        let Some(line) = lines.next() else { break };
        let line = line.map_err(|e| e.to_string())?;
        if line.is_empty() {
            if !data_buf.is_empty() {
                let keep_going = on_data(data_buf.trim())?;
                data_buf.clear();
                if !keep_going {
                    break;
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            if !data_buf.is_empty() {
                data_buf.push('\n');
            }
            data_buf.push_str(rest.trim_start());
        }
    }
    Ok(())
}
pub fn transcribe_voice() -> Result<String, String> {
    #[cfg(windows)]
    {
        let script = r#"
Add-Type -AssemblyName System.Speech
$r = New-Object System.Speech.Recognition.SpeechRecognitionEngine
$r.SetInputToDefaultAudioDevice()
$r.LoadGrammar((New-Object System.Speech.Recognition.DictationGrammar))
$res = $r.Recognize([TimeSpan]::FromSeconds(10))
if ($res) { [Console]::Out.Write($res.Text) }
"#;
        let out = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            return Err(if err.is_empty() { "Speech recognition failed".into() } else { err });
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }
    #[cfg(not(windows))]
    {
        Err("Voice input is only available on Windows".into())
    }
}
