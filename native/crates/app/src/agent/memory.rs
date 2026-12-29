use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};
use super::{ChatMessage, Role};
pub const SOFT_COMPACT_RATIO: f32 = 0.72;
pub const HARD_COMPACT_RATIO: f32 = 0.90;
pub const RECENT_WINDOW_TURNS: usize = 6;
const MAX_OLD_TOOL_CHARS: usize = 1200;
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct FileNote {
    pub path: String,
    pub role: String,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct PinnedGoal {
    pub first_prompt: String,
    pub latest_prompt: String,
    pub scope: String,
    pub forbidden: Vec<String>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct WorkingState {
    pub topic_tag: String,
    pub touched_files: Vec<FileNote>,
    pub decisions_locked: Vec<String>,
    pub open_blockers: Vec<String>,
    pub recent_commands: Vec<String>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Checkpoint {
    pub id: String,
    pub topic_tag: String,
    pub intent_and_scope: String,
    pub decisions_locked: Vec<String>,
    pub artifacts_and_diffs: Vec<FileNote>,
    pub open_threads: Vec<String>,
    pub file_pointers: Vec<String>,
    pub raw_turn_count: usize,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct MemoryIndexEntry {
    pub id: String,
    pub topic_tag: String,
    pub files: Vec<String>,
    pub summary: String,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct AgentMemory {
    pub pinned: PinnedGoal,
    pub working: WorkingState,
    pub checkpoints: Vec<Checkpoint>,
    pub compaction_pending: bool,
    pub topic_warning: Option<String>,
    pub compactions_count: usize,
}
impl AgentMemory {
    pub fn memory_dir(workspace: &Path) -> PathBuf {
        workspace.join(".pcode").join("agent-memory")
    }
    pub fn load(workspace: &Path) -> Self {
        let dir = Self::memory_dir(workspace);
        let pinned = fs::read_to_string(dir.join("pinned_goal.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let working = fs::read_to_string(dir.join("working_state.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let mut checkpoints = Vec::new();
        if let Ok(entries) = fs::read_dir(dir.join("checkpoints")) {
            let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json")).collect();
            paths.sort();
            for p in paths {
                if let Ok(text) = fs::read_to_string(&p) {
                    if let Ok(cp) = serde_json::from_str::<Checkpoint>(&text) {
                        checkpoints.push(cp);
                    }
                }
            }
        }
        let compactions_count = checkpoints.len();
        Self { pinned, working, checkpoints, compaction_pending: false, topic_warning: None, compactions_count }
    }
    pub fn persist(&self, workspace: &Path) {
        let dir = Self::memory_dir(workspace);
        let cp_dir = dir.join("checkpoints");
        if fs::create_dir_all(&cp_dir).is_err() {
            return;
        }
        if let Ok(json) = serde_json::to_string_pretty(&self.pinned) {
            let _ = fs::write(dir.join("pinned_goal.json"), json);
        }
        let _ = fs::write(dir.join("pinned_goal.md"), self.pinned_markdown());
        if let Ok(json) = serde_json::to_string_pretty(&self.working) {
            let _ = fs::write(dir.join("working_state.json"), json);
        }
        let mut index = Vec::with_capacity(self.checkpoints.len());
        for cp in &self.checkpoints {
            let cp_json_path = cp_dir.join(format!("{}.json", cp.id));
            if !cp_json_path.exists() {
                if let Ok(json) = serde_json::to_string_pretty(cp) {
                    let _ = fs::write(&cp_json_path, json);
                }
                let _ = fs::write(cp_dir.join(format!("{}.md", cp.id)), checkpoint_markdown(cp));
            }
            index.push(MemoryIndexEntry {
                id: cp.id.clone(),
                topic_tag: cp.topic_tag.clone(),
                files: cp.artifacts_and_diffs.iter().map(|f| f.path.clone()).collect(),
                summary: cp.intent_and_scope.clone(),
            });
        }
        if let Ok(json) = serde_json::to_string_pretty(&index) {
            let _ = fs::write(dir.join("index.json"), json);
        }
    }
    pub fn on_user_prompt(&mut self, prompt: &str, messages: &mut Vec<ChatMessage>, workspace: &Path) {
        let cleaned = prompt.trim();
        if cleaned.is_empty() {
            return;
        }
        let new_topic = extract_topic_tag(cleaned);
        if self.pinned.first_prompt.is_empty() {
            self.pinned.first_prompt = cleaned.to_owned();
            self.pinned.scope = cleaned.chars().take(180).collect();
            self.working.topic_tag = new_topic.clone();
        } else if !self.working.topic_tag.is_empty() && topic_shifted(&self.working.topic_tag, &new_topic, cleaned) {
            let prev = self.working.topic_tag.clone();
            if messages.len() > 2 {
                self.compact_messages(messages, workspace, true);
            }
            self.working.topic_tag = new_topic.clone();
            self.topic_warning = Some(format!("Topic changed: {prev} -> {new_topic}"));
        } else {
            self.topic_warning = None;
        }
        self.pinned.latest_prompt = cleaned.to_owned();
        for rule in extract_forbidden_rules(cleaned) {
            if !self.pinned.forbidden.contains(&rule) {
                self.pinned.forbidden.push(rule);
            }
        }
        for dec in extract_decisions(cleaned) {
            self.record_decision(&dec);
        }
        self.persist(workspace);
    }
    pub fn record_file_touch(&mut self, path: &str, role: &str) {
        if let Some(existing) = self.working.touched_files.iter_mut().find(|f| f.path == path) {
            existing.role = role.to_owned();
        } else {
            self.working.touched_files.push(FileNote { path: path.to_owned(), role: role.to_owned() });
        }
    }
    pub fn record_command(&mut self, cmd: &str, ok: bool) {
        let entry = format!("{} [{}]", cmd.chars().take(100).collect::<String>(), if ok { "ok" } else { "err" });
        self.working.recent_commands.push(entry);
        if self.working.recent_commands.len() > 8 {
            let excess = self.working.recent_commands.len() - 8;
            self.working.recent_commands.drain(0..excess);
        }
    }
    pub fn record_blocker(&mut self, blocker: &str) {
        let b: String = blocker.chars().take(160).collect();
        if !b.is_empty() && !self.working.open_blockers.contains(&b) {
            self.working.open_blockers.push(b);
            if self.working.open_blockers.len() > 8 {
                self.working.open_blockers.remove(0);
            }
        }
    }
    pub fn record_decision(&mut self, decision: &str) {
        let d: String = decision.chars().take(160).collect();
        if !d.is_empty() && !self.working.decisions_locked.contains(&d) {
            self.working.decisions_locked.push(d);
        }
    }
    pub fn maybe_compact(&mut self, ratio: f32, messages: &mut Vec<ChatMessage>, workspace: &Path) {
        if ratio >= HARD_COMPACT_RATIO {
            prune_old_tool_outputs(messages, RECENT_WINDOW_TURNS);
            self.compact_messages(messages, workspace, false);
            self.compaction_pending = false;
        } else if self.compaction_pending {
            self.compact_messages(messages, workspace, false);
            self.compaction_pending = false;
        } else if ratio >= SOFT_COMPACT_RATIO {
            self.compaction_pending = true;
        }
    }
    pub fn compact_messages(&mut self, messages: &mut Vec<ChatMessage>, workspace: &Path, topic_boundary: bool) -> Option<String> {
        let keep = if topic_boundary { 0 } else { RECENT_WINDOW_TURNS };
        if messages.len() <= keep {
            return None;
        }
        let fold_end = messages.len() - keep;
        let folded: Vec<ChatMessage> = messages.drain(0..fold_end).collect();
        if folded.is_empty() {
            return None;
        }
        let id = format!("cp-{:03}", self.checkpoints.len() + 1);
        let mut decisions = self.working.decisions_locked.clone();
        let mut blockers = self.working.open_blockers.clone();
        let mut pointers = Vec::new();
        for msg in &folded {
            for line in msg.text.lines() {
                let t = line.trim();
                if (t.contains("decided") || t.contains("chose") || t.contains("using ") || t.contains("chốt")) && decisions.len() < 10 {
                    let s: String = t.chars().take(140).collect();
                    if !decisions.contains(&s) {
                        decisions.push(s);
                    }
                }
                if (t.contains("error") || t.contains("failed") || t.contains("ERR") || t.contains("panic")) && blockers.len() < 8 {
                    let s: String = t.chars().take(140).collect();
                    if !blockers.contains(&s) {
                        blockers.push(s);
                    }
                }
                for token in t.split_whitespace() {
                    if (token.contains("::") || token.ends_with(".rs") || token.ends_with(".ts") || token.ends_with(".toml")) && token.len() < 120 && pointers.len() < 16 {
                        let clean = token.trim_matches(|c: char| matches!(c, '`' | ',' | ';' | '(' | ')' | '"' | '\'')).to_owned();
                        if !clean.is_empty() && !pointers.contains(&clean) {
                            pointers.push(clean);
                        }
                    }
                }
            }
        }
        let cp = Checkpoint {
            id: id.clone(),
            topic_tag: if self.working.topic_tag.is_empty() { "general".into() } else { self.working.topic_tag.clone() },
            intent_and_scope: if self.pinned.scope.is_empty() { self.pinned.first_prompt.chars().take(180).collect() } else { self.pinned.scope.clone() },
            decisions_locked: decisions,
            artifacts_and_diffs: self.working.touched_files.clone(),
            open_threads: blockers,
            file_pointers: pointers,
            raw_turn_count: folded.len(),
        };
        self.checkpoints.push(cp);
        self.compactions_count += 1;
        self.persist(workspace);
        Some(id)
    }
    pub fn pinned_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("# Pinned Goal\n");
        if !self.pinned.first_prompt.is_empty() {
            out.push_str(&format!("Initial Request: {}\n", self.pinned.first_prompt));
        }
        if !self.pinned.latest_prompt.is_empty() && self.pinned.latest_prompt != self.pinned.first_prompt {
            out.push_str(&format!("Latest Request: {}\n", self.pinned.latest_prompt));
        }
        if !self.pinned.forbidden.is_empty() {
            out.push_str("Constraints:\n");
            for f in &self.pinned.forbidden {
                out.push_str(&format!("- {f}\n"));
            }
        }
        out
    }
    pub fn working_summary(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("Topic: {}\n", if self.working.topic_tag.is_empty() { "none" } else { &self.working.topic_tag }));
        if !self.working.touched_files.is_empty() {
            out.push_str("Touched Files:\n");
            for f in &self.working.touched_files {
                out.push_str(&format!("- {}: {}\n", f.path, f.role));
            }
        }
        if !self.working.decisions_locked.is_empty() {
            out.push_str("Decisions Locked:\n");
            for d in &self.working.decisions_locked {
                out.push_str(&format!("- {d}\n"));
            }
        }
        if !self.working.open_blockers.is_empty() {
            out.push_str("Open Blockers:\n");
            for b in &self.working.open_blockers {
                out.push_str(&format!("- {b}\n"));
            }
        }
        if !self.working.recent_commands.is_empty() {
            out.push_str("Recent Commands:\n");
            for c in &self.working.recent_commands {
                out.push_str(&format!("- {c}\n"));
            }
        }
        out
    }
    pub fn build_system_prompt(&self, workspace: &Path, plan_mode: bool) -> String {
        let mut s = String::new();
        s.push_str("You are PCode Agent, an autonomous coding and computer-control agent inside PCode IDE.\n");
        s.push_str(&format!("Workspace: {}\n", workspace.display()));
        if plan_mode {
            s.push_str("MODE: PLAN ONLY. Analyze the codebase using read-only tools and output a concise, concrete implementation plan. Do NOT modify files or run mutating commands.\n");
        } else {
            s.push_str("MODE: AGENT. Use tools to inspect, edit, run commands, verify diagnostics, and complete the user's request end-to-end.\n");
        }
        s.push_str("RE-GROUNDING RULE: Compaction summaries are lossy. Always trust Pinned Goal, live disk files via read_file, and immutable snapshots via read_checkpoint over any summary.\n");
        if !self.pinned.first_prompt.is_empty() {
            s.push_str("\n[LAYER 1: PINNED GOAL (POST-COMPACTION ANCHOR)]\n");
            s.push_str(&self.pinned_markdown());
        }
        if !self.working.touched_files.is_empty() || !self.working.decisions_locked.is_empty() || !self.working.open_blockers.is_empty() || !self.working.recent_commands.is_empty() {
            s.push_str("\n[LAYER 2: WORKING STATE]\n");
            s.push_str(&self.working_summary());
        }
        if !self.checkpoints.is_empty() {
            s.push_str("\n[LAYER 3: COMPACTED HISTORY (CALL read_checkpoint FOR FULL SNAPSHOT)]\n");
            let start = self.checkpoints.len().saturating_sub(4);
            for cp in &self.checkpoints[start..] {
                s.push_str(&checkpoint_markdown(cp));
            }
        }
        s
    }
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}
pub fn rehydrate_checkpoint(workspace: &Path, id: &str) -> Result<String, String> {
    let clean = id.trim().trim_end_matches(".json").trim_end_matches(".md");
    if clean.is_empty() || clean.contains('/') || clean.contains('\\') || clean.contains("..") {
        return Err("Invalid checkpoint id".into());
    }
    let cp_dir = AgentMemory::memory_dir(workspace).join("checkpoints");
    let json_path = cp_dir.join(format!("{clean}.json"));
    if json_path.exists() {
        return fs::read_to_string(&json_path).map_err(|e| e.to_string());
    }
    let index_path = AgentMemory::memory_dir(workspace).join("index.json");
    if index_path.exists() {
        let index = fs::read_to_string(&index_path).unwrap_or_default();
        return Err(format!("Checkpoint {clean} not found. Available:\n{index}"));
    }
    Err(format!("Checkpoint {clean} not found"))
}
pub fn checkpoint_markdown(cp: &Checkpoint) -> String {
    let mut out = format!("## Checkpoint {} [topic: {}] ({} turns)\n", cp.id, cp.topic_tag, cp.raw_turn_count);
    out.push_str(&format!("- Intent & Scope: {}\n", cp.intent_and_scope));
    if !cp.decisions_locked.is_empty() {
        out.push_str(&format!("- Decisions Locked: {}\n", cp.decisions_locked.join(" | ")));
    }
    if !cp.artifacts_and_diffs.is_empty() {
        let files: Vec<String> = cp.artifacts_and_diffs.iter().map(|f| format!("{} ({})", f.path, f.role)).collect();
        out.push_str(&format!("- Artifacts & Diffs: {}\n", files.join("; ")));
    }
    if !cp.open_threads.is_empty() {
        out.push_str(&format!("- Open Threads & Blockers: {}\n", cp.open_threads.join(" | ")));
    }
    if !cp.file_pointers.is_empty() {
        out.push_str(&format!("- File Pointers: {}\n", cp.file_pointers.join(", ")));
    }
    out
}
fn prune_old_tool_outputs(messages: &mut [ChatMessage], keep_recent: usize) {
    let limit = messages.len().saturating_sub(keep_recent);
    for msg in &mut messages[..limit] {
        if msg.role == Role::Tool && msg.text.len() > MAX_OLD_TOOL_CHARS {
            let head: String = msg.text.chars().take(400).collect();
            let tail: String = msg.text.chars().rev().take(200).collect::<String>().chars().rev().collect();
            msg.text = format!("{head}\n...[pruned {} chars]...\n{tail}", msg.text.len().saturating_sub(600));
        }
    }
}
fn extract_topic_tag(prompt: &str) -> String {
    let stop: HashSet<&str> = ["the", "and", "for", "with", "that", "this", "from", "into", "please", "make", "cua", "cho", "lam", "hay", "giup", "toi", "can", "mot", "cai", "nay"].into_iter().collect();
    let words: Vec<String> = prompt
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|w| w.len() >= 3 && !stop.contains(*w))
        .take(3)
        .map(str::to_owned)
        .collect();
    if words.is_empty() { "general".into() } else { words.join("-") }
}
fn topic_shifted(old_tag: &str, new_tag: &str, prompt: &str) -> bool {
    if prompt.len() < 24 {
        return false;
    }
    let old_set: HashSet<&str> = old_tag.split('-').collect();
    let new_set: HashSet<&str> = new_tag.split('-').collect();
    let overlap = old_set.intersection(&new_set).count();
    let shift_hint = prompt.to_lowercase().contains("chuyển sang") || prompt.to_lowercase().contains("switch to") || prompt.to_lowercase().contains("new task") || prompt.to_lowercase().contains("đổi task");
    shift_hint || (overlap == 0 && old_set.len() >= 2 && new_set.len() >= 2)
}
fn extract_forbidden_rules(prompt: &str) -> Vec<String> {
    let mut rules = Vec::new();
    for part in prompt.split(['\n', '.', ';']) {
        let p = part.trim();
        let low = p.to_lowercase();
        if low.contains("không ") || low.contains("đừng ") || low.contains("do not ") || low.contains("don't ") || low.contains("never ") || low.contains("no comment") {
            let rule: String = p.chars().take(120).collect();
            if !rule.is_empty() {
                rules.push(rule);
            }
        }
    }
    rules
}
fn extract_decisions(prompt: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in prompt.split(['\n', '.', ';']) {
        let p = part.trim();
        let low = p.to_lowercase();
        if low.contains("chốt ") || low.contains("luôn dùng ") || low.contains("always use ") || low.contains("must use ") {
            let item: String = p.chars().take(120).collect();
            if !item.is_empty() {
                out.push(item);
            }
        }
    }
    out
}
