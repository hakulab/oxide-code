//! Criterion benchmarks for `ox-core` hot paths.

use std::fmt::Write as _;
use std::hint::black_box;

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use futures_util::{StreamExt as _, stream};
use indoc::{formatdoc, indoc, writedoc};
use ox_core::budget::{allocate_fair_budgets, truncate_chars_with_marker};
use ox_core::catalog::ModelCatalog;
use ox_core::client::{ClientError, anthropic, openai};
use ox_core::compaction::{
    SUMMARY_CLOSE_TAG, SUMMARY_OPEN_TAG, find_cut_point, parse_compaction_summary,
};
use ox_core::frontmatter;
use ox_core::message::{ContentBlock, Message, Role};
use serde_json::json;

const SAMPLE_SKILL_MD: &str = indoc! {r#"
    ---
    # Skill metadata
    name: rust-refactor
    description: 'Safe Rust refactoring with clippy pedantic and zero-copy streaming checks.'
    activation: on-demand
    on-files:
      - '**/*.rs'
      - Cargo.toml
    on-tools:
      - edit
      - write
      - patch
    user-invocable: true
    ---

    # Rust Refactoring Guidelines

    1. Keep `ox-core` free of terminal UI dependencies.
    2. Use `#[expect(lint, reason = "...")]` when a lint suppression is justified.
    3. Run `cargo clippy --all-targets -- -D warnings` after every edit.
"#};

fn bench_compaction(c: &mut Criterion) {
    let mut group = c.benchmark_group("ox_core/compaction");

    let lengths: Vec<usize> = (0..64)
        .map(|i| if i % 4 == 0 { 120 } else { 400 + i * 95 })
        .collect();
    group.bench_function("allocate_fair_budgets_64", |b| {
        b.iter(|| allocate_fair_budgets(black_box(&lengths), black_box(16_000)));
    });

    let utf8_text = "Streaming compaction payload — 你好世界 — token budget check.\n".repeat(120);
    group.bench_function("truncate_chars_with_marker", |b| {
        b.iter(|| {
            truncate_chars_with_marker(
                black_box(&utf8_text),
                black_box(1_024),
                black_box("\n[truncated]"),
            )
        });
    });

    let messages = sample_conversation(16);
    group.bench_function("find_cut_point_48_msgs", |b| {
        b.iter(|| find_cut_point(black_box(&messages), black_box(2_000)));
    });

    let prior = sample_prior_summary();
    group.bench_function("parse_compaction_summary", |b| {
        b.iter(|| parse_compaction_summary(black_box(prior.as_str())));
    });

    group.finish();
}

fn bench_catalog(c: &mut Criterion) {
    let mut group = c.benchmark_group("ox_core/catalog");

    group.bench_function("builtin", |b| {
        b.iter(ModelCatalog::builtin);
    });

    let custom_toml = sample_catalog_toml();
    group.throughput(Throughput::Bytes(custom_toml.len() as u64));
    group.bench_function("from_toml_16_models", |b| {
        b.iter(|| {
            ModelCatalog::from_toml(black_box(&custom_toml))
                .expect("benchmark catalog TOML must parse")
        });
    });

    group.finish();
}

fn bench_sse_streaming(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("single-threaded Tokio runtime must initialize");

    let mut group = c.benchmark_group("ox_core/sse");

    let openai_payload = sample_openai_sse_payload();
    let openai_chunks = chunk_bytes(openai_payload.as_bytes(), 64);
    group.throughput(Throughput::Bytes(openai_payload.len() as u64));
    group.bench_function("openai_responses_64b_chunks", |b| {
        b.iter_batched(
            || openai_chunks.clone(),
            |chunks| {
                rt.block_on(async move {
                    let byte_stream =
                        stream::iter(chunks.into_iter().map(Ok::<Vec<u8>, ClientError>));
                    let mut events = openai::parse_sse_stream(byte_stream);
                    let mut count = 0usize;
                    while let Some(item) = events.next().await {
                        let event = item.expect("OpenAI SSE benchmark event must parse");
                        black_box(event);
                        count += 1;
                    }
                    count
                })
            },
            BatchSize::SmallInput,
        );
    });

    let anthropic_payload = sample_anthropic_sse_payload();
    let anthropic_chunks = chunk_bytes(anthropic_payload.as_bytes(), 64);
    group.throughput(Throughput::Bytes(anthropic_payload.len() as u64));
    group.bench_function("anthropic_messages_64b_chunks", |b| {
        b.iter_batched(
            || anthropic_chunks.clone(),
            |chunks| {
                rt.block_on(async move {
                    let byte_stream =
                        stream::iter(chunks.into_iter().map(Ok::<Vec<u8>, ClientError>));
                    let mut events = anthropic::parse_sse_stream(byte_stream);
                    let mut count = 0usize;
                    while let Some(item) = events.next().await {
                        let event = item.expect("Anthropic SSE benchmark event must parse");
                        black_box(event);
                        count += 1;
                    }
                    count
                })
            },
            BatchSize::SmallInput,
        );
    });

    group.finish();
}

fn bench_frontmatter(c: &mut Criterion) {
    let mut group = c.benchmark_group("ox_core/frontmatter");
    group.throughput(Throughput::Bytes(SAMPLE_SKILL_MD.len() as u64));
    group.bench_function("skill_parse", |b| {
        b.iter(|| {
            frontmatter::parse(black_box(SAMPLE_SKILL_MD))
                .expect("benchmark skill frontmatter must parse")
        });
    });
    group.finish();
}

fn sample_conversation(turns: usize) -> Vec<Message> {
    let mut messages = Vec::with_capacity(turns * 3);
    for idx in 0..turns {
        messages.push(Message::user(format!(
            "Inspect crate module {idx}, update the parser helper, and verify unit tests."
        )));
        messages.push(Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Text {
                    text: format!(
                        "Reading `crates/ox-core/src/mod_{idx}.rs` and editing the handler."
                    ),
                },
                ContentBlock::ToolCall {
                    id: format!("call_read_{idx}"),
                    name: "read".to_owned(),
                    arguments: json!({ "path": format!("crates/ox-core/src/mod_{idx}.rs") }),
                    thought_signature: None,
                },
                ContentBlock::ToolCall {
                    id: format!("call_edit_{idx}"),
                    name: "edit".to_owned(),
                    arguments: json!({
                        "path": format!("crates/ox-core/src/mod_{idx}.rs"),
                        "old_str": "fn old() {}",
                        "new_str": "fn updated() {}",
                    }),
                    thought_signature: None,
                },
            ],
        });
        messages.push(Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    call_id: format!("call_read_{idx}"),
                    content: "pub fn old() {}\n".repeat(40),
                    is_error: false,
                },
                ContentBlock::ToolResult {
                    call_id: format!("call_edit_{idx}"),
                    content: "ok".to_owned(),
                    is_error: false,
                },
            ],
        });
    }
    messages
}

fn sample_prior_summary() -> String {
    let modified = (0..24)
        .map(|idx| format!("crates/ox-core/src/modified_{idx}.rs"))
        .collect::<Vec<_>>()
        .join("\n");
    let read = (0..24)
        .map(|idx| format!("crates/ox-core/src/read_{idx}.rs"))
        .collect::<Vec<_>>()
        .join("\n");
    formatdoc! {r#"
        {SUMMARY_OPEN_TAG}
        ## Goal
        Refactor streaming parsers.

        <modified-files>
        {modified}
        </modified-files>

        <read-files>
        {read}
        </read-files>

        <archived-transcript session="bench-session" seq="0..=47" command="ox sessions show bench-session --full" />
        {SUMMARY_CLOSE_TAG}
    "#}
    .trim_end_matches('\n')
    .to_owned()
}

fn sample_catalog_toml() -> String {
    let mut out = String::new();
    for idx in 0..16 {
        let wire = match idx % 3 {
            0 => "openai",
            1 => "anthropic",
            _ => "google",
        };
        _ = writedoc!(
            out,
            r#"
                [[models]]
                id = "model-{idx}"
                name = "Benchmark Model {idx}"
                provider_wire = "{wire}"
                context_window = 200000
                max_output_tokens = 16384
                supports_reasoning = true
                supported_efforts = ["low", "medium", "high"]
                input_modalities = ["text", "image", "pdf"]
            "#
        );
    }
    out
}

fn sample_openai_sse_payload() -> String {
    let mut payload = String::new();
    for idx in 0..48 {
        let data = json!({
            "type": "response.output_text.delta",
            "delta": format!("token chunk {idx} with markdown `code` and prose. "),
        });
        _ = writedoc!(
            payload,
            "
                event: response.output_text.delta
                data: {data}

            "
        );
    }
    payload.push_str(indoc! {r#"
        event: response.reasoning_summary_text.delta
        data: {"type":"response.reasoning_summary_text.delta","delta":"Checking invariants before tool call."}

        event: response.output_item.done
        data: {"type":"response.output_item.done","item":{"type":"function_call","call_id":"call_1","name":"read","arguments":"{\"path\":\"Cargo.toml\"}"}}

        event: response.completed
        data: {"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":1200,"output_tokens":240}}}

        data: [DONE]

    "#});
    payload
}

fn sample_anthropic_sse_payload() -> String {
    let mut payload = String::from(indoc! {r#"
        event: message_start
        data: {"type":"message_start","message":{"usage":{"input_tokens":1200,"cache_read_input_tokens":400,"cache_creation_input_tokens":0}}}

        event: content_block_start
        data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

    "#});
    for idx in 0..48 {
        let data = json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {
                "type": "text_delta",
                "text": format!("token chunk {idx} with markdown `code` and prose. "),
            },
        });
        _ = writedoc!(
            payload,
            "
                event: content_block_delta
                data: {data}

            "
        );
    }
    payload.push_str(indoc! {r#"
        event: content_block_stop
        data: {"type":"content_block_stop","index":0}

        event: content_block_start
        data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tool_1","name":"read","input":{}}}

        event: content_block_delta
        data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}

        event: content_block_delta
        data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"Cargo.toml\"}"}}

        event: content_block_stop
        data: {"type":"content_block_stop","index":1}

        event: message_delta
        data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":240}}

        event: message_stop
        data: {"type":"message_stop"}

    "#});
    payload
}

fn chunk_bytes(bytes: &[u8], chunk_size: usize) -> Vec<Vec<u8>> {
    bytes.chunks(chunk_size).map(<[u8]>::to_vec).collect()
}

criterion_group!(
    benches,
    bench_compaction,
    bench_catalog,
    bench_sse_streaming,
    bench_frontmatter
);
criterion_main!(benches);
