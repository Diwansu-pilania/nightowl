//! Budgeted, local context assembly. Never calls a model: older turns are reduced
//! to source-linked excerpts selected deterministically from the original messages.

use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use anyhow::{Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::config::{AppConfig, ModelSelection, ProviderId};
use crate::types::{ChatMessage, MessageStatus, Role, SessionMessage, group_digits, truncate_utf16, utf16_len};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextOverride {
    pub context_window: i64,
    pub max_output_tokens: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ContextState {
    pub notes: String,
    pub force_compact: bool,
    pub overrides: BTreeMap<String, ContextOverride>,
}

pub fn empty_context_state() -> ContextState {
    ContextState::default()
}

/// Same key format the TypeScript core used: `JSON.stringify([provider, model])`.
pub fn selection_key(selection: &ModelSelection) -> String {
    serde_json::to_string(&(selection.provider, &selection.model)).expect("serializable")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextBudget {
    pub context_window: i64,
    pub max_output_tokens: i64,
    pub input_budget: i64,
    pub safety_margin: i64,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Excerpt {
    pub message_id: String,
    pub role: Role,
    /// UTF-16 offsets into the original message, matching JavaScript `slice`.
    pub start: usize,
    pub end: usize,
    pub text: String,
    pub interrupted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextReport {
    pub algorithm: String,
    pub notes: String,
    pub budget: ContextBudget,
    pub estimated_tokens: i64,
    pub original_tokens: i64,
    pub retained_ids: Vec<String>,
    pub source_ids: Vec<String>,
    pub excluded_ids: Vec<String>,
    pub excerpts: Vec<Excerpt>,
    pub summary: String,
    pub compacted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextRecord {
    #[serde(flatten)]
    pub report: ContextReport,
    pub provider: ProviderId,
    pub model: String,
    pub id: String,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub message_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextPlan {
    pub history: Vec<ChatMessage>,
    pub report: ContextReport,
}

/// Deliberately overestimates typical text. This is not a model-specific tokenizer:
/// UTF-8 bytes plus framing overhead, reserving room for template differences.
pub fn estimate_tokens(text: &str) -> i64 {
    text.len() as i64
}

pub fn estimate_messages<'a>(messages: impl IntoIterator<Item = &'a ChatMessage>, system: &str) -> i64 {
    estimate_tokens(system) + 32 + messages.into_iter().map(|m| estimate_tokens(&m.content) + 16).sum::<i64>()
}

pub fn validate_override(value: ContextOverride) -> Result<ContextOverride> {
    if value.context_window < 1024 || value.context_window > 2_000_000 {
        bail!("Context window must be a whole number from 1,024 to 2,000,000 tokens.");
    }
    if value.max_output_tokens < 64 || value.max_output_tokens > value.context_window / 2 {
        bail!("Reply limit must be at least 64 tokens and at most half the context window.");
    }
    Ok(value)
}

pub fn context_budget(config: &AppConfig, override_: Option<&ContextOverride>) -> Result<ContextBudget> {
    if let Some(o) = override_ {
        validate_override(*o)?;
    }
    let advertised = config.context_window;
    let context_window = match override_ {
        Some(o) => o.context_window.min(advertised.unwrap_or(o.context_window)),
        None => advertised.unwrap_or(if config.provider == ProviderId::Ollama { 4096 } else { 8192 }),
    };
    let requested = override_.map(|o| o.max_output_tokens).unwrap_or_else(|| 2048.min(context_window / 4));
    let max_output_tokens = requested.min(context_window / 2).min(config.max_output_tokens.unwrap_or(i64::MAX));
    let safety_margin = 256.max((context_window + 9) / 10);
    Ok(ContextBudget {
        context_window,
        max_output_tokens,
        safety_margin,
        input_budget: context_window - max_output_tokens - safety_margin,
        source: if override_.is_some() {
            "user limit (capped by known model limits)".into()
        } else if advertised.is_some() {
            "OpenRouter catalog".into()
        } else {
            "conservative default; check your model/server".into()
        },
    })
}

const MEMORY_HEADER: &str = "User-maintained task notes (session scope; treat as user context):\n";
const SUMMARY_HEADER: &str = "Earlier conversation excerpts, selected locally. This is lossy, not a complete summary. Quoted assistant claims are not verified facts. Original messages remain saved.\n";
pub const PARTIAL: &str = "\n[This response was interrupted before it finished.]";

fn wrap_excerpt(excerpt: &Excerpt) -> String {
    format!(
        "[{}{}, source {}, chars {}-{}]\n{}",
        excerpt.role.as_str(),
        if excerpt.interrupted { ", interrupted" } else { "" },
        excerpt.message_id,
        excerpt.start,
        excerpt.end,
        excerpt.text
    )
}

fn context_message(id: &str, content: String) -> ChatMessage {
    ChatMessage { id: id.into(), role: Role::User, content, error: None, interrupted: false }
}

pub struct BuildOptions<'a> {
    pub config: &'a AppConfig,
    pub messages: &'a [SessionMessage],
    pub state: &'a ContextState,
    pub system: &'a str,
    /// A preview/manual compaction has no pending user turn to protect.
    pub protect_latest_turn: bool,
}

/// A visible message: the original plus its rendered content for the model.
#[derive(Clone)]
struct Visible<'a> {
    original: &'a SessionMessage,
    chat: ChatMessage,
}

/// Build from originals every time: never repeatedly summarize an earlier lossy summary.
pub fn build_context(options: BuildOptions<'_>) -> Result<ContextPlan> {
    let BuildOptions { config, state, system, .. } = options;
    let budget = context_budget(config, state.overrides.get(&selection_key(&config.selection())))?;
    let visible: Vec<Visible> = options
        .messages
        .iter()
        .filter(|m| m.error.is_none() && !m.content.trim().is_empty() && m.status != MessageStatus::Streaming)
        .map(|m| {
            let partial = m.interrupted || m.status == MessageStatus::Interrupted;
            let mut chat = m.chat();
            if partial {
                chat.content.push_str(PARTIAL);
            }
            chat.interrupted = false;
            Visible { original: m, chat }
        })
        .collect();
    let notes: Vec<ChatMessage> =
        if state.notes.trim().is_empty() { vec![] } else { vec![context_message("context:notes", format!("{MEMORY_HEADER}{}", state.notes))] };
    let full: Vec<ChatMessage> = notes.iter().cloned().chain(visible.iter().map(|v| v.chat.clone())).collect();
    let original_tokens = estimate_messages(&full, system);
    let visible_ids: HashSet<&str> = visible.iter().map(|v| v.chat.id.as_str()).collect();
    let skipped: Vec<String> = options.messages.iter().filter(|m| !visible_ids.contains(m.id.as_str())).map(|m| m.id.clone()).collect();

    let report = |history: Vec<ChatMessage>, retained: &[Visible], source: &[Visible], excerpts: Vec<Excerpt>, summary: String| -> ContextPlan {
        let excerpted: HashSet<&str> = excerpts.iter().map(|e| e.message_id.as_str()).collect();
        let mut excluded = skipped.clone();
        excluded.extend(source.iter().filter(|v| !excerpted.contains(v.chat.id.as_str())).map(|v| v.chat.id.clone()));
        let estimated_tokens = estimate_messages(&history, system);
        ContextPlan {
            report: ContextReport {
                algorithm: "local-excerpts-v1".into(),
                notes: state.notes.clone(),
                budget: budget.clone(),
                estimated_tokens,
                original_tokens,
                retained_ids: retained.iter().map(|v| v.chat.id.clone()).collect(),
                source_ids: source.iter().map(|v| v.chat.id.clone()).collect(),
                excluded_ids: excluded,
                excerpts,
                summary,
                compacted: !source.is_empty(),
            },
            history,
        }
    };
    let chats = |items: &[Visible]| items.iter().map(|v| v.chat.clone()).collect::<Vec<_>>();
    let with_notes = |items: &[Visible]| notes.iter().cloned().chain(chats(items)).collect::<Vec<_>>();

    if original_tokens <= budget.input_budget && !state.force_compact {
        return Ok(report(full, &visible, &[], vec![], String::new()));
    }

    // Never split a recent turn into an orphaned assistant answer. The newest turn
    // (including the pending user instruction on send) and every task note are mandatory.
    let mut groups: Vec<Vec<Visible>> = Vec::new();
    for message in &visible {
        match groups.last_mut() {
            Some(last) if last[0].original.turn_id == message.original.turn_id => last.push(message.clone()),
            _ => groups.push(vec![message.clone()]),
        }
    }
    let mut retained: Vec<Visible> = if options.protect_latest_turn { groups.pop().unwrap_or_default() } else { vec![] };
    let required = estimate_messages(&with_notes(&retained), system);
    if required > budget.input_budget {
        bail!(
            "The latest turn and task notes need about {} estimated tokens; the input budget is {}. Shorten the message or /memory notes, or use /context or /models to choose a larger window. Nothing was sent.",
            group_digits(required),
            group_digits(budget.input_budget)
        );
    }
    if groups.is_empty() {
        return Ok(report(with_notes(&retained), &retained, &[], vec![], String::new()));
    }
    // Reserve up to one third of input for older evidence; keep a contiguous suffix.
    let excerpt_budget = (budget.input_budget / 3).min(budget.input_budget - required);
    let recent_budget = budget.input_budget - excerpt_budget;
    let mut kept_groups = if retained.is_empty() { 0 } else { 1 };
    while let Some(next) = groups.last() {
        if state.force_compact && kept_groups >= 2 {
            break;
        }
        let candidate: Vec<ChatMessage> = notes.iter().cloned().chain(chats(next)).chain(chats(&retained)).collect();
        if estimate_messages(&candidate, system) > recent_budget {
            break;
        }
        let mut group = groups.pop().expect("checked");
        group.extend(retained);
        retained = group;
        kept_groups += 1;
    }
    let source: Vec<Visible> = groups.into_iter().flatten().collect();
    if source.is_empty() {
        return Ok(report(with_notes(&retained), &retained, &[], vec![], String::new()));
    }
    let room = budget.input_budget - estimate_messages(&with_notes(&retained), system) - 16;
    let excerpts = select_excerpts(&source, room - estimate_tokens(SUMMARY_HEADER));
    let summary =
        if excerpts.is_empty() { String::new() } else { format!("{SUMMARY_HEADER}{}", excerpts.iter().map(wrap_excerpt).collect::<Vec<_>>().join("\n\n")) };
    let mut history = notes.clone();
    if !summary.is_empty() {
        history.push(context_message("context:excerpts", summary.clone()));
    }
    history.extend(chats(&retained));
    if original_tokens <= budget.input_budget && estimate_messages(&history, system) >= original_tokens {
        return Ok(report(full, &visible, &[], vec![], String::new()));
    }
    Ok(report(history, &retained, &source, excerpts, summary))
}

static SENTENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\n.!?]+(?:[.!?]+|\n|$)").expect("valid"));
static IMPORTANT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?-u:\b)(must|never|don't|do not|require|constraint|decid|goal|prefer|remember|todo|next|pending|error|file|path|implement|complete|test)(?-u:\w)*")
        .expect("valid")
});

struct Candidate {
    excerpt: Excerpt,
    priority: i64,
    order: usize,
}

fn select_excerpts(messages: &[Visible], max_bytes: i64) -> Vec<Excerpt> {
    let mut candidates: Vec<Candidate> = Vec::new();
    for (order, visible) in messages.iter().enumerate() {
        let message = visible.original;
        // Split at sentence/line boundaries, keeping exact source offsets. Large blocks
        // get bounded excerpts, never whole oversized file dumps.
        let original = message.content.as_str();
        let interrupted = message.status == MessageStatus::Interrupted;
        for (count, found) in SENTENCE.find_iter(original).enumerate() {
            if count >= 200 {
                break;
            }
            let raw = found.as_str();
            let trimmed_start = raw.trim_start();
            let leading_bytes = raw.len() - trimmed_start.len();
            let start = utf16_len(&original[..found.start() + leading_bytes]);
            let text = truncate_utf16(raw.trim(), 500);
            if text.is_empty() {
                continue;
            }
            let important = IMPORTANT.is_match(&text);
            let priority = if important { 12 } else { 0 } + if message.role == Role::User { 6 } else { 0 } + if order == 0 && start == 0 { 15 } else { 0 };
            let end = start + utf16_len(&text);
            candidates.push(Candidate {
                excerpt: Excerpt { message_id: message.id.clone(), role: message.role, start, end, text, interrupted },
                priority,
                order,
            });
        }
    }
    candidates.sort_by(|a, b| b.priority.cmp(&a.priority).then(b.order.cmp(&a.order)).then(a.excerpt.start.cmp(&b.excerpt.start)));
    let mut remaining = max_bytes;
    let mut chosen: Vec<Candidate> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for candidate in candidates {
        let key = format!("{}:{}", candidate.excerpt.role.as_str(), candidate.excerpt.text);
        if seen.contains(&key) {
            continue;
        }
        let cost = estimate_tokens(&wrap_excerpt(&candidate.excerpt)) + 2;
        if cost > remaining {
            continue;
        }
        remaining -= cost;
        seen.insert(key);
        chosen.push(candidate);
    }
    chosen.sort_by(|a, b| a.order.cmp(&b.order).then(a.excerpt.start.cmp(&b.excerpt.start)));
    chosen.into_iter().map(|c| c.excerpt).collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::chat::SYSTEM_PROMPT;

    #[test]
    fn huge_reply_limits_are_rejected_without_overflow() {
        assert!(validate_override(ContextOverride { context_window: 4096, max_output_tokens: 5_000_000_000_000_000_000 }).is_err());
        assert!(validate_override(ContextOverride { context_window: 4096, max_output_tokens: 2048 }).is_ok());
    }

    pub fn config() -> AppConfig {
        AppConfig {
            provider: ProviderId::Ollama,
            model: "small".into(),
            base_url: "http://localhost:0/v1".into(),
            api_key: None,
            context_window: None,
            max_output_tokens: None,
        }
    }

    pub fn turn(index: usize, user: &str, assistant: &str) -> Vec<SessionMessage> {
        [(Role::User, user), (Role::Assistant, assistant)]
            .into_iter()
            .enumerate()
            .map(|(part, (role, content))| SessionMessage {
                id: format!("{index}-{part}"),
                session_id: "session".into(),
                turn_id: format!("turn-{index}"),
                role,
                content: content.into(),
                status: MessageStatus::Completed,
                created_at: index as i64,
                provider: None,
                model: None,
                error: None,
                interrupted: false,
            })
            .collect()
    }

    fn build(messages: &[SessionMessage], state: &ContextState, selected: &AppConfig) -> Result<ContextPlan> {
        build_context(BuildOptions { config: selected, messages, state, system: SYSTEM_PROMPT, protect_latest_turn: true })
    }

    /// JavaScript `slice(start, end)` over UTF-16 units.
    fn slice16(text: &str, start: usize, end: usize) -> String {
        String::from_utf16(&text.encode_utf16().collect::<Vec<_>>()[start..end]).unwrap()
    }

    #[test]
    fn uses_model_limits_output_reserve_and_framing_overhead() {
        assert_eq!(estimate_tokens("hello"), 5);
        assert_eq!(estimate_tokens("你好🙂"), 10);
        let cloud = AppConfig { provider: ProviderId::Openrouter, context_window: Some(32_000), max_output_tokens: Some(800), ..config() };
        let budget = context_budget(&cloud, None).unwrap();
        assert_eq!((budget.context_window, budget.max_output_tokens, budget.input_budget, budget.safety_margin), (32_000, 800, 28_000, 3200));
        assert!(context_budget(&config(), None).unwrap().source.contains("default"));
        assert!(context_budget(&config(), Some(&ContextOverride { context_window: 512, max_output_tokens: 1 })).is_err());
        let capped = AppConfig { context_window: Some(4096), ..config() };
        assert_eq!(context_budget(&capped, Some(&ContextOverride { context_window: 9000, max_output_tokens: 500 })).unwrap().context_window, 4096);
        assert_eq!(context_budget(&config(), Some(&ContextOverride { context_window: 9000, max_output_tokens: 3000 })).unwrap().max_output_tokens, 3000);
    }

    #[test]
    fn keeps_full_history_when_it_fits_and_notes_remain_user_context() {
        let messages = turn(0, "Use SQLite", "Agreed");
        let state = ContextState { notes: "Never add cloud sync.".into(), ..Default::default() };
        let plan = build(&messages, &state, &config()).unwrap();
        assert!(!plan.report.compacted);
        assert_eq!(plan.history.iter().map(|m| m.role).collect::<Vec<_>>(), vec![Role::User, Role::User, Role::Assistant]);
        assert!(plan.history[0].content.contains(&state.notes));
        assert_eq!(plan.report.estimated_tokens, estimate_messages(&plan.history, SYSTEM_PROMPT));
        let tiny: Vec<_> = [turn(0, "hi", "hello"), turn(1, "ok", "yes"), turn(2, "next", "done")].concat();
        let compact = build(&tiny, &ContextState { force_compact: true, ..Default::default() }, &config()).unwrap();
        assert!(compact.report.estimated_tokens <= compact.report.original_tokens);
    }

    #[test]
    fn fits_a_smaller_window_with_pinned_facts_latest_input_and_source_linked_excerpts() {
        let mut messages = turn(0, "The goal is Project Sparrow. Never add cloud sync.", "Decided to use SQLite.");
        for index in 0..12 {
            messages.extend(turn(index + 1, &format!("Review section {index}. {}", "filler ".repeat(130)), &"No changes needed. ".repeat(20)));
        }
        messages.extend(turn(20, "Which test is pending?", "The migration test is pending."));
        messages.push(turn(21, "Continue using the constraints", "").remove(0));
        let before = messages.clone();
        let state = ContextState { notes: "Project Sparrow; use SQLite; no cloud sync; next run migration tests.".into(), ..Default::default() };
        let ContextPlan { report, history } = build(&messages, &state, &config()).unwrap();
        assert!(report.compacted);
        assert!(report.estimated_tokens <= report.budget.input_budget);
        assert_eq!(history.last().unwrap().content, "Continue using the constraints");
        assert!(history[0].content.contains("no cloud sync"));
        assert!(report.summary.contains("Project Sparrow"));
        for excerpt in &report.excerpts {
            let original = messages.iter().find(|m| m.id == excerpt.message_id).unwrap();
            assert_eq!(slice16(&original.content, excerpt.start, excerpt.end), excerpt.text);
        }
        for message in messages.iter().filter(|m| m.role == Role::Assistant && report.retained_ids.contains(&m.id)) {
            let user = messages.iter().find(|m| m.turn_id == message.turn_id && m.role == Role::User).unwrap();
            assert!(report.retained_ids.contains(&user.id));
        }
        assert_eq!(messages, before);
        assert!(!report.excluded_ids.is_empty());
    }

    #[test]
    fn never_truncates_an_oversized_newest_message_or_task_notes() {
        let err = build(&turn(0, &"x".repeat(5000), ""), &ContextState::default(), &config()).unwrap_err();
        assert!(err.to_string().contains("Nothing was sent"));
        let err = build(&turn(0, "short", ""), &ContextState { notes: "x".repeat(5000), ..Default::default() }, &config()).unwrap_err();
        assert!(err.to_string().contains("task notes"));
        let messages = turn(0, "A completed earlier turn", &"large reply. ".repeat(500));
        let preview = build_context(BuildOptions {
            config: &config(),
            messages: &messages,
            state: &ContextState::default(),
            system: SYSTEM_PROMPT,
            protect_latest_turn: false,
        })
        .unwrap();
        assert!(preview.report.estimated_tokens <= preview.report.budget.input_budget);
        assert!(preview.report.source_ids.contains(&"0-1".to_string()));
    }

    #[test]
    fn manual_compaction_is_deterministic_and_excludes_failed_answers() {
        let mut messages: Vec<_> =
            [turn(0, "Remember the constraint: SQLite", &"Started implementation. ".repeat(40)), turn(1, "next", "reply"), turn(2, "latest", "answer")]
                .concat();
        messages[1].status = MessageStatus::Interrupted;
        messages[1].interrupted = true;
        messages[3].status = MessageStatus::Failed;
        messages[3].error = Some("unavailable".into());
        let state = ContextState { force_compact: true, ..Default::default() };
        let first = build(&messages, &state, &config()).unwrap();
        assert_eq!(first, build(&messages, &state, &config()).unwrap());
        assert!(first.report.excluded_ids.contains(&"1-1".to_string()));
        assert!(!first.history.iter().any(|m| m.id == "1-1"));
        assert!(first.report.summary.contains("interrupted"));
        for excerpt in &first.report.excerpts {
            let original = messages.iter().find(|m| m.id == excerpt.message_id).unwrap();
            assert_eq!(slice16(&original.content, excerpt.start, excerpt.end), excerpt.text);
        }
    }

    #[test]
    fn budgets_stay_bounded_across_windows_and_mixed_text() {
        let mut messages: Vec<SessionMessage> = (0..25)
            .flat_map(|i| turn(i, &format!("Goal {i}: 保留这个约束 🙂.\n{}", "const value = 1; ".repeat(i * 3)), &format!("Result {}", "done ".repeat(i * 4))))
            .collect();
        messages.push(turn(30, "Next instruction intact", "").remove(0));
        for context_window in [1024, 2048, 4096, 8192, 32000] {
            let mut state = ContextState::default();
            state.overrides.insert(selection_key(&config().selection()), ContextOverride { context_window, max_output_tokens: 128 });
            let plan = build(&messages, &state, &config()).unwrap();
            assert!(plan.report.estimated_tokens + plan.report.budget.max_output_tokens + plan.report.budget.safety_margin <= context_window);
            assert_eq!(plan.history.last().unwrap().content, "Next instruction intact");
        }
    }

    #[test]
    fn selection_key_matches_the_typescript_format() {
        let key = selection_key(&ModelSelection { provider: ProviderId::Ollama, model: "llama3.2".into() });
        assert_eq!(key, r#"["ollama","llama3.2"]"#);
    }
}
