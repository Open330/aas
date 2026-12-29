//! Unit + integration tests for the proxy port. Covers the SSE framer, tool accumulator, retry
//! decision logic, per-adapter wire translation, model resolution, and the §H streaming invariants.

use crate::adapters::claude::{ClaudeAgent, ClaudeBackend};
use crate::adapters::codex::{CodexAgent, CodexBackend};
use crate::adapters::grok::{GrokAgent, GrokBackend};
use crate::adapters::zai::{is_zai_overload, ZaiBackend};
use crate::models::{
    backend_choices, backend_choices_for, clear_remote_model_cache, detect_agent_tier,
    grok_models_to_choices, resolve_choice, resolve_choice_for, AgentTier,
};
use crate::retry::{
    backoff_ms, classify_body, is_retryable_fetch_error, should_return_stream, BodyDecision,
};
use crate::sse::{SseFramer, ToolAccumulator};
use crate::types::{
    AgentAdapter, BackendAdapter, CommonEvent, CommonMessage, CommonRequest, StreamCtx,
};
use serde_json::{json, Value};
use std::sync::Mutex;

// Serializes tests that read/write the process-global model env (`AAS_*_MODELS`, `AAS_MODELS_CONFIG`).
static MODEL_LOCK: Mutex<()> = Mutex::new(());

fn lock_models() -> std::sync::MutexGuard<'static, ()> {
    MODEL_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Clear model env and the live-discovery cache so `backend_choices` falls back to built-in
/// defaults (point the config file at a path that does not exist so a real
/// `~/.../aas/models.json` on the dev machine can't leak in).
fn reset_model_env() {
    clear_remote_model_cache();
    for p in ["CODEX", "ZAI", "CLAUDE", "GROK", "KIMI"] {
        std::env::remove_var(format!("AAS_{p}_MODELS"));
    }
    std::env::set_var(
        "AAS_MODELS_CONFIG",
        "/nonexistent/aas-proxy-test-models.json",
    );
}

fn header<'a>(headers: &'a [(String, String)], key: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

fn user(text: &str) -> CommonMessage {
    CommonMessage {
        role: "user".into(),
        content: text.into(),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// SSE framer
// ---------------------------------------------------------------------------

#[test]
fn framer_splits_blocks_across_reads() {
    let mut f = SseFramer::new();
    assert_eq!(f.feed(b"data: a\n\ndata: "), vec!["data: a".to_string()]);
    assert!(f.feed(b"b").is_empty());
    assert_eq!(f.feed(b"\n\n"), vec!["data: b".to_string()]);
}

#[test]
fn framer_normalizes_crlf() {
    let mut f = SseFramer::new();
    assert_eq!(f.feed(b"data: x\r\n\r\n"), vec!["data: x".to_string()]);
}

#[test]
fn framer_crlf_split_across_reads() {
    let mut f = SseFramer::new();
    // A CRLF blank-line separator split across two reads must still normalize + frame.
    assert!(f.feed(b"data: y\r").is_empty());
    assert_eq!(
        f.feed(b"\n\r\ndata: z\r\n\r\n"),
        vec!["data: y".to_string(), "data: z".to_string()]
    );
}

#[test]
fn framer_trailing_block_without_final_blank() {
    let mut f = SseFramer::new();
    assert_eq!(f.feed(b"data: a\n\ndata: b"), vec!["data: a".to_string()]);
    // No terminating blank line — finish() emits the trailing block.
    assert_eq!(f.finish(), vec!["data: b".to_string()]);
}

#[test]
fn framer_multibyte_char_split_across_reads() {
    let s = "data: 😀\n\n"; // emoji is 4 UTF-8 bytes at offset 6..10
    let bytes = s.as_bytes();
    let mut f = SseFramer::new();
    assert!(f.feed(&bytes[..8]).is_empty()); // splits the emoji mid-sequence
    assert_eq!(f.feed(&bytes[8..]), vec!["data: 😀".to_string()]);
}

#[test]
fn framer_finish_ignores_blank_trailing() {
    let mut f = SseFramer::new();
    assert_eq!(f.feed(b"data: a\n\n"), vec!["data: a".to_string()]);
    assert!(f.finish().is_empty()); // only whitespace remains
}

// ---------------------------------------------------------------------------
// Tool accumulator
// ---------------------------------------------------------------------------

fn delta(index: i64, id: Option<&str>, name: Option<&str>, args: Option<&str>) -> CommonEvent {
    CommonEvent::ToolCallDelta {
        index,
        id: id.map(|s| s.to_string()),
        name: name.map(|s| s.to_string()),
        args_delta: args.map(|s| s.to_string()),
    }
}

#[test]
fn accumulator_merges_by_index_preserving_order() {
    let mut acc = ToolAccumulator::new();
    acc.push(&delta(0, Some("a"), Some("f"), None));
    acc.push(&delta(1, Some("b"), Some("g"), None));
    acc.push(&delta(0, None, None, Some("{\"x\"")));
    acc.push(&delta(0, None, None, Some(":1}")));
    acc.push(&delta(1, None, None, Some("{}")));
    let list = acc.list();
    assert_eq!(
        list,
        vec![
            CommonEvent::ToolCall {
                id: "a".into(),
                name: "f".into(),
                arguments: "{\"x\":1}".into()
            },
            CommonEvent::ToolCall {
                id: "b".into(),
                name: "g".into(),
                arguments: "{}".into()
            },
        ]
    );
}

#[test]
fn accumulator_first_seen_order_even_when_later_index_first() {
    let mut acc = ToolAccumulator::new();
    acc.push(&delta(2, Some("second"), Some("y"), Some("{}")));
    acc.push(&delta(1, Some("first"), Some("x"), Some("{}")));
    let ids: Vec<String> = acc
        .list()
        .into_iter()
        .map(|e| match e {
            CommonEvent::ToolCall { id, .. } => id,
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(ids, vec!["second".to_string(), "first".to_string()]);
    acc.clear();
    assert!(acc.is_empty());
}

#[test]
fn accumulator_normalizes_float_spelled_integers() {
    let mut acc = ToolAccumulator::new();
    acc.push(&delta(
        0,
        Some("a"),
        Some("spawn"),
        Some(r#"{"timeout_ms":30000.0,"ratio":0.5}"#),
    ));
    let CommonEvent::ToolCall { arguments, .. } = &acc.list()[0] else {
        unreachable!();
    };
    assert_eq!(arguments, r#"{"ratio":0.5,"timeout_ms":30000}"#);
}

// ---------------------------------------------------------------------------
// Retry decision logic (pure) — reproduces the §H named scenarios
// ---------------------------------------------------------------------------

#[test]
fn retry_zai_1305_is_retried_even_at_200() {
    // z.ai returns HTTP 200 with an overload code in the body.
    let body = r#"{"error":{"code":"1305","message":"temporarily overloaded"}}"#;
    assert!(is_zai_overload(body));
    assert_eq!(
        classify_body(200, is_zai_overload(body), 0, 4),
        BodyDecision::Retry
    );
}

#[test]
fn retry_503_is_retried() {
    assert_eq!(classify_body(503, false, 0, 4), BodyDecision::Retry);
}

#[test]
fn retry_400_and_401_are_fatal() {
    assert_eq!(classify_body(400, false, 0, 4), BodyDecision::Fatal);
    assert_eq!(classify_body(401, false, 0, 4), BodyDecision::Fatal);
    // Even if a backend hook says retryable, a fatal status wins.
    assert_eq!(classify_body(400, true, 0, 4), BodyDecision::Fatal);
}

#[test]
fn retry_gives_up_when_out_of_attempts() {
    assert_eq!(classify_body(503, false, 4, 4), BodyDecision::GiveUp);
    // Non-retryable, non-fatal status (e.g. 418) also gives up.
    assert_eq!(classify_body(418, false, 0, 4), BodyDecision::GiveUp);
}

#[test]
fn retry_all_zai_overload_codes_and_regex() {
    for code in ["1301", "1302", "1304", "1305"] {
        assert!(
            is_zai_overload(&format!("{{\"code\":\"{code}\"}}")),
            "code {code}"
        );
    }
    assert!(is_zai_overload("server is overloaded"));
    assert!(is_zai_overload("Too Many Requests"));
    assert!(is_zai_overload("please try again later"));
    assert!(!is_zai_overload(""));
    assert!(!is_zai_overload("all good"));
    // The zai backend delegates its body hook to is_zai_overload.
    assert!(ZaiBackend.is_retryable(200, "overloaded"));
    assert!(ZaiBackend.has_is_retryable());
}

#[test]
fn should_return_stream_matrix() {
    // event-stream 200 -> stream immediately (no body read), regardless of backend hook.
    assert!(should_return_stream(true, "text/event-stream", true));
    assert!(should_return_stream(
        true,
        "text/event-stream; charset=utf-8",
        false
    ));
    // 200 non-stream with a body hook (zai) -> must inspect the body first.
    assert!(!should_return_stream(true, "application/json", true));
    // 200 non-stream with no body hook (claude/codex/grok) -> stream anyway.
    assert!(should_return_stream(true, "application/json", false));
    // Not ok -> never a happy stream.
    assert!(!should_return_stream(false, "text/event-stream", false));
}

#[test]
fn network_error_retry_classification() {
    assert!(is_retryable_fetch_error("connection reset by peer"));
    assert!(is_retryable_fetch_error("operation timed out"));
    assert!(!is_retryable_fetch_error("invalid api key"));
    assert!(!is_retryable_fetch_error("invalid url"));
    assert!(!is_retryable_fetch_error("403 forbidden"));
    assert!(!is_retryable_fetch_error("auth error"));
    assert!(!is_retryable_fetch_error("certificate has expired")); // "cert"
    assert!(!is_retryable_fetch_error("hostname mismatch"));
}

#[test]
fn backoff_grows_and_caps() {
    assert_eq!(backoff_ms(1, 0), 500);
    assert_eq!(backoff_ms(2, 0), 1000);
    assert_eq!(backoff_ms(3, 0), 2000);
    assert_eq!(backoff_ms(7, 0), 30_000); // 500*64=32000 -> capped at 30000
    assert_eq!(backoff_ms(2, 123), 1123); // jitter added
}

// ---------------------------------------------------------------------------
// Path classification
// ---------------------------------------------------------------------------

#[test]
fn path_classification() {
    use crate::server::{
        estimate_anthropic_input_tokens, is_count_tokens, is_inference, is_models,
    };
    use axum::http::Method;
    assert!(is_inference(&Method::POST, "/v1/messages"));
    assert!(is_inference(&Method::POST, "/backend-api/codex/responses"));
    assert!(is_inference(&Method::POST, "/v1/chat/completions"));
    assert!(is_inference(&Method::POST, "/v1/completions"));
    assert!(!is_inference(&Method::GET, "/v1/messages"));
    assert!(!is_inference(&Method::POST, "/health"));
    assert!(!is_inference(&Method::POST, "/v1/messages/count_tokens"));
    assert!(is_count_tokens(&Method::POST, "/v1/messages/count_tokens"));
    assert!(is_models(&Method::GET, "/v1/models"));
    assert!(is_models(&Method::GET, "/models/"));
    assert!(!is_models(&Method::GET, "/models/foo"));
    assert!(!is_models(&Method::POST, "/v1/models"));
    assert_eq!(
        estimate_anthropic_input_tokens(
            br#"{"system":"abcd","messages":[{"content":"abcdefgh"}]}"#
        ),
        3
    );
}

// ---------------------------------------------------------------------------
// Claude adapter
// ---------------------------------------------------------------------------

#[test]
fn claude_backend_build_request_wire() {
    let _g = lock_models();
    reset_model_env();
    let req = CommonRequest {
        model: "claude-opus-4-8".into(),
        system: Some("Follow the rules.".into()),
        messages: vec![user("hello")],
        stream: true,
        max_tokens: Some(1234),
        ..Default::default()
    };
    let up = ClaudeBackend.build_request(&req, "tok-abc");
    assert_eq!(up.url, "https://api.anthropic.com/v1/messages?beta=true");
    assert_eq!(header(&up.headers, "authorization"), Some("Bearer tok-abc"));
    assert_eq!(header(&up.headers, "anthropic-version"), Some("2023-06-01"));
    assert_eq!(
        header(&up.headers, "anthropic-beta"),
        Some("claude-code-20250219,oauth-2025-04-20")
    );
    assert_eq!(
        header(&up.headers, "anthropic-dangerous-direct-browser-access"),
        Some("true")
    );

    let body: Value = serde_json::from_str(&up.body).unwrap();
    assert_eq!(body["model"], "claude-opus-4-8");
    assert_eq!(
        body["system"][0]["text"],
        "You are Claude Code, Anthropic's official CLI for Claude."
    );
    assert_eq!(body["system"][1]["text"], "Follow the rules.");
    assert_eq!(body["thinking"]["type"], "disabled");
    assert_eq!(body["max_tokens"], 1234);
    // Never send sampling params to Claude Code OAuth inference.
    assert!(body.get("temperature").is_none());
    assert!(body.get("top_p").is_none());
    assert!(body.get("top_k").is_none());
}

#[test]
fn claude_backend_token_extraction() {
    let up = ClaudeBackend.build_request(
        &CommonRequest {
            model: "x".into(),
            stream: true,
            ..Default::default()
        },
        r#"{"claudeAiOauth":{"accessToken":"oauth-tok"}}"#,
    );
    assert_eq!(
        header(&up.headers, "authorization"),
        Some("Bearer oauth-tok")
    );
    let up2 = ClaudeBackend.build_request(
        &CommonRequest {
            model: "x".into(),
            stream: true,
            ..Default::default()
        },
        r#"{"type":"claude-code-oauth-token","token":"ll-tok"}"#,
    );
    assert_eq!(header(&up2.headers, "authorization"), Some("Bearer ll-tok"));
}

#[test]
fn claude_backend_fable_keeps_thinking() {
    let _g = lock_models();
    reset_model_env();
    std::env::set_var("AAS_CLAUDE_MODELS", "claude-fable-5");
    let req = CommonRequest {
        model: "claude-fable-5".into(),
        stream: true,
        ..Default::default()
    };
    let up = ClaudeBackend.build_request(&req, "t");
    let body: Value = serde_json::from_str(&up.body).unwrap();
    assert_eq!(body["model"], "claude-fable-5");
    assert!(
        body.get("thinking").is_none(),
        "Fable cannot disable thinking, so the key is omitted"
    );
    std::env::remove_var("AAS_CLAUDE_MODELS");
}

#[test]
fn claude_backend_parse_stream_chunks() {
    let b = ClaudeBackend;
    // tool_use open carries id + name
    let evs = b.parse_stream_chunk("event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"read\"}}");
    assert_eq!(
        evs,
        vec![CommonEvent::ToolCallDelta {
            index: 1,
            id: Some("tu_1".into()),
            name: Some("read".into()),
            args_delta: None
        }]
    );
    // text delta
    let evs = b.parse_stream_chunk("data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}");
    assert_eq!(evs, vec![CommonEvent::Text { text: "hi".into() }]);
    // input_json_delta -> args
    let evs = b.parse_stream_chunk("data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"p\\\":1}\"}}");
    assert_eq!(
        evs,
        vec![CommonEvent::ToolCallDelta {
            index: 1,
            id: None,
            name: None,
            args_delta: Some("{\"p\":1}".into())
        }]
    );
    // message_stop -> done
    assert_eq!(
        b.parse_stream_chunk("data: {\"type\":\"message_stop\"}"),
        vec![CommonEvent::Done {
            finish_reason: Some("stop".into())
        }]
    );
    // error
    assert_eq!(
        b.parse_stream_chunk("data: {\"type\":\"error\",\"error\":{\"message\":\"boom\"}}"),
        vec![CommonEvent::Error {
            message: "boom".into()
        }]
    );
}

#[test]
fn claude_empty_end_turn_emits_materialized_text_and_stop_sequence() {
    let mut ctx = StreamCtx::new("cid".into(), 0, "model".into(), None);
    let out = ClaudeAgent.format_stream_chunk(
        &CommonEvent::Done {
            finish_reason: Some("stop".into()),
        },
        &mut ctx,
    );
    assert!(out.contains("content_block_start"));
    assert!(out.contains("text_delta"));
    assert!(out.contains("\"text\":\"\""));
    assert!(out.contains("\"stop_sequence\":null"));
    assert!(out.contains("message_stop"));
}

#[test]
fn claude_agent_parse_request_tools_and_messages() {
    let body = json!({
        "model": "claude-aas-glm-5.2",
        "system": "sys prompt",
        "stream": true,
        "max_tokens": 500,
        "tools": [{ "name": "search", "description": "d", "input_schema": { "type": "object" } }],
        "tool_choice": { "disable_parallel_tool_use": true },
        "messages": [
            { "role": "user", "content": "hi" },
            { "role": "assistant", "content": [ { "type": "text", "text": "ok" }, { "type": "tool_use", "id": "t1", "name": "search", "input": { "q": 1 } } ] },
            { "role": "user", "content": [ { "type": "tool_result", "tool_use_id": "t1", "content": "res", "is_error": true } ] }
        ]
    });
    let req = ClaudeAgent.parse_request("/v1/messages", &body);
    assert_eq!(req.model, "glm-5.2"); // claude-aas- prefix stripped
    assert_eq!(req.system.as_deref(), Some("sys prompt"));
    assert_eq!(req.parallel_tool_calls, Some(false));
    assert_eq!(req.tools.as_ref().unwrap()[0].name, "search");
    // messages: user, assistant(+toolcall), tool result
    assert_eq!(req.messages.len(), 3);
    assert_eq!(req.messages[1].role, "assistant");
    assert_eq!(req.messages[1].tool_calls.as_ref().unwrap()[0].id, "t1");
    assert_eq!(req.messages[2].role, "tool");
    assert_eq!(req.messages[2].tool_call_id.as_deref(), Some("t1"));
    assert_eq!(req.messages[2].is_error, Some(true));
}

#[test]
fn claude_agent_format_models_wraps_ids() {
    let choices = vec![
        crate::models::BackendChoice {
            id: "glm-5.2".into(),
            model: "glm-5.2".into(),
            effort: None,
        },
        crate::models::BackendChoice {
            id: "claude-opus-4-8".into(),
            model: "claude-opus-4-8".into(),
            effort: None,
        },
    ];
    let out = ClaudeAgent.format_models(&choices);
    assert_eq!(out["data"][0]["id"], "claude-aas-glm-5.2"); // wrapped
    assert_eq!(out["data"][0]["display_name"], "glm-5.2");
    assert_eq!(out["data"][1]["id"], "claude-opus-4-8"); // already claude* -> unchanged
    assert_eq!(out["has_more"], false);
}

// ---------------------------------------------------------------------------
// Codex adapter
// ---------------------------------------------------------------------------

#[test]
fn codex_backend_build_request_wire() {
    let _g = lock_models();
    reset_model_env();
    let req = CommonRequest {
        model: "gpt-5.5-high".into(),
        system: Some("instr".into()),
        messages: vec![user("go")],
        stream: true,
        ..Default::default()
    };
    let up = CodexBackend.build_request(
        &req,
        r#"{"tokens":{"access_token":"at","account_id":"acc"}}"#,
    );
    assert_eq!(up.url, "https://chatgpt.com/backend-api/codex/responses");
    assert_eq!(header(&up.headers, "authorization"), Some("Bearer at"));
    assert_eq!(header(&up.headers, "chatgpt-account-id"), Some("acc"));
    assert_eq!(
        header(&up.headers, "OpenAI-Beta"),
        Some("responses=experimental")
    );
    assert_eq!(header(&up.headers, "originator"), Some("codex_cli_rs"));
    let body: Value = serde_json::from_str(&up.body).unwrap();
    assert_eq!(body["model"], "gpt-5.5"); // effort split off
    assert_eq!(body["instructions"], "instr");
    assert_eq!(body["reasoning"]["effort"], "high");
    assert_eq!(body["stream"], true);
    assert_eq!(body["store"], false);
    assert_eq!(body["input"][0]["type"], "message");
    assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
}

#[test]
fn codex_backend_parse_stream_chunks() {
    let b = CodexBackend;
    assert_eq!(
        b.parse_stream_chunk("data: {\"type\":\"response.output_text.delta\",\"delta\":\"hey\"}"),
        vec![CommonEvent::Text { text: "hey".into() }]
    );
    let evs = b.parse_stream_chunk("data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"do\"}}");
    assert_eq!(
        evs,
        vec![CommonEvent::ToolCallDelta {
            index: 0,
            id: Some("c1".into()),
            name: Some("do".into()),
            args_delta: None
        }]
    );
    assert_eq!(b.parse_stream_chunk("data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{}\"}"), vec![CommonEvent::ToolCallDelta { index: 0, id: None, name: None, args_delta: Some("{}".into()) }]);
    assert_eq!(
        b.parse_stream_chunk("data: {\"type\":\"response.completed\"}"),
        vec![CommonEvent::Done {
            finish_reason: Some("stop".into())
        }]
    );
}

#[test]
fn codex_agent_namespace_flatten_and_split() {
    let body = json!({
        "model": "gpt-5.5",
        "instructions": "top",
        "stream": true,
        "tools": [
            { "type": "namespace", "name": "multi_agent_v1", "tools": [ { "name": "spawn_agent", "description": "s", "parameters": {} } ] },
            { "type": "function", "name": "plain_tool" }
        ],
        "input": [ { "type": "message", "role": "user", "content": [ { "type": "input_text", "text": "hi" } ] } ]
    });
    let req = CodexAgent.parse_request("/responses", &body);
    let names: Vec<&str> = req
        .tools
        .as_ref()
        .unwrap()
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert!(names.contains(&"multi_agent_v1__spawn_agent"));
    assert!(names.contains(&"plain_tool"));
    assert_eq!(
        req.tool_namespaces.as_deref(),
        Some(&["multi_agent_v1".to_string()][..])
    );

    // On the way out, a flattened tool call is split back into {name, namespace}.
    let mut ctx = StreamCtx::new("id".into(), 0, "m".into(), req.tool_namespaces.clone());
    ctx.first = false; // skip response.created for a focused assertion
    let out = CodexAgent.format_stream_chunk(
        &CommonEvent::ToolCall {
            id: "c1".into(),
            name: "multi_agent_v1__spawn_agent".into(),
            arguments: "{}".into(),
        },
        &mut ctx,
    );
    assert!(out.contains("\"namespace\":\"multi_agent_v1\""));
    assert!(out.contains("\"name\":\"spawn_agent\""));
}

#[test]
fn codex_agent_format_models_shape() {
    let choices = vec![crate::models::BackendChoice {
        id: "gpt-5.5-high".into(),
        model: "gpt-5.5".into(),
        effort: Some("high".into()),
    }];
    let out = CodexAgent.format_models(&choices);
    assert_eq!(out["models"][0]["slug"], "gpt-5.5-high");
    assert_eq!(out["models"][0]["default_reasoning_level"], "high");
    assert_eq!(out["models"][0]["context_window"], 200000);
    assert!(out["models"][0]["supported_reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .any(|level| level["effort"] == "ultra"));
}

// ---------------------------------------------------------------------------
// Grok adapter
// ---------------------------------------------------------------------------

#[test]
fn grok_backend_build_request_wire() {
    let _g = lock_models();
    reset_model_env();
    let req = CommonRequest {
        model: "grok-build".into(),
        messages: vec![user("hi")],
        stream: true,
        ..Default::default()
    };
    let up = GrokBackend.build_request(&req, "jwt-token");
    assert_eq!(
        up.url,
        "https://cli-chat-proxy.grok.com/v1/chat/completions"
    );
    assert_eq!(
        header(&up.headers, "authorization"),
        Some("Bearer jwt-token")
    );
    assert_eq!(
        header(&up.headers, "X-XAI-Token-Auth"),
        Some("xai-grok-cli")
    );
    assert_eq!(
        header(&up.headers, "x-grok-client-identifier"),
        Some("grok-shell")
    );
    assert_eq!(
        header(&up.headers, "x-grok-model-override"),
        Some("grok-build")
    );
    let body: Value = serde_json::from_str(&up.body).unwrap();
    assert_eq!(body["model"], "grok-build");
    assert_eq!(body["stream"], true);
}

#[test]
fn grok_backend_drops_reasoning_content() {
    let evs = GrokBackend.parse_stream_chunk("data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think\",\"content\":\"answer\"}}]}");
    // Only the real content becomes a Text event; reasoning_content is ignored.
    assert_eq!(
        evs,
        vec![CommonEvent::Text {
            text: "answer".into()
        }]
    );
    let evs = GrokBackend
        .parse_stream_chunk("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}");
    assert_eq!(
        evs,
        vec![CommonEvent::Done {
            finish_reason: Some("stop".into())
        }]
    );
}

#[test]
fn grok_backend_forwards_live_model_reasoning_effort() {
    let _g = lock_models();
    reset_model_env();
    std::env::set_var("AAS_GROK_MODELS", "grok-4.5:high");
    let up = GrokBackend.build_request(
        &CommonRequest {
            model: "grok-4.5-high".into(),
            messages: vec![user("hi")],
            stream: true,
            ..Default::default()
        },
        "jwt-token",
    );
    let body: Value = serde_json::from_str(&up.body).unwrap();
    assert_eq!(body["model"], "grok-4.5");
    assert_eq!(body["reasoning_effort"], "high");
    std::env::remove_var("AAS_GROK_MODELS");
    reset_model_env();
}

#[test]
fn grok_agent_stream_and_done_framing() {
    let mut ctx = StreamCtx::new("cid".into(), 100, "grok-build".into(), None);
    let first = GrokAgent.format_stream_chunk(&CommonEvent::Text { text: "hi".into() }, &mut ctx);
    assert!(first.contains("chat.completion.chunk"));
    assert!(first.contains("\"role\":\"assistant\"")); // role only on first
    let second = GrokAgent.format_stream_chunk(&CommonEvent::Text { text: "!".into() }, &mut ctx);
    assert!(!second.contains("\"role\":\"assistant\""));
    let done = GrokAgent.format_stream_chunk(
        &CommonEvent::Done {
            finish_reason: None,
        },
        &mut ctx,
    );
    assert!(done.contains("\"finish_reason\":\"stop\""));
    assert!(done.ends_with("data: [DONE]\n\n"));
}

#[test]
fn grok_agent_round_trips_chat_tool_calls() {
    let body = json!({
        "model": "grok-build",
        "stream": true,
        "messages": [
            { "role": "system", "content": "sys" },
            { "role": "user", "content": "hi" },
            { "role": "assistant", "content": null, "tool_calls": [ { "id": "tc1", "type": "function", "function": { "name": "f", "arguments": "{\"a\":1}" } } ] },
            { "role": "tool", "tool_call_id": "tc1", "content": "result" }
        ],
        "tools": [ { "type": "function", "function": { "name": "f", "parameters": {} } } ]
    });
    let req = GrokAgent.parse_request("/v1/chat/completions", &body);
    assert_eq!(req.system.as_deref(), Some("sys"));
    assert_eq!(req.messages.len(), 3); // system filtered out
    assert_eq!(req.messages[1].tool_calls.as_ref().unwrap()[0].id, "tc1");
    assert_eq!(req.messages[2].role, "tool");
    assert_eq!(req.tools.as_ref().unwrap()[0].name, "f");
}

// ---------------------------------------------------------------------------
// Z.AI backend
// ---------------------------------------------------------------------------

#[test]
fn zai_backend_thinking_and_headers() {
    let _g = lock_models();
    reset_model_env();
    // glm-5.2 default choice carries effort "high" -> thinking enabled.
    let up = ZaiBackend.build_request(
        &CommonRequest {
            model: "glm-5.2".into(),
            messages: vec![user("hi")],
            stream: true,
            ..Default::default()
        },
        "zkey",
    );
    assert_eq!(
        up.url,
        "https://api.z.ai/api/coding/paas/v4/chat/completions"
    );
    assert_eq!(header(&up.headers, "authorization"), Some("Bearer zkey"));
    assert_eq!(header(&up.headers, "Accept-Language"), Some("en-US,en"));
    let body: Value = serde_json::from_str(&up.body).unwrap();
    assert_eq!(body["thinking"]["type"], "enabled");
    assert!(body.get("reasoning_effort").is_none()); // GLM uses thinking, not reasoning_effort
                                                     // no max_tokens/temperature keys when unset (JSON.stringify drops undefined)
    assert!(body.get("max_tokens").is_none());
    assert!(body.get("temperature").is_none());

    // glm-4.5-air has no effort -> no thinking key.
    let up2 = ZaiBackend.build_request(
        &CommonRequest {
            model: "glm-4.5-air".into(),
            messages: vec![user("hi")],
            stream: true,
            ..Default::default()
        },
        "zkey",
    );
    let body2: Value = serde_json::from_str(&up2.body).unwrap();
    assert!(body2.get("thinking").is_none());
}

#[test]
fn zai_backend_parse_stream_chunks() {
    let evs =
        ZaiBackend.parse_stream_chunk("data: {\"choices\":[{\"delta\":{\"content\":\"tok\"}}]}");
    assert_eq!(evs, vec![CommonEvent::Text { text: "tok".into() }]);
    let evs = ZaiBackend.parse_stream_chunk(
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\ndata: [DONE]",
    );
    assert_eq!(
        evs,
        vec![CommonEvent::Done {
            finish_reason: Some("stop".into())
        }]
    );
}

// ---------------------------------------------------------------------------
// Models resolution / precedence
// ---------------------------------------------------------------------------

#[test]
fn models_defaults_per_provider() {
    let _g = lock_models();
    reset_model_env();
    let codex = backend_choices("codex");
    assert_eq!(codex.len(), 21);
    assert_eq!(codex[0].id, "gpt-5.6-sol-high");
    assert_eq!(codex[1].id, "gpt-5.6-sol-medium");
    assert_eq!(codex[2].id, "gpt-5.6-sol-low");
    assert!(codex
        .iter()
        .any(|choice| choice.id == "gpt-5.6-terra-ultra"));
    assert!(codex.iter().any(|choice| choice.id == "gpt-5.6-luna-max"));
    assert!(codex.iter().any(|choice| choice.id == "gpt-5.5-high"));
    let claude = backend_choices("claude");
    assert_eq!(claude[0].id, "claude-opus-4-8");
    let zai = backend_choices("zai");
    assert_eq!(zai.len(), 4);
    assert_eq!(zai[1].effort.as_deref(), Some("max"));
    assert_eq!(backend_choices("grok")[0].id, "grok-build");
}

#[test]
fn models_resolve_claude_tier_aliases_to_safe_codex_choices() {
    let _g = lock_models();
    reset_model_env();
    assert_eq!(
        detect_agent_tier("claude-haiku-4-5"),
        Some(AgentTier::Haiku)
    );
    assert_eq!(resolve_choice("codex", "haiku").id, "gpt-5.6-sol-low");
    assert_eq!(
        resolve_choice("codex", "claude-sonnet-4-6").id,
        "gpt-5.6-sol-medium"
    );
    assert_eq!(resolve_choice("codex", "opus").id, "gpt-5.6-sol-high");
    assert_eq!(resolve_choice("codex", "fable").id, "gpt-5.6-sol-xhigh");
}

#[test]
fn grok_live_models_expand_reasoning_efforts_default_first() {
    let choices = grok_models_to_choices(&[json!({
        "id": "grok-4.5",
        "model": "grok-4.5",
        "supports_reasoning_effort": true,
        "reasoning_efforts": [
            { "value": "low" },
            { "value": "high", "default": true }
        ]
    })]);
    assert_eq!(choices[0].id, "grok-4.5-high");
    assert_eq!(choices[0].effort.as_deref(), Some("high"));
    assert_eq!(choices[1].id, "grok-4.5-low");
}

#[test]
fn models_precedence_env_over_file_over_defaults() {
    let _g = lock_models();
    reset_model_env();

    // File override.
    let tmp = std::env::temp_dir().join(format!("aas-proxy-models-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&tmp, r#"{"zai":["glm-file-model"]}"#).unwrap();
    std::env::set_var("AAS_MODELS_CONFIG", tmp.to_string_lossy().to_string());
    std::env::remove_var("AAS_ZAI_MODELS");
    assert_eq!(backend_choices("zai")[0].id, "glm-file-model");

    // Env override wins over file.
    std::env::set_var("AAS_ZAI_MODELS", "glm-env:high,glm-two");
    let choices = backend_choices("zai");
    assert_eq!(choices[0].id, "glm-env-high");
    assert_eq!(choices[0].effort.as_deref(), Some("high"));
    assert_eq!(choices[1].id, "glm-two");

    // resolve_choice falls back to the first entry for an unknown id.
    assert_eq!(resolve_choice("zai", "does-not-exist").id, "glm-env-high");
    assert_eq!(resolve_choice("zai", "glm-two").id, "glm-two");

    std::env::remove_var("AAS_ZAI_MODELS");
    let _ = std::fs::remove_file(&tmp);
    reset_model_env();
}

// ---------------------------------------------------------------------------
// §H streaming invariants via the server's transcode helpers
// ---------------------------------------------------------------------------

#[test]
fn stream_buffers_tool_calls_and_flushes_before_done() {
    use crate::server::process_event;
    let agent = GrokAgent;
    let mut ctx = StreamCtx::new("cid".into(), 0, "grok-build".into(), None);
    let mut acc = ToolAccumulator::new();

    // Tool call fragments are held until the successful terminal event.
    assert!(process_event(
        &agent,
        &mut ctx,
        &mut acc,
        &delta(0, Some("t1"), Some("f"), Some("{}")),
    )
    .is_empty());
    let out = process_event(
        &agent,
        &mut ctx,
        &mut acc,
        &CommonEvent::Done {
            finish_reason: None,
        },
    );
    assert_eq!(out.len(), 2);
    assert!(out[0].contains("\"tool_calls\""));
    assert!(out[0].contains("\"id\":\"t1\""));
    assert!(out[1].contains("\"finish_reason\":\"tool_calls\""));
    assert!(out[1].ends_with("data: [DONE]\n\n"));
}

#[test]
fn claude_stream_error_discards_buffered_tools() {
    use crate::server::process_event;
    let mut ctx = StreamCtx::new("cid".into(), 0, "claude-opus-4-8".into(), None);
    let mut acc = ToolAccumulator::new();
    acc.push(&delta(0, Some("t1"), Some("f"), Some("{")));

    let chunks = process_event(
        &ClaudeAgent,
        &mut ctx,
        &mut acc,
        &CommonEvent::Error {
            message: "backend rejected request".into(),
        },
    );
    assert!(acc.is_empty());
    let joined = chunks.join("");
    assert!(joined.contains("event: error\ndata: "));
    assert!(joined.contains("\"type\":\"api_error\""));
    assert!(joined.contains("backend rejected request"));
    assert!(!joined.contains("tool_use"));
    assert!(!joined.contains("message_stop"));
}

#[test]
fn transformed_backends_recognize_terminal_errors() {
    let chat_error = r#"data: {"error":{"message":"upstream failed"}}"#;
    let expected = vec![CommonEvent::Error {
        message: "upstream failed".into(),
    }];
    assert_eq!(GrokBackend.parse_stream_chunk(chat_error), expected);
    assert_eq!(ZaiBackend.parse_stream_chunk(chat_error), expected);
    assert_eq!(
        CodexBackend.parse_stream_chunk(
            r#"data: {"type":"response.failed","response":{"error":{"message":"upstream failed"}}}"#
        ),
        expected
    );
    assert_eq!(
        CodexBackend.parse_stream_chunk(
            r#"data: {"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#
        ),
        vec![CommonEvent::Error {
            message: "upstream response incomplete: max_output_tokens".into(),
        }]
    );
}

#[tokio::test]
async fn transformed_upstream_requires_success_before_releasing_tool_calls() {
    use crate::server::{start_proxy, Credential, ProxyStartOptions};
    use axum::{body::Body, response::Response, routing::post, Router};
    use tokio::io::AsyncWriteExt;

    const PREFIX: &str = concat!(
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial text\"}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_test\",\"name\":\"lookup\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\"}}\n\n",
    );
    const COMPLETE: &str = concat!(
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"}\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    const ERROR: &str =
        "event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"upstream failed\"}}\n\n";

    for (tail, interrupted, expected_error) in [
        (COMPLETE, false, None),
        ("", false, Some("upstream stream ended unexpectedly")),
        ("", true, Some("upstream stream interrupted")),
        (ERROR, false, Some("upstream failed")),
    ] {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let body = format!("{PREFIX}{tail}");
        let upstream = if interrupted {
            tokio::spawn(async move {
                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    // Declare an additional byte and then end the connection mid-body.
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len() + 1
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.shutdown().await.unwrap();
                    // Drain the request so the server sends FIN rather than resetting the socket.
                    tokio::io::copy(&mut socket, &mut tokio::io::sink())
                        .await
                        .unwrap();
                }
            })
        } else {
            let app = Router::new().route(
                "/v1/messages",
                post(move || async move {
                    Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(Body::from(body))
                        .unwrap()
                }),
            );
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() })
        };

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        for (frontend, path, success_marker, error_marker) in [
            ("grok", "chat/completions", "data: [DONE]", "\"error\":{"),
            (
                "codex",
                "responses",
                "response.completed",
                "event: response.failed",
            ),
        ] {
            let proxy = start_proxy(ProxyStartOptions {
                source_provider: frontend.into(),
                target_provider: "kimi".into(),
                target_endpoint: Some(endpoint.clone()),
                target_credential: Credential::default(),
                fallback_credentials: Vec::new(),
                tmp_dir: None,
                port: None,
                credential_refresher: None,
            })
            .await
            .unwrap();
            for stream in [true, false] {
                let res = client
                    .post(format!("{}/v1/{path}", proxy.url))
                    .bearer_auth(&proxy.auth_token)
                    .json(&json!({"model": "kimi-k2", "stream": stream}))
                    .send()
                    .await
                    .unwrap();
                let status = res.status();
                let body = res.text().await.unwrap();
                if let Some(error) = expected_error {
                    assert!(!body.contains("call_test"), "{body}");
                    assert!(!body.contains(success_marker), "{body}");
                    if stream {
                        assert_eq!(status, reqwest::StatusCode::OK);
                        assert!(body.contains("partial text"), "{body}");
                        assert_eq!(body.matches(error_marker).count(), 1, "{body}");
                        assert!(body.contains(error), "{body}");
                    } else {
                        assert_eq!(status, reqwest::StatusCode::BAD_GATEWAY);
                        assert_eq!(
                            serde_json::from_str::<Value>(&body).unwrap(),
                            json!({"error": {"message": error}})
                        );
                    }
                } else {
                    assert_eq!(status, reqwest::StatusCode::OK);
                    assert!(body.contains("call_test"), "{body}");
                    assert!(body.contains("partial text"), "{body}");
                    if stream {
                        assert!(body.contains(success_marker), "{body}");
                    }
                }
            }
            proxy.stop().await;
        }
        upstream.abort();
    }
}

// ---------------------------------------------------------------------------
// End-to-end server (no upstream needed for models / fake-auth routes)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn server_models_and_fake_auth_routes() {
    use crate::server::{start_proxy, Credential, ProxyStartOptions};
    let handle = start_proxy(ProxyStartOptions {
        fallback_credentials: Vec::new(),
        source_provider: "grok".into(),
        target_provider: "codex".into(),
        target_endpoint: None,
        target_credential: Credential {
            raw: Some("{}".into()),
            api_key: None,
        },
        tmp_dir: None,
        port: None,
        credential_refresher: None,
    })
    .await
    .unwrap();

    let client = reqwest::Client::new();
    let bearer = format!("Bearer {}", handle.auth_token);

    // Loopback access alone is insufficient: every route requires the per-run token.
    let unauthorized = client
        .get(format!("{}/v1/models", handle.url))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);

    // GET /v1/models -> grok agent frames an OpenAI list.
    let models: Value = client
        .get(format!("{}/v1/models", handle.url))
        .header(reqwest::header::AUTHORIZATION, &bearer)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(models["object"], "list");
    assert!(models["data"]
        .as_array()
        .map(|a| !a.is_empty())
        .unwrap_or(false));

    // Any non-inference request -> fake-auth checkpoint.
    let auth: Value = client
        .get(format!("{}/health", handle.url))
        .header("x-api-key", &handle.auth_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(auth["ok"], true);
    assert_eq!(auth["authenticated"], true);
    assert_eq!(auth["via"], "aas-proxy");

    let counted: Value = client
        .post(format!("{}/v1/messages/count_tokens", handle.url))
        .header(reqwest::header::AUTHORIZATION, &bearer)
        .json(&json!({
            "system": "abcd",
            "messages": [{ "role": "user", "content": "abcdefgh" }]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(counted["input_tokens"], 3);

    handle.stop().await;
}

#[tokio::test]
async fn server_rejects_invalid_and_oversized_inference_bodies() {
    use crate::server::{start_proxy, Credential, ProxyStartOptions};
    let handle = start_proxy(ProxyStartOptions {
        fallback_credentials: Vec::new(),
        source_provider: "grok".into(),
        target_provider: "codex".into(),
        target_endpoint: None,
        target_credential: Credential {
            raw: Some("{}".into()),
            api_key: None,
        },
        tmp_dir: None,
        port: None,
        credential_refresher: None,
    })
    .await
    .unwrap();
    let client = reqwest::Client::new();
    let bearer = format!("Bearer {}", handle.auth_token);

    let invalid = client
        .post(format!("{}/v1/chat/completions", handle.url))
        .header(reqwest::header::AUTHORIZATION, &bearer)
        .body("not-json")
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), reqwest::StatusCode::BAD_REQUEST);

    let oversized = client
        .post(format!("{}/v1/chat/completions", handle.url))
        .header(reqwest::header::AUTHORIZATION, &bearer)
        .body(vec![b'x'; 16 * 1024 * 1024 + 1])
        .send()
        .await
        .unwrap();
    assert_eq!(oversized.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

    handle.stop().await;
}

// ---------------------------------------------------------------------------
// Anthropic-compatible backend: relay, don't translate
// ---------------------------------------------------------------------------

/// A stand-in Kimi host. Records the body it was handed so the test can assert the proxy relayed
/// the agent's request instead of rebuilding it, and whether model discovery came knocking.
///
/// `/v1/models` deliberately fails: a served catalog would land in the process-global model cache
/// and race every other test in this file. Recording the hit proves discovery used this host.
async fn fake_anthropic_upstream(
    seen: std::sync::Arc<std::sync::Mutex<Option<Value>>>,
    models_hit: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> (String, tokio::task::JoinHandle<()>) {
    use axum::{routing::post, Json, Router};

    let recorder = seen.clone();
    let app = Router::new()
        .route(
            "/v1/models",
            axum::routing::get(move || {
                models_hit.store(true, std::sync::atomic::Ordering::SeqCst);
                async { axum::http::StatusCode::NOT_FOUND }
            }),
        )
        .route(
            "/v1/messages",
            post(move |Json(body): Json<Value>| {
                let recorder = recorder.clone();
                async move {
                    *recorder.lock().unwrap() = Some(body);
                    // Byte-for-byte what the client should receive back.
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        "event: message_start\ndata: {\"type\":\"message_start\"}\n\n\
                         event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                    )
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let join = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, join)
}

#[tokio::test]
async fn anthropic_backend_relays_the_request_instead_of_translating_it() {
    use crate::server::{start_proxy, Credential, ProxyStartOptions};

    let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
    let models_hit = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (base, upstream) = fake_anthropic_upstream(seen.clone(), models_hit.clone()).await;

    let handle = start_proxy(ProxyStartOptions {
        fallback_credentials: Vec::new(),
        source_provider: "claude".into(),
        target_provider: "kimi".into(),
        target_endpoint: Some(base.clone()),
        target_credential: Credential {
            raw: Some("sk-kimi-secret".into()),
            api_key: None,
        },
        tmp_dir: None,
        port: None,
        credential_refresher: None,
    })
    .await
    .unwrap();

    // Exactly the fields the COMMON round trip would drop.
    let sent = json!({
        "model": "kimi-k2-turbo-preview",
        "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
        "thinking": {"type": "enabled", "budget_tokens": 2048},
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA"}}
            ]
        }],
        "stream": true
    });
    let res = reqwest::Client::new()
        .post(format!("{}/v1/messages", handle.url))
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", handle.auth_token),
        )
        .json(&sent)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    let body = res.text().await.unwrap();

    // The upstream response is relayed untouched — not re-framed through COMMON.
    assert_eq!(
        body,
        "event: message_start\ndata: {\"type\":\"message_start\"}\n\n\
         event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
    );

    let got = seen
        .lock()
        .unwrap()
        .clone()
        .expect("upstream saw a request");
    assert_eq!(got["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(got["thinking"]["budget_tokens"], 2048);
    assert_eq!(
        got["messages"][0]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(got["messages"][0]["content"][1]["type"], "image");
    // Some real upstream model is always sent; which one the catalog resolves to is covered by
    // `passthrough_rewrites_the_picker_id_to_the_real_upstream_model`, which pins the catalog.
    assert!(got["model"].as_str().is_some_and(|m| !m.is_empty()));
    // Discovery must query the account's own host, not a hardcoded one.
    assert!(models_hit.load(std::sync::atomic::Ordering::SeqCst));

    handle.stop().await;
    upstream.abort();
}

#[tokio::test]
async fn anthropic_backend_relays_an_upstream_error_verbatim() {
    use crate::server::{start_proxy, Credential, ProxyStartOptions};
    use axum::{routing::post, Json, Router};

    // A wrong-platform key is the most likely real failure; the client must see the real status.
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            (
                axum::http::StatusCode::UNAUTHORIZED,
                Json(json!({ "error": { "message": "invalid api key" } })),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let upstream = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let handle = start_proxy(ProxyStartOptions {
        fallback_credentials: Vec::new(),
        source_provider: "claude".into(),
        target_provider: "kimi".into(),
        target_endpoint: Some(base),
        target_credential: Credential {
            raw: Some("sk-wrong-platform".into()),
            api_key: None,
        },
        tmp_dir: None,
        port: None,
        credential_refresher: None,
    })
    .await
    .unwrap();

    let res = reqwest::Client::new()
        .post(format!("{}/v1/messages", handle.url))
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", handle.auth_token),
        )
        .json(&json!({"model": "kimi-k2", "messages": [], "stream": true}))
        .send()
        .await
        .unwrap();

    assert_eq!(res.status(), reqwest::StatusCode::UNAUTHORIZED);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["error"]["message"], "invalid api key");

    handle.stop().await;
    upstream.abort();
}

#[test]
fn passthrough_rewrites_the_picker_id_to_the_real_upstream_model() {
    use crate::adapters::kimi::KimiBackend;
    use crate::types::BackendAdapter;

    let _g = lock_models();
    reset_model_env();
    // id "kimi-real-high" -> upstream model "kimi-real", so an unrewritten body is detectable.
    std::env::set_var("AAS_KIMI_MODELS", "kimi-real:high");

    let backend = KimiBackend::new(None);
    let up = backend
        .passthrough(
            "claude",
            &json!({ "model": "kimi-real-high", "messages": [] }),
            "sk-test",
        )
        .unwrap();
    let sent: Value = serde_json::from_str(&up.body).unwrap();
    assert_eq!(sent["model"], "kimi-real");

    // An id the catalog does not know still resolves to a real model rather than being forwarded.
    let up = backend
        .passthrough(
            "claude",
            &json!({ "model": "not-in-catalog", "messages": [] }),
            "sk-test",
        )
        .unwrap();
    let sent: Value = serde_json::from_str(&up.body).unwrap();
    assert_eq!(sent["model"], "kimi-real");

    reset_model_env();
}

#[test]
fn kimi_default_catalog_is_used_when_discovery_and_overrides_are_absent() {
    let _g = lock_models();
    reset_model_env();
    let kimi = backend_choices("kimi");
    assert!(!kimi.is_empty());
    assert_eq!(kimi[0].id, "kimi-k2-turbo-preview");
    // The alias resolves to the same catalog.
    assert_eq!(backend_choices("moonshot")[0].id, kimi[0].id);
}

#[test]
fn kimi_fallback_catalog_follows_the_account_host() {
    let _g = lock_models();
    reset_model_env();
    // The subscription console and the per-token platform publish different catalogs, so the
    // fallback must not offer models the account's host does not serve.
    let coding = backend_choices_for("kimi", Some("https://api.kimi.com/coding"));
    assert_eq!(coding[0].id, "kimi-for-coding");
    let token_billed = backend_choices_for("kimi", Some("https://api.moonshot.ai"));
    assert_eq!(token_billed[0].id, "kimi-k2-turbo-preview");
    // An unknown or absent host falls back to the per-token catalog, not to nothing.
    assert_eq!(
        backend_choices_for("kimi", None)[0].id,
        "kimi-k2-turbo-preview"
    );
    assert_eq!(
        resolve_choice_for("kimi", Some("https://api.kimi.com/coding"), "anything").model,
        "kimi-for-coding"
    );
}

#[tokio::test]
async fn fallback_is_bounded_sticky_and_only_for_http_429() {
    use crate::server::{start_proxy, Credential, ProxyStartOptions};
    use axum::{
        http::{HeaderMap, StatusCode},
        routing::post,
        Router,
    };
    use std::sync::{Arc, Mutex};

    // Exercise both the byte relay and translated request paths against a local host.
    for frontend in ["claude", "grok"] {
        for (primary_status, backup_status) in [
            (429, 200),
            (429, 429),
            (401, 200),
            (403, 200),
            (500, 200),
            (200, 200),
        ] {
            let seen = Arc::new(Mutex::new(Vec::<String>::new()));
            let recorder = seen.clone();
            let app = Router::new().route("/v1/messages", post(move |headers: HeaderMap| {
                let recorder = recorder.clone();
                async move {
                    let auth = headers["authorization"].to_str().unwrap().to_string();
                    let status = if auth == "Bearer primary" { primary_status } else { backup_status };
                    recorder.lock().unwrap().push(auth);
                    // An error carried in a successful stream must not trigger failover.
                    (StatusCode::from_u16(status).unwrap(),
                     [("content-type", "text/event-stream"), ("retry-after", "3600")],
                     "event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"limited in stream\"}}\n\n")
                }
            }));
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let upstream = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let handle = start_proxy(ProxyStartOptions {
                source_provider: frontend.into(),
                target_provider: "kimi".into(),
                target_endpoint: Some(base),
                target_credential: Credential {
                    raw: Some("primary".into()),
                    api_key: None,
                },
                fallback_credentials: vec![Credential {
                    raw: Some("backup".into()),
                    api_key: None,
                }],
                tmp_dir: None,
                port: None,
                credential_refresher: None,
            })
            .await
            .unwrap();
            let client = reqwest::Client::new();
            for _ in 0..2 {
                let path = if frontend == "claude" {
                    "v1/messages"
                } else {
                    "v1/chat/completions"
                };
                let res = client.post(format!("{}/{path}", handle.url))
                    .bearer_auth(&handle.auth_token)
                    .json(&json!({"model":"kimi-k2", "stream":true, "messages":[{"role":"user","content":"hello"}]}))
                    .send().await.unwrap();
                let expected = if primary_status == 429 {
                    backup_status
                } else {
                    primary_status
                };
                assert_eq!(res.status().as_u16(), expected, "{frontend}");
                let _ = res.text().await.unwrap();
            }
            let expected = match (primary_status, backup_status) {
                (429, 200) => vec!["Bearer primary", "Bearer backup", "Bearer backup"],
                (429, 429) => vec!["Bearer primary", "Bearer backup"],
                _ => vec!["Bearer primary", "Bearer primary"],
            };
            assert_eq!(
                *seen.lock().unwrap(),
                expected,
                "{frontend}: {primary_status}/{backup_status}"
            );
            let (answered, spent) = match (primary_status, backup_status) {
                (429, 200) => (Some(1), 1),
                (429, 429) => (None, 2),
                (200, _) => (Some(0), 0),
                _ => (None, 0),
            };
            assert_eq!(
                (handle.answered(), handle.spent()),
                (answered, spent),
                "{frontend}: {primary_status}/{backup_status}"
            );
            handle.stop().await;
            upstream.abort();
        }
    }
}

// --- Upstream lifetimes: long streams and expiring credentials (issue #20) ---

async fn serve_upstream(app: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let join = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, join)
}

/// An Anthropic-style upstream that streams `events` SSE events, waiting `gaps[i]` before each.
fn slow_stream_upstream(gaps: Vec<std::time::Duration>) -> axum::Router {
    use axum::{body::Body, response::Response, routing::post, Router};
    Router::new()
        .route(
            "/v1/models",
            axum::routing::get(|| async { axum::http::StatusCode::NOT_FOUND }),
        )
        .route(
            "/v1/messages",
            post(move || {
                let gaps = gaps.clone();
                async move {
                    let stream = futures_util::stream::unfold(0usize, move |i| {
                        let gaps = gaps.clone();
                        async move {
                            let gap = *gaps.get(i)?;
                            tokio::time::sleep(gap).await;
                            let event = format!("event: ping\ndata: {{\"n\":{i}}}\n\n");
                            Some((Ok::<_, std::io::Error>(event), i + 1))
                        }
                    });
                    Response::builder()
                        .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from_stream(stream))
                        .unwrap()
                }
            }),
        )
}

async fn kimi_proxy(
    base: &str,
    credential_refresher: Option<crate::server::CredentialRefresher>,
) -> crate::server::ProxyHandle {
    use crate::server::{start_proxy, Credential, ProxyStartOptions};
    start_proxy(ProxyStartOptions {
        fallback_credentials: Vec::new(),
        source_provider: "claude".into(),
        target_provider: "kimi".into(),
        target_endpoint: Some(base.to_string()),
        target_credential: Credential {
            raw: Some("sk-stale".into()),
            api_key: None,
        },
        tmp_dir: None,
        port: None,
        credential_refresher,
    })
    .await
    .unwrap()
}

async fn post_messages(handle: &crate::server::ProxyHandle) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{}/v1/messages", handle.url))
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", handle.auth_token),
        )
        .json(&json!({
            "model": "kimi-k2-turbo-preview",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_stream_that_outlasts_the_header_timeout_is_relayed_whole() {
    use crate::retry::{HEADER_TIMEOUT, STREAM_IDLE_TIMEOUT};
    // Each gap stays under the idle timeout; together they run well past the header timeout,
    // which used to bound the whole body.
    let gap = STREAM_IDLE_TIMEOUT / 4;
    let events = (HEADER_TIMEOUT.as_millis() / gap.as_millis()) as usize * 2 + 2;
    let (base, upstream) = serve_upstream(slow_stream_upstream(vec![gap; events])).await;
    let handle = kimi_proxy(&base, None).await;

    let started = std::time::Instant::now();
    let res = post_messages(&handle).await;
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    let body = res.text().await.expect("the stream finishes cleanly");
    assert!(started.elapsed() > HEADER_TIMEOUT);
    assert_eq!(body.matches("event: ping").count(), events, "{body}");

    handle.stop().await;
    upstream.abort();
}

#[tokio::test]
async fn an_upstream_that_goes_quiet_mid_stream_is_cut_off() {
    use crate::retry::STREAM_IDLE_TIMEOUT;
    use futures_util::StreamExt;
    let stall = STREAM_IDLE_TIMEOUT * 4;
    let (base, upstream) =
        serve_upstream(slow_stream_upstream(vec![std::time::Duration::ZERO, stall])).await;
    let handle = kimi_proxy(&base, None).await;

    let started = std::time::Instant::now();
    let res = post_messages(&handle).await;
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    // Keep what arrived before the relay ended, so an early disconnect cannot pass for a timeout.
    let mut body = String::new();
    let mut chunks = res.bytes_stream();
    while let Some(Ok(chunk)) = chunks.next().await {
        body.push_str(&String::from_utf8_lossy(&chunk));
    }
    let elapsed = started.elapsed();
    assert!(
        body.contains("\"n\":0"),
        "the first event is relayed: {body}"
    );
    assert!(!body.contains("\"n\":1"), "{body}");
    assert!(
        elapsed >= STREAM_IDLE_TIMEOUT && elapsed < stall,
        "the idle timeout ends the relay instead of waiting out the stall ({elapsed:?})"
    );

    handle.stop().await;
    upstream.abort();
}

/// An upstream that accepts only `Bearer sk-fresh` and counts the requests it rejected.
fn credential_checking_upstream(
    rejected: std::sync::Arc<std::sync::atomic::AtomicUsize>,
) -> axum::Router {
    use axum::{http::HeaderMap, routing::post, Router};
    Router::new()
        .route(
            "/v1/models",
            axum::routing::get(|| async { axum::http::StatusCode::NOT_FOUND }),
        )
        .route(
            "/v1/messages",
            post(move |headers: HeaderMap| {
                let rejected = rejected.clone();
                async move {
                    let auth = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth == "Bearer sk-fresh" {
                        (
                            axum::http::StatusCode::OK,
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            "event: message_stop\ndata: {}\n\n",
                        )
                    } else {
                        rejected.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        (
                            axum::http::StatusCode::UNAUTHORIZED,
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            "{\"error\":\"expired\"}",
                        )
                    }
                }
            }),
        )
}

#[tokio::test]
async fn a_401_renews_the_credential_once_and_later_requests_keep_it() {
    use crate::server::{Credential, CredentialRefresher};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let rejected = std::sync::Arc::new(AtomicUsize::new(0));
    let (base, upstream) = serve_upstream(credential_checking_upstream(rejected.clone())).await;
    let renewals = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = renewals.clone();
    let refresher: CredentialRefresher = std::sync::Arc::new(move |index| {
        assert_eq!(index, 0);
        counter.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Some(Credential {
                raw: Some("sk-fresh".into()),
                api_key: None,
            })
        })
    });
    let handle = kimi_proxy(&base, Some(refresher)).await;

    for _ in 0..3 {
        let res = post_messages(&handle).await;
        assert_eq!(res.status(), reqwest::StatusCode::OK);
        assert!(res.text().await.unwrap().contains("message_stop"));
    }
    assert_eq!(
        rejected.load(Ordering::SeqCst),
        1,
        "only the first request hit the stale token"
    );
    assert_eq!(
        renewals.load(Ordering::SeqCst),
        1,
        "renewed once, then reused"
    );

    handle.stop().await;
    upstream.abort();
}

#[tokio::test]
async fn a_401_is_returned_when_there_is_nothing_newer() {
    use crate::server::{Credential, CredentialRefresher};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let rejected = std::sync::Arc::new(AtomicUsize::new(0));
    let (base, upstream) = serve_upstream(credential_checking_upstream(rejected.clone())).await;
    // The store still holds the same token the upstream rejected.
    let refresher: CredentialRefresher = std::sync::Arc::new(|_| {
        Box::pin(async {
            Some(Credential {
                raw: Some("sk-stale".into()),
                api_key: None,
            })
        })
    });
    let handle = kimi_proxy(&base, Some(refresher)).await;
    let res = post_messages(&handle).await;
    assert_eq!(res.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        rejected.load(Ordering::SeqCst),
        1,
        "no retry with the same token"
    );

    // Without a refresher the 401 goes straight back, as before.
    let plain = kimi_proxy(&base, None).await;
    assert_eq!(
        post_messages(&plain).await.status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    handle.stop().await;
    plain.stop().await;
    upstream.abort();
}

/// An upstream for `/v1/messages` that answers by bearer token: 200 for the listed good tokens,
/// 429 for the rate-limited ones, 401 otherwise.
fn token_upstream(ok: &'static [&'static str], limited: &'static [&'static str]) -> axum::Router {
    use axum::{http::HeaderMap, routing::post, Router};
    Router::new()
        .route(
            "/v1/models",
            axum::routing::get(|| async { axum::http::StatusCode::NOT_FOUND }),
        )
        .route(
            "/v1/messages",
            post(move |headers: HeaderMap| async move {
                let token = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.strip_prefix("Bearer "))
                    .unwrap_or("")
                    .to_string();
                let status = if ok.contains(&token.as_str()) {
                    axum::http::StatusCode::OK
                } else if limited.contains(&token.as_str()) {
                    axum::http::StatusCode::TOO_MANY_REQUESTS
                } else {
                    axum::http::StatusCode::UNAUTHORIZED
                };
                (
                    status,
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"type\":\"message_stop\"}\n\n",
                )
            }),
        )
}

fn map_refresher(
    fresh: &'static [&'static str],
    calls: std::sync::Arc<std::sync::Mutex<Vec<usize>>>,
) -> crate::server::CredentialRefresher {
    std::sync::Arc::new(move |index| {
        calls.lock().unwrap().push(index);
        let token = fresh.get(index).copied();
        Box::pin(async move {
            token.map(|t| crate::server::Credential {
                raw: Some(t.into()),
                api_key: None,
            })
        })
    })
}

#[tokio::test]
async fn a_translated_request_renews_on_401_too() {
    use crate::server::{start_proxy, Credential, ProxyStartOptions};
    let (base, upstream) = serve_upstream(token_upstream(&["sk-fresh"], &[])).await;
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let proxy = start_proxy(ProxyStartOptions {
        source_provider: "grok".into(),
        target_provider: "kimi".into(),
        target_endpoint: Some(base),
        target_credential: Credential {
            raw: Some("sk-stale".into()),
            api_key: None,
        },
        fallback_credentials: Vec::new(),
        tmp_dir: None,
        port: None,
        credential_refresher: Some(map_refresher(&["sk-fresh"], calls.clone())),
    })
    .await
    .unwrap();
    let res = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", proxy.url))
        .bearer_auth(&proxy.auth_token)
        .json(&json!({"model": "kimi-k2", "stream": true, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    assert!(res.text().await.unwrap().contains("[DONE]"));
    assert_eq!(*calls.lock().unwrap(), vec![0]);
    proxy.stop().await;
    upstream.abort();
}

#[tokio::test]
async fn failing_over_does_not_spend_the_next_accounts_renewal() {
    use crate::server::{start_proxy, Credential, ProxyStartOptions};
    // Primary: expired, and rate-limited once renewed. Fallback: expired, fine once renewed.
    let (base, upstream) = serve_upstream(token_upstream(&["sk-b-fresh"], &["sk-a-fresh"])).await;
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let proxy = start_proxy(ProxyStartOptions {
        source_provider: "claude".into(),
        target_provider: "kimi".into(),
        target_endpoint: Some(base),
        target_credential: Credential {
            raw: Some("sk-a".into()),
            api_key: None,
        },
        fallback_credentials: vec![Credential {
            raw: Some("sk-b".into()),
            api_key: None,
        }],
        tmp_dir: None,
        port: None,
        credential_refresher: Some(map_refresher(&["sk-a-fresh", "sk-b-fresh"], calls.clone())),
    })
    .await
    .unwrap();
    let res = post_messages(&proxy).await;
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    assert_eq!(*calls.lock().unwrap(), vec![0, 1]);
    proxy.stop().await;
    upstream.abort();
}

#[tokio::test]
async fn a_stuck_renewal_returns_the_401_instead_of_holding_the_request() {
    use crate::server::{start_proxy, Credential, CredentialRefresher, ProxyStartOptions};
    let (base, upstream) = serve_upstream(token_upstream(&["sk-fresh"], &[])).await;
    let refresher: CredentialRefresher = std::sync::Arc::new(|_| {
        Box::pin(async {
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            None
        })
    });
    let proxy = start_proxy(ProxyStartOptions {
        source_provider: "claude".into(),
        target_provider: "kimi".into(),
        target_endpoint: Some(base),
        target_credential: Credential {
            raw: Some("sk-stale".into()),
            api_key: None,
        },
        fallback_credentials: Vec::new(),
        tmp_dir: None,
        port: None,
        credential_refresher: Some(refresher),
    })
    .await
    .unwrap();
    let started = std::time::Instant::now();
    let res = post_messages(&proxy).await;
    assert_eq!(res.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    proxy.stop().await;
    upstream.abort();
}

fn counting_slow_refresher(
    delay: std::time::Duration,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
) -> crate::server::CredentialRefresher {
    std::sync::Arc::new(move |_| {
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            Some(crate::server::Credential {
                raw: Some("sk-fresh".into()),
                api_key: None,
            })
        })
    })
}

#[tokio::test]
async fn concurrent_401s_share_one_renewal() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (base, upstream) = serve_upstream(token_upstream(&["sk-fresh"], &[])).await;
    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let proxy = kimi_proxy(
        &base,
        Some(counting_slow_refresher(
            std::time::Duration::from_millis(300),
            calls.clone(),
        )),
    )
    .await;
    let results = futures_util::future::join_all((0..5).map(|_| post_messages(&proxy))).await;
    for res in results {
        assert_eq!(res.status(), reqwest::StatusCode::OK);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    proxy.stop().await;
    upstream.abort();
}

#[tokio::test]
async fn a_renewal_that_finishes_after_the_request_gave_up_is_still_used() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (base, upstream) = serve_upstream(token_upstream(&["sk-fresh"], &[])).await;
    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let slow = std::time::Duration::from_millis(2500); // longer than the test RENEWAL_TIMEOUT
    let proxy = kimi_proxy(&base, Some(counting_slow_refresher(slow, calls.clone()))).await;

    // The first request stops waiting and returns the 401; a second one during the renewal joins
    // it instead of starting another.
    let first = post_messages(&proxy).await;
    assert_eq!(first.status(), reqwest::StatusCode::UNAUTHORIZED);
    tokio::time::sleep(slow).await;
    let later = post_messages(&proxy).await;
    assert_eq!(later.status(), reqwest::StatusCode::OK);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    proxy.stop().await;
    upstream.abort();
}

#[tokio::test]
async fn a_refresher_that_panics_does_not_block_later_renewals() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (base, upstream) = serve_upstream(token_upstream(&["sk-fresh"], &[])).await;
    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let refresher: crate::server::CredentialRefresher = std::sync::Arc::new(move |_| {
        let first = counter.fetch_add(1, Ordering::SeqCst) == 0;
        Box::pin(async move {
            if first {
                panic!("refresher failed");
            }
            Some(crate::server::Credential {
                raw: Some("sk-fresh".into()),
                api_key: None,
            })
        })
    });
    let proxy = kimi_proxy(&base, Some(refresher)).await;
    assert_eq!(
        post_messages(&proxy).await.status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post_messages(&proxy).await.status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    proxy.stop().await;
    upstream.abort();
}
