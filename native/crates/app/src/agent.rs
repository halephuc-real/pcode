use std::io::{BufRead, BufReader};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use serde_json::{Value, json};
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Anthropic,
    OpenAI,
    Gemini,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Effort {
    Low,
    Medium,
    High,
}
impl Effort {
    pub fn label(self) -> &'static str {
        match self {
            Effort::Low => "Low",
            Effort::Medium => "Medium",
            Effort::High => "High",
        }
    }
    pub fn api_value(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
        }
    }
    pub fn next(self) -> Self {
        match self {
            Effort::Low => Effort::Medium,
            Effort::Medium => Effort::High,
            Effort::High => Effort::Low,
        }
    }
}
#[derive(Clone, Copy)]
pub struct ModelSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub provider: Provider,
    pub context_window: usize,
    pub supports_effort: bool,
}
pub const MODELS: &[ModelSpec] = &[
    ModelSpec { id: "claude-sonnet-4-6", label: "Claude Sonnet 4.6", provider: Provider::Anthropic, context_window: 200_000, supports_effort: true },
    ModelSpec { id: "claude-opus-4-6", label: "Claude Opus 4.6", provider: Provider::Anthropic, context_window: 200_000, supports_effort: true },
    ModelSpec { id: "gpt-5.4", label: "GPT-5.4", provider: Provider::OpenAI, context_window: 400_000, supports_effort: true },
    ModelSpec { id: "gpt-4.1", label: "GPT-4.1", provider: Provider::OpenAI, context_window: 1_000_000, supports_effort: false },
    ModelSpec { id: "gemini-2.5-pro", label: "Gemini 2.5 Pro", provider: Provider::Gemini, context_window: 1_000_000, supports_effort: true },
    ModelSpec { id: "gemini-2.5-flash", label: "Gemini 2.5 Flash", provider: Provider::Gemini, context_window: 1_000_000, supports_effort: false },
];
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}
#[derive(Clone)]
pub struct ChatMessage {
    pub role: Role,
    pub text: String,
}
pub enum StreamEvent {
    Delta(String),
    Usage(usize),
    Done,
    Error(String),
}
pub struct AgentState {
    pub messages: Vec<ChatMessage>,
    pub model_index: usize,
    pub effort: Effort,
    pub reported_tokens: usize,
    pub streaming: bool,
    pub listening: bool,
    pub cancel: Option<Arc<AtomicBool>>,
    pub status: Option<String>,
}
impl Default for AgentState {
    fn default() -> Self {
        Self {
            messages: Vec::new(),
            model_index: 0,
            effort: Effort::Medium,
            reported_tokens: 0,
            streaming: false,
            listening: false,
            cancel: None,
            status: None,
        }
    }
}
impl AgentState {
    pub fn model(&self) -> &'static ModelSpec {
        MODELS.get(self.model_index).unwrap_or(&MODELS[0])
    }
    pub fn set_model(&mut self, index: usize) {
        if index < MODELS.len() {
            self.model_index = index;
        }
    }
    pub fn cycle_effort(&mut self) {
        if self.model().supports_effort {
            self.effort = self.effort.next();
        }
    }
    pub fn used_tokens(&self, draft: &str) -> usize {
        let draft_tokens = estimate_tokens(draft);
        if self.reported_tokens > 0 {
            self.reported_tokens + draft_tokens
        } else {
            self.messages.iter().map(|m| estimate_tokens(&m.text) + 4).sum::<usize>() + draft_tokens
        }
    }
    pub fn context_ratio(&self, draft: &str) -> f32 {
        let max = self.model().context_window.max(1) as f32;
        (self.used_tokens(draft) as f32 / max).clamp(0.0, 1.0)
    }
    pub fn context_label(&self, draft: &str) -> String {
        let used = self.used_tokens(draft);
        let max = self.model().context_window;
        let pct = (self.context_ratio(draft) * 100.0).round() as usize;
        format!("{} / {} ({pct}%)", format_tokens(used), format_tokens(max))
    }
    pub fn stop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.streaming = false;
    }
    pub fn clear(&mut self) {
        self.stop();
        self.messages.clear();
        self.reported_tokens = 0;
        self.status = None;
    }
}
fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() { 0 } else { text.len().div_ceil(4) }
}
fn format_tokens(n: usize) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}
pub fn env_key_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Anthropic => "ANTHROPIC_API_KEY",
        Provider::OpenAI => "OPENAI_API_KEY",
        Provider::Gemini => "GEMINI_API_KEY",
    }
}
pub fn stream_chat(model: &'static ModelSpec, effort: Effort, messages: Vec<ChatMessage>, api_key: String, cancel: Arc<AtomicBool>, tx: Sender<StreamEvent>) {
    if api_key.trim().is_empty() {
        let _ = tx.send(StreamEvent::Error(format!("Missing {} or agent.apiKey", env_key_name(model.provider))));
        let _ = tx.send(StreamEvent::Done);
        return;
    }
    let result = match model.provider {
        Provider::Anthropic => stream_anthropic(model, effort, &messages, &api_key, &cancel, &tx),
        Provider::OpenAI => stream_openai(model, effort, &messages, &api_key, &cancel, &tx),
        Provider::Gemini => stream_gemini(model, effort, &messages, &api_key, &cancel, &tx),
    };
    if let Err(err) = result {
        if !cancel.load(Ordering::Relaxed) {
            let _ = tx.send(StreamEvent::Error(err));
        }
    }
    let _ = tx.send(StreamEvent::Done);
}
fn stream_openai(model: &'static ModelSpec, effort: Effort, messages: &[ChatMessage], api_key: &str, cancel: &AtomicBool, tx: &Sender<StreamEvent>) -> Result<(), String> {
    let msgs: Vec<Value> = messages.iter().map(|m| json!({ "role": match m.role { Role::User => "user", Role::Assistant => "assistant" }, "content": m.text })).collect();
    let mut body = json!({ "model": model.id, "messages": msgs, "stream": true, "stream_options": { "include_usage": true } });
    if model.supports_effort {
        body["reasoning_effort"] = json!(effort.api_value());
    }
    let resp = ureq::post("https://api.openai.com/v1/chat/completions")
        .header("Authorization", &format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .send_json(&body)
        .map_err(|e| e.to_string())?;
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
        if let Some(total) = v["usage"]["total_tokens"].as_u64() {
            let _ = tx.send(StreamEvent::Usage(total as usize));
        }
        Ok(true)
    })
}
fn stream_anthropic(model: &'static ModelSpec, effort: Effort, messages: &[ChatMessage], api_key: &str, cancel: &AtomicBool, tx: &Sender<StreamEvent>) -> Result<(), String> {
    let msgs: Vec<Value> = messages.iter().map(|m| json!({ "role": match m.role { Role::User => "user", Role::Assistant => "assistant" }, "content": m.text })).collect();
    let mut body = json!({ "model": model.id, "max_tokens": 8192, "messages": msgs, "stream": true });
    if model.supports_effort {
        let budget = match effort {
            Effort::Low => 2048,
            Effort::Medium => 8192,
            Effort::High => 16384,
        };
        body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
        body["max_tokens"] = json!(budget + 8192);
    }
    let resp = ureq::post("https://api.anthropic.com/v1/messages")
        .header("x-api-key", api_key)
        .header("anthropic-version", "2023-06-01")
        .header("Content-Type", "application/json")
        .send_json(&body)
        .map_err(|e| e.to_string())?;
    let mut input_tokens = 0usize;
    read_sse(resp.into_body().into_reader(), cancel, |data| {
        let v: Value = serde_json::from_str(data).map_err(|e| e.to_string())?;
        match v["type"].as_str() {
            Some("message_start") => {
                if let Some(t) = v["message"]["usage"]["input_tokens"].as_u64() {
                    input_tokens = t as usize;
                    let _ = tx.send(StreamEvent::Usage(input_tokens));
                }
            }
            Some("content_block_delta") => {
                if v["delta"]["type"].as_str() == Some("text_delta") {
                    if let Some(delta) = v["delta"]["text"].as_str() {
                        let _ = tx.send(StreamEvent::Delta(delta.to_owned()));
                    }
                }
            }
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
    })
}
fn stream_gemini(model: &'static ModelSpec, effort: Effort, messages: &[ChatMessage], api_key: &str, cancel: &AtomicBool, tx: &Sender<StreamEvent>) -> Result<(), String> {
    let contents: Vec<Value> = messages.iter().map(|m| json!({ "role": match m.role { Role::User => "user", Role::Assistant => "model" }, "parts": [{ "text": m.text }] })).collect();
    let mut body = json!({ "contents": contents });
    if model.supports_effort {
        let budget = match effort {
            Effort::Low => 1024,
            Effort::Medium => 8192,
            Effort::High => 24576,
        };
        body["generationConfig"] = json!({ "thinkingConfig": { "thinkingBudget": budget } });
    }
    let url = format!("https://generativelanguage.googleapis.com/v1beta/models/{}:streamGenerateContent?alt=sse&key={}", model.id, api_key);
    let resp = ureq::post(&url)
        .header("Content-Type", "application/json")
        .send_json(&body)
        .map_err(|e| e.to_string())?;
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
            }
        }
        if let Some(total) = v["usageMetadata"]["totalTokenCount"].as_u64() {
            let _ = tx.send(StreamEvent::Usage(total as usize));
        }
        Ok(true)
    })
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
