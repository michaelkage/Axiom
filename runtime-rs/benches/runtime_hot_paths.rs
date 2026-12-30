use std::collections::BTreeMap;

use axiom_runtime::{
    artifacts::{seal_artifact, verify_artifact},
    contract::{
        AcceptanceCriterion, CommitMode, CriterionKind, FilesystemIsolation, IsolationPolicy,
        JobContract, NetworkIsolation, ResourceBudget, Trigger,
    },
    ledger::{sign_event, verify_event},
};
use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion};
use uuid::Uuid;

fn sample_contract() -> JobContract {
    JobContract {
        schema_version: 1,
        job_id: Uuid::nil(),
        idempotency_key: "criterion-benchmark".into(),
        tenant_id: "benchmark".into(),
        created_at_ms: 1_700_000_000_000,
        expires_at_ms: None,
        description: "Benchmark a representative Axiom execution contract.".into(),
        desired_outcome: serde_json::json!({
            "files": ["src/lib.rs", "src/runtime.rs"],
            "checks": ["format", "test", "clippy"]
        }),
        plugin_id: "opencode".into(),
        plugin_version: "benchmark".into(),
        trigger: Trigger::Immediate,
        budget: ResourceBudget {
            max_wall_time_ms: 300_000,
            max_cpu_time_ms: 240_000,
            max_memory_bytes: 1024 * 1024 * 1024,
            max_storage_bytes: 2 * 1024 * 1024 * 1024,
            max_network_bytes: 0,
            max_tokens: 16_384,
            max_processes: 16,
            max_concurrent_children: 4,
            max_retries: 2,
        },
        isolation: IsolationPolicy {
            filesystem: FilesystemIsolation::GitWorktree,
            network: NetworkIsolation::Deny,
            allow_production_writes: false,
        },
        max_attempts: 3,
        criteria: vec![
            AcceptanceCriterion {
                id: "unit-tests".into(),
                kind: CriterionKind::UnitTest,
                configuration: serde_json::json!({"command": "cargo test --all-targets"}),
                required: true,
            },
            AcceptanceCriterion {
                id: "static-analysis".into(),
                kind: CriterionKind::StaticAnalysis,
                configuration: serde_json::json!({"command": "cargo clippy"}),
                required: true,
            },
        ],
        commit_mode: CommitMode::HumanApproval,
        target: "local".into(),
        labels: BTreeMap::from([
            ("workload".into(), "interactive".into()),
            ("runtime".into(), "rust".into()),
        ]),
    }
}

fn contract_benchmarks(c: &mut Criterion) {
    let contract = sample_contract();
    let mut group = c.benchmark_group("job_contract");
    group.bench_function("canonical_serialize", |b| {
        b.iter(|| black_box(contract.canonical_bytes().expect("valid contract")))
    });
    group.bench_function("streaming_digest", |b| {
        b.iter(|| black_box(contract.digest().expect("valid contract")))
    });
    group.finish();
}

fn ledger_benchmarks(c: &mut Criterion) {
    let key = [0x5a; 32];
    let payload = vec![0x2a; 4096];
    let event = sign_event(
        &key,
        "benchmark-event",
        "benchmark-job",
        1,
        "OUTPUT_SEALED",
        1_700_000_000_000,
        "runtime",
        &"ab".repeat(32),
        None,
        &payload,
    )
    .expect("event should sign");

    let mut group = c.benchmark_group("signed_ledger_event");
    group.bench_function("sign_4k_payload", |b| {
        b.iter(|| {
            black_box(
                sign_event(
                    &key,
                    "benchmark-event",
                    "benchmark-job",
                    1,
                    "OUTPUT_SEALED",
                    1_700_000_000_000,
                    "runtime",
                    &"ab".repeat(32),
                    None,
                    black_box(&payload),
                )
                .expect("event should sign"),
            )
        })
    });
    group.bench_function("verify_4k_payload", |b| {
        b.iter(|| black_box(verify_event(&key, black_box(&event)).expect("event should verify")))
    });
    group.finish();
}

fn artifact_benchmarks(c: &mut Criterion) {
    let mut group = c.benchmark_group("artifact_integrity");
    for size in [1024_usize, 64 * 1024, 1024 * 1024, 16 * 1024 * 1024] {
        let bytes = vec![0x7b; size];
        let manifest = seal_artifact(
            Uuid::nil(),
            Uuid::from_u128(1),
            "benchmark-snapshot".into(),
            "application/octet-stream".into(),
            &bytes,
            1_700_000_000_000,
        )
        .expect("artifact should seal");
        group.bench_with_input(BenchmarkId::new("seal", size), &bytes, |b, bytes| {
            b.iter(|| {
                black_box(
                    seal_artifact(
                        Uuid::nil(),
                        Uuid::from_u128(1),
                        "benchmark-snapshot".into(),
                        "application/octet-stream".into(),
                        black_box(bytes),
                        1_700_000_000_000,
                    )
                    .expect("artifact should seal"),
                )
            })
        });
        group.bench_with_input(BenchmarkId::new("verify", size), &bytes, |b, bytes| {
            b.iter(|| black_box(verify_artifact(&manifest, black_box(bytes)).expect("artifact should verify")))
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    contract_benchmarks,
    ledger_benchmarks,
    artifact_benchmarks
);
criterion_main!(benches);
