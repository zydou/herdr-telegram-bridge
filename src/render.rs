//! Transcript rows → outbound messages.
//!
//! The session jsonl's row shapes are modeled with serde so the filtering
//! rules are structural: only a top-level `"type": "assistant"` row
//! deserializes to `Row::Assistant` — Claude Code's "api-request-blob"
//! bookkeeping (which repeats a turn verbatim under role "assistant" with no
//! timestamp) lands in `Row::Ignored` by construction, and a `tool_result`
//! content block never becomes a `Block` at all. Any line that fails to
//! deserialize is skipped, never fatal.
//!
//! The same rows also label the stream: `ai-title`/`agent-name` rows carry
//! the session's title and every row carries its `cwd`. `chunk_meta` reads
//! those without rendering them, along with the newest user-typed message
//! (the title fallback for transcripts Claude Code never names — headless
//! runs, `claude -p`); `backscan_title` recovers both from behind the EOF
//! cursor when a file starts streaming.
//!
//! Each thinking and each text block becomes its own message; adjacent
//! tool_use blocks merge into one until the join would outgrow a rich
//! message. Oversized bodies are split, never silently clipped.

use crate::config::Config;
use crate::footer;
use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// One rich message fits 32768 UTF-8 chars; stay under and leave headroom.
pub const RICH_CHARS: usize = 32000;
/// The per-block detail cap — generous enough for the longest thinking blocks
/// Claude Code actually writes, while leaving room for the footer.
pub const DETAIL_BLOCK_CHARS: usize = RICH_CHARS - 500;
/// Bundles are joined under this; splitting happens with the same slack.
const JOIN_CHARS: usize = RICH_CHARS - 300;
/// How far back a one-time title scan may reach. ai-title rows repeat
/// constantly (a live session writes one per turn or so), so the newest is
/// well within this even for huge transcripts.
const TAIL_BYTES: u64 = 2_000_000;
/// The user-message title fallback: how much of the newest typed prompt
/// stands in for a missing ai-title. Char count, not bytes — CJK input.
const TITLE_CHARS: usize = 30;

/// System-injected user rows that must never become a title: command
/// wrappers, tool stdout echoes, image placeholders, interrupts, hook notes.
/// Anything they share is coincidence of punctuation, not a shape to model —
/// Claude Code formats these, so the prefixes are its surface, and a new
/// wrapper shape would just title a stream with its own noise until trimmed
/// here.
fn user_noise(text: &str) -> bool {
    text.starts_with('<') // <command-name>, <bash-input>, <local-command-*>, …
        || text.starts_with("[Image: ")
        || text.starts_with("[Request interrupted")
        || text.starts_with("[Your previous response")
        || text.starts_with("[File mod")
        || text.starts_with("[Removed")
        || text.starts_with("[Autocompact")
        || text.starts_with("[Compacted")
        || text.starts_with("[Local command")
        || text.starts_with("[Command")
        || text.starts_with("[Task notification")
        || text.starts_with("[API")
        || text.starts_with("[System")
        || text.starts_with("Caveat:")
        || text.starts_with("A session-scoped")
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

impl Usage {
    pub fn get(&self, field: &str) -> Option<u64> {
        match field {
            "input_tokens" => self.input_tokens,
            "cache_read_input_tokens" => self.cache_read_input_tokens,
            "output_tokens" => self.output_tokens,
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "type")]
pub enum Row {
    /// A top-level `"type": "assistant"` line.
    #[serde(rename = "assistant")]
    Assistant {
        #[serde(rename = "isSidechain", default)]
        sidechain: bool,
        timestamp: Option<String>,
        message: Option<AssistantMsg>,
    },
    /// Claude Code writes a `system` row when a turn ends; only the
    /// `turn_duration` subtype says so — the others (compact_boundary, …)
    /// fall through to Ignored by the subtype gate below.
    #[serde(rename = "system")]
    System { subtype: Option<String> },
    /// api-request-blob, user rows and every bookkeeping type — by construction.
    #[serde(other)]
    Ignored,
}

/// The `subtype: "turn_duration"` payload: how long the finished turn ran.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct TurnDuration {
    #[serde(rename = "durationMs")]
    pub duration_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct AssistantMsg {
    role: Option<String>,
    content: Option<serde_json::Value>,
    usage: Option<Usage>,
}

/// One content block: thinking, text, tool_use — anything else is `Ignored`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "type")]
enum Block {
    #[serde(rename = "thinking")]
    Thinking { thinking: String },
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        name: String,
        input: serde_json::Value,
    },
    #[serde(other)]
    Ignored,
}

/// One finished message, ready to send.
#[derive(Clone, Debug, PartialEq)]
pub struct Outbound {
    /// The message body (markdown); the caller appends the footer when sending.
    pub body: String,
    /// The rendered footer, reused verbatim for the plain-text fallback.
    pub footer: String,
    /// Which session this is about — log fields, and the key for the
    /// per-session ordered send lanes.
    pub target: Target,
    /// The block category, for the log's source label.
    pub kind: Kind,
}

/// Where a message lives: the session file it came from. `session` is the
/// transcript's file stem — the send-lane key and the log identity; `title`
/// is the newest `ai-title`/`agent-name` row seen for the session (empty
/// until Claude Code writes one); `folder` is the ~-shortened cwd stamped
/// on the rows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Target {
    pub session: String,
    pub title: String,
    pub folder: String,
}

/// ~-shorten an absolute path for display.
pub fn shorten_home(path: &str, home: &str) -> String {
    if !home.is_empty()
        && let Some(rest) = path.strip_prefix(home)
    {
        return format!("~{rest}");
    }
    path.to_string()
}

/// The metadata that rides alongside content rows. `ai_title`/`agent_name`
/// appear only on their own row types (Claude Code writes them repeatedly
/// while a session runs, carrying the session's display title); `cwd` rides
/// on every content row; `message` rides on user AND assistant rows — only
/// the user rows' content is the typed prompt, so the row type gates that
/// read (an assistant row's text blocks are the reply itself and must never
/// become the title).
#[derive(Deserialize)]
struct MetaRow {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default, rename = "aiTitle")]
    ai_title: Option<String>,
    #[serde(default, rename = "agentName")]
    agent_name: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    message: Option<UserMsg>,
    #[serde(default, rename = "isMeta")]
    is_meta: bool,
    #[serde(default, rename = "isCompactSummary")]
    is_compact_summary: bool,
}

/// The `message` field of a user row, modeled only as far as the title
/// fallback needs: content is either a typed prompt string or a block array.
#[derive(Deserialize)]
struct UserMsg {
    #[serde(default)]
    content: Option<serde_json::Value>,
}

impl UserMsg {
    /// The typed-prompt candidates this row carries, in order. A string
    /// content is the prompt itself; a text block inside the array is one
    /// (interrupt notices, command echoes and the like are filtered by
    /// `user_noise` upstream).
    fn texts(&self) -> Vec<String> {
        match &self.content {
            Some(serde_json::Value::String(s)) => vec![s.clone()],
            Some(serde_json::Value::Array(items)) => items
                .iter()
                .filter_map(|b| b.get("text"))
                .filter_map(|t| t.as_str())
                .map(String::from)
                .collect(),
            _ => vec![],
        }
    }
}

/// The newest title, cwd and user prompt a chunk mentions, None when it says
/// nothing. Title/cwd rows never render — they only label the session.
pub fn chunk_meta(chunk: &str) -> (Option<String>, Option<String>, Option<String>) {
    let mut title = None;
    let mut cwd = None;
    let mut user_msg = None;
    for line in chunk.lines() {
        let Ok(m) = serde_json::from_str::<MetaRow>(line) else {
            continue;
        };
        if let Some(t) = m.ai_title.or(m.agent_name).filter(|t| !t.trim().is_empty()) {
            title = Some(t);
        }
        if let Some(c) = m.cwd.filter(|c| !c.is_empty()) {
            cwd = Some(c);
        }
        if m.kind.as_deref() == Some("user")
            && !m.is_meta
            && !m.is_compact_summary
            && let Some(msg) = m.message
        {
            for t in msg.texts() {
                if !t.trim().is_empty() && !user_noise(&t) {
                    user_msg = Some(t);
                }
            }
        }
    }
    (title, cwd, user_msg)
}

/// The newest title or typed prompt in a transcript's tail. A session that
/// was already running before the daemon attached has its title rows behind
/// the EOF cursor; this one-time backward scan recovers the label so the
/// first messages of a freshly attached stream aren't anonymous.
pub fn backscan_title(path: &Path) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let size = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(size.saturating_sub(TAIL_BYTES)))
        .ok()?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes).ok()?;
    for line in String::from_utf8_lossy(&bytes).lines().rev() {
        if let Ok(m) = serde_json::from_str::<MetaRow>(line) {
            if let Some(t) = m.ai_title.or(m.agent_name).filter(|t| !t.trim().is_empty()) {
                return Some(t);
            }
            if m.kind.as_deref() == Some("user")
                && !m.is_meta
                && !m.is_compact_summary
                && let Some(msg) = m.message
                && let Some(t) = msg
                    .texts()
                    .into_iter()
                    .rev()
                    .find(|t| !t.trim().is_empty() && !user_noise(t))
            {
                return Some(t);
            }
        }
    }
    None
}

/// The title fallback: the newest typed prompt's leading chars, newlines
/// flattened — a footer line cannot hold a paragraph.
pub fn fallback_title(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(TITLE_CHARS).collect()
}

/// Parse one jsonl line; None on unparseable input (skipped, never fatal).
pub fn parse_row(line: &str) -> Option<Row> {
    serde_json::from_str(line).ok()
}

/// Which outbound stream a message belongs to; also the footer emoji and the
/// log label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Thinking,
    Text,
    ToolUse,
    TurnDone,
}

impl Kind {
    pub fn emoji(self) -> &'static str {
        match self {
            Kind::Thinking => "💭",
            Kind::Text => "⏳",
            Kind::ToolUse => "🔧",
            Kind::TurnDone => "✅",
        }
    }
}

/// Human-span for a turn duration: "74m", "1h 23m", "8s" — minutes and
/// seconds, one space, no sub-second noise.
fn span(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        return format!("{secs}s");
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins}m");
    }
    format!("{}h {:02}m", mins / 60, mins % 60)
}

/// Render one assistant row into (kind, body, usage) sections. Empty when the
/// row isn't a main-thread assistant turn or nothing passes the category
/// whitelist.
fn sections(row: &Row, enabled: &HashSet<String>) -> Vec<(Kind, String, Usage)> {
    let Row::Assistant {
        sidechain, message, ..
    } = row
    else {
        return vec![];
    };
    if *sidechain {
        return vec![];
    }
    let Some(msg) = message else { return vec![] };
    if msg.role.as_deref() != Some("assistant") {
        return vec![];
    }
    let Some(serde_json::Value::Array(items)) = &msg.content else {
        return vec![]; // a bare string here would iterate characters and silently drop
    };
    let usage = msg.usage.clone().unwrap_or_default();

    let mut out = Vec::new();
    for item in items {
        let Ok(block) = serde_json::from_value::<Block>(item.clone()) else {
            continue;
        };
        match block {
            Block::Thinking { thinking } => {
                let t = thinking.trim();
                if !t.is_empty() && enabled.contains("thinking") {
                    out.push((Kind::Thinking, clip(t, DETAIL_BLOCK_CHARS), usage.clone()));
                }
            }
            Block::Text { text } => {
                let t = text.trim();
                if !t.is_empty() && enabled.contains("text") {
                    out.push((Kind::Text, clip(t, DETAIL_BLOCK_CHARS), usage.clone()));
                }
            }
            Block::ToolUse { name, input } => {
                if enabled.contains("tool_use") {
                    let args = serde_json::to_string_pretty(&input).unwrap_or_default();
                    // quoted in full on purpose — the send path splits oversized
                    // bundles, so Write contents and Task prompts arrive complete
                    out.push((
                        Kind::ToolUse,
                        format!("🔧 **{name}**\n```json\n{args}\n```"),
                        usage.clone(),
                    ));
                }
            }
            Block::Ignored => {} // tool_result never leaves the machine
        }
    }
    out
}

fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let cut: String = text.chars().take(limit).collect();
    format!("{} …", cut.trim_end())
}

/// Render a chunk of new jsonl lines into finished messages: sections across
/// lines, adjacent tool_use sections merged into one bundle, then split to
/// message-size pieces, each carrying its own footer.
pub fn render_chunk(
    chunk: &str,
    cfg: &Config,
    target: &Target,
    cwd: &str,
    enabled: &HashSet<String>,
) -> Vec<Outbound> {
    // sections across all lines of the chunk, in transcript order; a
    // turn_duration row closes the turn into one small done note
    let mut secs: Vec<(Kind, String, Usage)> = Vec::new();
    for line in chunk.lines() {
        if let Some(row) = parse_row(line) {
            if let Row::System { subtype } = &row
                && subtype.as_deref() == Some("turn_duration")
                && enabled.contains("turn_done")
            {
                let d = serde_json::from_str::<TurnDuration>(line)
                    .ok()
                    .and_then(|t| t.duration_ms)
                    .unwrap_or(0);
                secs.push((
                    Kind::TurnDone,
                    format!("Turn done · {}", span(d)),
                    Usage::default(),
                ));
                continue;
            }
            secs.extend(sections(&row, enabled));
        }
    }

    // fold adjacent tool_use sections into bundles
    let mut bundles: Vec<(Kind, String, Usage)> = Vec::new();
    for (kind, body, usage) in secs {
        match bundles.last_mut() {
            Some((Kind::ToolUse, acc, last_usage))
                if kind == Kind::ToolUse
                    && acc.chars().count() + 2 + body.chars().count() <= JOIN_CHARS =>
            {
                acc.push_str("\n\n");
                acc.push_str(&body);
                *last_usage = usage; // a merged tool bundle reports its newest entry
            }
            _ => bundles.push((kind, body, usage)),
        }
    }

    let mut out = Vec::new();
    for (kind, body, usage) in bundles {
        let footer = footer::render(cfg, target, kind.emoji(), cwd, Some(&usage));
        for part in crate::telegram::split_text(&body, JOIN_CHARS) {
            out.push(Outbound {
                body: part,
                footer: footer.clone(),
                target: target.clone(),
                kind,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant_row(content: serde_json::Value, ts: &str) -> String {
        serde_json::json!({
            "type": "assistant",
            "isSidechain": false,
            "timestamp": ts,
            "message": {"role": "assistant", "content": content, "usage": {"input_tokens": 7}}
        })
        .to_string()
    }

    fn all() -> HashSet<String> {
        ["thinking", "text", "tool_use", "turn_done"]
            .into_iter()
            .map(str::to_string)
            .collect()
    }

    fn target() -> Target {
        Target {
            session: "1ee28e8d".into(),
            title: "fix bug".into(),
            folder: "~/proj".into(),
        }
    }

    fn cfg() -> Config {
        Config {
            chat_id: String::new(),
            relay_url: String::new(),
            relay_key: String::new(),
            device: "testbox".into(),
            topic_id: 3,
            proxy: String::new(),
            agent_details: vec![],
            footer_format: "{emoji}".into(),
        }
    }

    fn bodies(out: &[Outbound]) -> Vec<&str> {
        out.iter().map(|o| o.body.as_str()).collect()
    }

    #[test]
    fn thinking_and_text_become_separate_messages() {
        let chunk = assistant_row(
            serde_json::json!([{"type": "thinking", "thinking": " hush "}, {"type": "text", "text": " hello "}]),
            "2026-08-22T10:00:00Z",
        );
        let out = render_chunk(&chunk, &cfg(), &target(), "", &all());
        assert_eq!(out[0].kind, Kind::Thinking);
        assert_eq!(out[0].body, "hush");
        assert_eq!(out[1].kind, Kind::Text);
        assert_eq!(out[1].body, "hello");
        assert_eq!(out[0].footer, "💭");
        assert_eq!(out[1].footer, "⏳");
    }

    #[test]
    fn turn_duration_row_becomes_a_done_note() {
        let chunk = concat!(
            r#"{"type":"assistant","isSidechain":false,"message":{"role":"assistant","content":[{"type":"text","text":"done work"}]}}"#,
            "\n",
            r#"{"type":"system","subtype":"turn_duration","durationMs":4440000}"#,
            "\n",
        );
        let out = render_chunk(&chunk, &cfg(), &target(), "", &all());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].kind, Kind::Text);
        assert_eq!(out[1].kind, Kind::TurnDone);
        assert_eq!(out[1].body, "Turn done · 1h 14m");
        assert_eq!(out[1].footer, "✅");
        // the category gates it: without turn_done in the whitelist, nothing
        let mut enabled = all();
        enabled.remove("turn_done");
        assert_eq!(
            render_chunk(&chunk, &cfg(), &target(), "", &enabled).len(),
            1
        );
    }

    #[test]
    fn other_system_subtypes_stay_ignored() {
        let chunk = concat!(
            r#"{"type":"system","subtype":"compact_boundary"}"#,
            "\n",
            r#"{"type":"system","message":"something else"}"#, // no subtype at all
            "\n",
        );
        assert!(render_chunk(&chunk, &cfg(), &target(), "", &all()).is_empty());
    }

    #[test]
    fn span_formats_minutes_and_hours() {
        assert_eq!(span(8_000), "8s");
        assert_eq!(span(44 * 60 * 1000), "44m");
        assert_eq!(span((1 * 60 + 23) * 60 * 1000), "1h 23m");
        assert_eq!(span(0), "0s");
    }

    #[test]
    fn disabled_categories_dropped() {
        let chunk = assistant_row(
            serde_json::json!([{"type": "thinking", "thinking": "hush"}, {"type": "text", "text": "hello"}]),
            "2026-08-22T10:00:00Z",
        );
        let mut enabled = HashSet::new();
        enabled.insert("text".to_string());
        let out = render_chunk(&chunk, &cfg(), &target(), "", &enabled);
        assert_eq!(bodies(&out), ["hello"]);
    }

    #[test]
    fn tool_use_renders_name_and_pretty_args() {
        let chunk = assistant_row(
            serde_json::json!([{"type": "tool_use", "name": "Bash", "input": {"command": "ls"}}]),
            "2026-08-22T10:00:00Z",
        );
        let out = render_chunk(&chunk, &cfg(), &target(), "", &all());
        assert_eq!(
            bodies(&out),
            ["🔧 **Bash**\n```json\n{\n  \"command\": \"ls\"\n}\n```"]
        );
    }

    #[test]
    fn adjacent_tool_uses_share_one_message() {
        let chunk = format!(
            "{}\n{}\n",
            assistant_row(
                serde_json::json!([{"type": "tool_use", "name": "Bash", "input": {"command": "ls"}}]),
                "2026-08-22T10:00:00Z"
            ),
            assistant_row(
                serde_json::json!([{"type": "tool_use", "name": "Read", "input": {"path": "/x"}}]),
                "2026-08-22T10:00:01Z"
            ),
        );
        let out = render_chunk(&chunk, &cfg(), &target(), "", &all());
        assert_eq!(out.len(), 1);
        assert!(out[0].body.contains("Bash") && out[0].body.contains("Read"));
    }

    #[test]
    fn oversized_tool_bundle_splits_rather_than_clips() {
        // over JOIN_CHARS (31700): the bundle must split, not clip
        let long = "y".repeat(40_000);
        let chunk = assistant_row(
            serde_json::json!([{"type": "tool_use", "name": "Write", "input": {"content": long}}]),
            "2026-08-22T10:00:00Z",
        );
        let out = render_chunk(&chunk, &cfg(), &target(), "", &all());
        assert!(out.len() >= 2, "must split, not clip");
        assert!(
            out.iter().map(|o| o.body.chars().count()).sum::<usize>() >= 40_000,
            "every character ships"
        );
        assert_eq!(out[0].kind, Kind::ToolUse);
    }

    #[test]
    fn tool_result_never_sent() {
        let chunk = assistant_row(
            serde_json::json!([{"type": "tool_result", "content": "secret"}]),
            "2026-08-22T10:00:00Z",
        );
        let out = render_chunk(&chunk, &cfg(), &target(), "", &all());
        assert!(out.is_empty());
    }

    #[test]
    fn sidechain_rows_skipped() {
        let chunk = serde_json::json!({
            "type": "assistant", "isSidechain": true,
            "message": {"role": "assistant", "content": [{"type": "text", "text": "subagent talk"}]}
        })
        .to_string();
        assert!(render_chunk(&chunk, &cfg(), &target(), "", &all()).is_empty());
    }

    #[test]
    fn user_and_bookkeeping_rows_skipped() {
        let user = r#"{"type": "user", "message": {"role": "user", "content": []}}"#;
        let bookkeeping =
            r#"{"type": "queue-operation", "message": {"role": "assistant", "content": []}}"#;
        assert!(render_chunk(user, &cfg(), &target(), "", &all()).is_empty());
        assert!(render_chunk(bookkeeping, &cfg(), &target(), "", &all()).is_empty());
    }

    #[test]
    fn api_request_blob_skipped() {
        // repeats the turn verbatim under role "assistant" but under a foreign
        // top-level type — only Row::Ignored comes out of deserialization
        let blob = serde_json::json!({
            "type": "api-request-blob", "hash": "deadbeef",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "echo"}]}
        })
        .to_string();
        assert!(render_chunk(&blob, &cfg(), &target(), "", &all()).is_empty());
    }

    #[test]
    fn long_thinking_clipped_with_ellipsis() {
        let long = "x".repeat(40_000);
        let chunk = assistant_row(
            serde_json::json!([{"type": "thinking", "thinking": long}]),
            "2026-08-22T10:00:00Z",
        );
        let out = render_chunk(&chunk, &cfg(), &target(), "", &all());
        assert_eq!(out.len(), 1);
        assert!(out[0].body.chars().count() < 40_000);
        assert!(out[0].body.ends_with('…'));
    }

    #[test]
    fn prompt_tools_render_like_any_tool_use() {
        // the question/plan tools stream out like every other tool, which is
        // how a blocked pane shows itself in the feed
        let chunk = assistant_row(
            serde_json::json!([{"type": "tool_use", "name": "AskUserQuestion", "input": {"question": "ship it?"}}]),
            "2026-08-22T10:00:00Z",
        );
        let out = render_chunk(&chunk, &cfg(), &target(), "", &all());
        assert_eq!(out.len(), 1);
        assert!(out[0].body.contains("AskUserQuestion"));
        assert!(out[0].body.contains("ship it?"));
    }

    #[test]
    fn unparseable_lines_are_skipped_not_fatal() {
        let chunk = "{not json\n".to_string()
            + &assistant_row(
                serde_json::json!([{"type": "text", "text": "ok"}]),
                "2026-08-22T10:00:00Z",
            );
        let out = render_chunk(&chunk, &cfg(), &target(), "", &all());
        assert_eq!(bodies(&out), ["ok"]);
    }

    #[test]
    fn footer_carries_the_row_usage() {
        let chunk = assistant_row(
            serde_json::json!([{"type": "text", "text": "hi"}]),
            "2026-08-22T10:00:00Z",
        );
        let mut c = cfg();
        c.footer_format = "{input_tokens}".into();
        let out = render_chunk(&chunk, &c, &target(), "", &all());
        assert_eq!(out[0].footer, "7");
    }

    #[test]
    fn folder_shortens_home() {
        assert_eq!(
            shorten_home("/home/someone/proj", "/home/someone"),
            "~/proj"
        );
        assert_eq!(
            shorten_home("/home/someone/proj", "/other"),
            "/home/someone/proj"
        );
        assert_eq!(shorten_home("/x", ""), "/x");
    }

    #[test]
    fn chunk_meta_reads_title_and_cwd_from_label_rows() {
        let chunk = concat!(
            r#"{"type":"user","cwd":"/home/u/p"}"#,
            "\n",
            r#"{"type":"assistant","cwd":"/home/u/p"}"#,
            "\n",
            r#"{"type":"ai-title","aiTitle":"rust-rewrite"}"#,
            "\n",
        );
        assert_eq!(
            chunk_meta(chunk),
            (Some("rust-rewrite".into()), Some("/home/u/p".into()), None)
        );
        // agent-name labels the same way and the newest row wins
        let chunk = concat!(
            r#"{"type":"agent-name","agentName":"old"}"#,
            "\n",
            r#"{"type":"ai-title","aiTitle":"new"}"#,
            "\n",
        );
        assert_eq!(chunk_meta(chunk).0, Some("new".into()));
        // content-only chunk says nothing
        assert_eq!(
            chunk_meta(r#"{"type":"assistant","message":{}}"#),
            (None, None, None)
        );
    }

    #[test]
    fn chunk_meta_takes_the_newest_user_prompt_as_title_fallback() {
        let chunk = concat!(
            r#"{"type":"user","message":{"role":"user","content":"第一句话"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant"}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"  第二句话  "}}"#,
            "\n",
        );
        let (title, _, user) = chunk_meta(chunk);
        assert_eq!(user, Some("  第二句话  ".into()));
        assert_eq!(title, None); // the fallback renders later, not here
    }

    #[test]
    fn chunk_meta_never_reads_an_assistant_reply_as_the_user_prompt() {
        // assistant rows carry a `message` too — its text is the reply body,
        // and a leak here titles the stream with what the agent SAID
        let chunk = concat!(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"这是 Agent 的回复正文"}]}}"#,
            "\n",
        );
        assert_eq!(chunk_meta(chunk), (None, None, None));
    }

    #[test]
    fn chunk_meta_skips_injected_and_noise_user_rows() {
        let chunk = concat!(
            // isMeta / compact summary injections
            r#"{"type":"user","isMeta":true,"message":{"content":"hook injected"}}"#,
            "\n",
            r#"{"type":"user","isCompactSummary":true,"message":{"content":"continued from"}}"#,
            "\n",
            // tool results ride the same array shape — no text block, no title
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"x"}]}}"#,
            "\n",
            // Claude Code's own wrapper shapes
            r#"{"type":"user","message":{"content":"[Image: original 2790x3905, displayed at 1429x2000. Multiply coordinates by 1.95 to map to original image.]"}}"#,
            "\n",
            r#"{"type":"user","message":{"content":"<command-name>/effort</command-name>"}}"#,
            "\n",
            r#"{"type":"user","message":{"content":"<bash-input>ls</bash-input>"}}"#,
            "\n",
            r#"{"type":"user","message":{"content":[{"type":"text","text":"[Request interrupted by user]"}]}}"#,
            "\n",
        );
        assert_eq!(chunk_meta(chunk), (None, None, None));
    }

    #[test]
    fn chunk_meta_extracts_text_blocks_from_user_arrays() {
        let chunk = concat!(
            r#"{"type":"user","message":{"content":[{"type":"text","text":"看看这个"},{"type":"text","text":"第二段"}]}}"#,
            "\n",
        );
        assert_eq!(chunk_meta(chunk).2, Some("第二段".into()));
    }

    #[test]
    fn backscan_title_finds_the_newest_behind_eof() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("s.jsonl");
        fs::write(
            &p,
            concat!(
                r#"{"type":"ai-title","aiTitle":"first"}"#,
                "\n",
                r#"{"type":"user"}"#,
                "\n",
                r#"{"type":"ai-title","aiTitle":"second"}"#,
                "\n",
            ),
        )
        .unwrap();
        assert_eq!(backscan_title(&p), Some("second".into()));
        // nothing to find → None
        let empty = tmp.path().join("none.jsonl");
        fs::write(&empty, r#"{"type":"user"}"#).unwrap();
        assert_eq!(backscan_title(&empty), None);
    }

    #[test]
    fn backscan_title_falls_back_to_user_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("s.jsonl");
        fs::write(
            &p,
            concat!(
                r#"{"type":"user","message":{"content":"noisy [Image: placeholder]"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"content":[]}}"#,
                "\n",
                r#"{"type":"user","isMeta":true,"message":{"content":"injected"}}"#,
                "\n",
                r#"{"type":"user","message":{"content":"修一下登录页"}}"#,
                "\n",
            ),
        )
        .unwrap();
        assert_eq!(backscan_title(&p), Some("修一下登录页".into()));
    }

    #[test]
    fn backscan_title_skips_assistant_replies_on_the_way_back() {
        // the newest tail row is usually an assistant reply — walking in
        // reverse must pass over it and land on the user prompt before it
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("s.jsonl");
        fs::write(
            &p,
            concat!(
                r#"{"type":"user","message":{"content":"真实用户输入"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Agent 回复占满尾部"}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        assert_eq!(backscan_title(&p), Some("真实用户输入".into()));
    }

    #[test]
    fn fallback_title_flattens_and_clips() {
        // newline-heavy input flattens to one footer-safe line
        assert_eq!(fallback_title("第一段\n\n第二段"), "第一段 第二段");
        // 30 chars, counted in chars not bytes — CJK survives
        let long = "你為飛書文檔《新版中日交流标准日本语初级》產出修復 patch";
        assert_eq!(fallback_title(long).chars().count(), 30);
        assert!(fallback_title(long).ends_with('c')); // cut mid-ASCII tail, not mid-CJK
        // short input passes through
        assert_eq!(fallback_title("hi"), "hi");
    }
}
