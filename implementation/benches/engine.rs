//! Micro-benchmarks for the engine's hot data-path operations: interpolation, structural
//! matching, replacement maps (the `?(…)`/replace machinery the user flagged as slow), value
//! parsing, and text splitting. These deliberately exercise the `Value`/`Map` representation so
//! that a later switch to a purpose-built value type and a leaner map can be compared apples to
//! apples. Run with `cargo bench`.

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use std::hint::black_box;
use std::path::PathBuf;

use interpolation_engine::interp::{
    interpolate_inserts, join_values, recursive_interpolate, value_to_string,
};
use interpolation_engine::model::ProgramLoadContext;
use interpolation_engine::parser::{load_program, parse_insert_value};
use interpolation_engine::runtime::{ExecCtx, apply_replacement_maps, split_text, structural_match};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn ctx() -> ProgramLoadContext {
    ProgramLoadContext {
        program_path: PathBuf::from("/tmp/bench.ie"),
        program_dir: PathBuf::from("/tmp"),
        inserts_dir: None,
    }
}

fn inserts(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

/// One replacement map rule: `( patterns = [ … ], value = … )`.
fn rmap(pattern: &str, value: &str) -> Value {
    json!({ "patterns": [pattern], "value": value })
}

// ---------------------------------------------------------------------------
// Replacement maps — the flagged hot spot.
// ---------------------------------------------------------------------------
fn bench_replace(c: &mut Criterion) {
    // `apply_replacement_maps` is async and takes the executor context it would use to run a rule's
    // preludes. None of these rules have preludes, so a headless context and a fresh token measure
    // the matcher and rewriter alone.
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let exec = ExecCtx::headless(Arc::new(ctx())).expect("headless exec context");
    let token = CancellationToken::new();
    let ctx = ctx();
    let inserts = Map::new();

    let mut g = c.benchmark_group("replace_map");

    // Realistic: a handful of substitutions over a paragraph (e.g. templating / cleanup).
    let paragraph = "the quick brown fox jumps over the lazy dog. ".repeat(40);
    let maps = vec![
        rmap("*quick*", "{1}slow{2}"),
        rmap("*lazy*", "{1}energetic{2}"),
        rmap("*fox*", "{1}cat{2}"),
    ];
    g.throughput(Throughput::Bytes(paragraph.len() as u64));
    g.bench_function("paragraph_few_maps", |b| {
        b.iter(|| {
            rt.block_on(apply_replacement_maps(
                black_box(Value::String(paragraph.clone())),
                black_box(&maps),
                black_box(&inserts),
                black_box(&ctx),
                None,
                &exec,
                &token,
                "bench",
            ))
            .unwrap()
        })
    });

    // Pathological many-pass: rewrite one character per pass over a long string, so the number of
    // passes scales with the length and every pass rescans the whole (changing) value. This is the
    // shape that turns into O(n^2) and is closest to the slowness the user noticed.
    for n in [200usize, 400, 800] {
        let subject = "a".repeat(n);
        let maps = vec![rmap("*a*", "{1}b{2}")]; // replaces the first 'a' each pass; ~n passes
        g.throughput(Throughput::Elements(n as u64));
        g.bench_with_input(BenchmarkId::new("char_at_a_time", n), &n, |b, _| {
            b.iter(|| {
                rt.block_on(apply_replacement_maps(
                    black_box(Value::String(subject.clone())),
                    black_box(&maps),
                    black_box(&inserts),
                    black_box(&ctx),
                    None,
                    &exec,
                    &token,
                    "bench",
                ))
                .unwrap()
            })
        });
    }

    g.finish();
}

// ---------------------------------------------------------------------------
// Interpolation — runs on essentially every task.
// ---------------------------------------------------------------------------
fn bench_interpolate(c: &mut Criterion) {
    let ctx = ctx();
    let mut g = c.benchmark_group("interpolate");

    let ins = inserts(&[
        ("name", json!("Ada")),
        ("place", json!("the lab")),
        ("count", json!("42")),
    ]);
    let template =
        "Hello {name}, welcome to {place}. {name}, you have {count} messages, {name}. ".repeat(20);
    g.throughput(Throughput::Bytes(template.len() as u64));
    g.bench_function("string_many_keys", |b| {
        b.iter(|| {
            interpolate_inserts(
                black_box(&ins),
                black_box(&template),
                black_box(&ctx),
                true,
            )
            .unwrap()
        })
    });

    // Interpolation against a large insert map: exercises the map lookup (hashing short string
    // keys) on the hot path, to judge whether a faster hasher / leaner map would actually help.
    let many: Map<String, Value> = (0..200)
        .map(|i| (format!("key{i}"), json!(format!("value{i}"))))
        .collect();
    let big_template = (0..200)
        .map(|i| format!("{{key{i}}}"))
        .collect::<Vec<_>>()
        .join(" ");
    g.throughput(Throughput::Bytes(big_template.len() as u64));
    g.bench_function("string_200_keys_200_lookups", |b| {
        b.iter(|| {
            interpolate_inserts(
                black_box(&many),
                black_box(&big_template),
                black_box(&ctx),
                true,
            )
            .unwrap()
        })
    });

    // Whole-value interpolation over a task-shaped object (the per-task pass in execute_task).
    let task = json!({
        "cmd": "print",
        "line": 7,
        "text": "Hello {name}, you are in {place} with {count} items",
        "color": "blue",
    });
    g.bench_function("task_object", |b| {
        b.iter(|| {
            recursive_interpolate(black_box(&ins), black_box(task.clone()), black_box(&ctx), true)
                .unwrap()
        })
    });

    // A list of values, each interpolated (e.g. list_join / for-iteration material).
    let list = Value::Array(
        (0..64)
            .map(|i| Value::String(format!("item {i}: {{name}} at {{place}}")))
            .collect(),
    );
    g.bench_function("list_64", |b| {
        b.iter(|| {
            recursive_interpolate(black_box(&ins), black_box(list.clone()), black_box(&ctx), true)
                .unwrap()
        })
    });

    g.finish();
}

// ---------------------------------------------------------------------------
// Structural matching — the `?(…)` / replace pattern engine.
// ---------------------------------------------------------------------------
fn bench_match(c: &mut Criterion) {
    let mut g = c.benchmark_group("structural_match");

    // Glob over a long string: `'<prefix> *'` capturing the tail.
    let haystack = Value::String(format!("PREFIX {}", "x".repeat(2000)));
    let pat = Value::String("PREFIX *".to_string());
    g.throughput(Throughput::Bytes(2007));
    g.bench_function("glob_long_string", |b| {
        b.iter(|| {
            let mut caps = Vec::new();
            black_box(structural_match(
                black_box(&pat),
                black_box(&haystack),
                &mut caps,
            ))
        })
    });

    // Inner wildcard `'*needle*'` — has to scan for the needle.
    let hay2 = Value::String(format!("{}needle{}", "y".repeat(1000), "z".repeat(1000)));
    let pat2 = Value::String("*needle*".to_string());
    g.bench_function("glob_inner_needle", |b| {
        b.iter(|| {
            let mut caps = Vec::new();
            black_box(structural_match(black_box(&pat2), black_box(&hay2), &mut caps))
        })
    });

    // Structural list/object match with a `**` rest and nested object.
    let subject = json!([
        { "role": "user", "content": "hello there" },
        { "role": "assistant", "content": "hi" },
        { "role": "user", "content": "again" },
    ]);
    let pattern = json!([ { "role": "*", "content": "*" }, "**" ]);
    g.bench_function("nested_list_object", |b| {
        b.iter(|| {
            let mut caps = Vec::new();
            black_box(structural_match(
                black_box(&pattern),
                black_box(&subject),
                &mut caps,
            ))
        })
    });

    g.finish();
}

// ---------------------------------------------------------------------------
// Value parsing — `parse_insert_value` (saved state / blob round-trips).
// ---------------------------------------------------------------------------
fn bench_parse(c: &mut Criterion) {
    let mut g = c.benchmark_group("parse_value");

    let nested = "( order_index = 7, inserts = ( name = 'Ada', items = [ 'one', 'two', 'three', ( k = 'v', n = 'm' ) ], note = 'a longer string with some words in it' ) )";
    g.throughput(Throughput::Bytes(nested.len() as u64));
    g.bench_function("nested_object", |b| {
        b.iter(|| parse_insert_value(black_box(nested)).unwrap())
    });

    let big_list = format!("[ {} ]", "'element', ".repeat(128));
    g.bench_function("list_128", |b| {
        b.iter(|| parse_insert_value(black_box(&big_list)).unwrap())
    });

    g.finish();
}

// ---------------------------------------------------------------------------
// Text splitting — `text_split`.
// ---------------------------------------------------------------------------
fn bench_split(c: &mut Criterion) {
    let mut g = c.benchmark_group("split_text");
    let csv = "field,".repeat(1000);
    g.throughput(Throughput::Bytes(csv.len() as u64));
    g.bench_function("comma_1000", |b| {
        b.iter(|| split_text(black_box(&csv), black_box(","), false, false).unwrap())
    });
    g.finish();
}

// ---------------------------------------------------------------------------
// List join / value stringification — common collection + display ops.
// ---------------------------------------------------------------------------
fn bench_list_ops(c: &mut Criterion) {
    let mut g = c.benchmark_group("list_ops");

    let list: Vec<Value> = (0..64).map(|i| Value::String(format!("item-{i}"))).collect();
    g.bench_function("join_64", |b| {
        b.iter(|| join_values(black_box(list.clone())))
    });

    let nested = json!({
        "a": "hello", "b": ["x", "y", "z"], "c": { "d": "deep", "e": "value" }
    });
    g.bench_function("value_to_string_nested", |b| {
        b.iter(|| value_to_string(black_box(&nested)))
    });

    g.finish();
}

// ---------------------------------------------------------------------------
// Whole-program parse — the front-end cost of loading a real program.
// ---------------------------------------------------------------------------
fn bench_program_parse(c: &mut Criterion) {
    // A program with a representative spread of statements: assignments, interpolations, a proc,
    // a function, a match, and a for-loop.
    let mut src = String::from(
        "define shout(text) atom{ result = '{text}!' }\n\
         greeting = 'hello'\n\
         name = 'Ada'\n",
    );
    for i in 0..60 {
        src.push_str(&format!(
            "line{i} = '{{greeting}} {{name}} number {i}'\nprint(text = '{{line{i}}}\\n')\n"
        ));
    }
    let dir = std::env::temp_dir().join("ie-bench-parse");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("prog.ie");
    std::fs::write(&path, &src).unwrap();

    let mut g = c.benchmark_group("program_parse");
    g.throughput(Throughput::Bytes(src.len() as u64));
    g.bench_function("mixed_60_statements", |b| {
        b.iter(|| {
            let mut ctx = ProgramLoadContext::new(black_box(path.clone()), None).unwrap();
            load_program(&mut ctx).unwrap()
        })
    });
    g.finish();
}

criterion_group!(
    benches,
    bench_replace,
    bench_interpolate,
    bench_match,
    bench_parse,
    bench_split,
    bench_list_ops,
    bench_program_parse
);
criterion_main!(benches);
