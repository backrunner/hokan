use std::{
    fs,
    hint::black_box,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::Instant,
};

use hokan::{
    completion::{
        BufferSnapshot, Candidate, CandidateAction, CandidateKind, CandidateProvider,
        CandidateSource, Completeness, CompletionContext, CompletionEngine, CompletionMode,
        ProviderOutput, SyncQuality,
    },
    history::{HistoryIndex, HistoryPolicy},
    platform::CommandPathCache,
    providers::{CommandHelpCache, FilesystemProvider, HistoryProvider, PathCommandProvider},
    shell::{AliasCache, ShellKind},
    specs::SpecRegistry,
    terminal::{BufferRevision, QueryId, RiskLevel},
};

struct FixtureProvider(usize, usize);

impl CandidateProvider for FixtureProvider {
    fn id(&self) -> &'static str {
        "benchmark"
    }

    fn applies(&self, _: &CompletionContext) -> bool {
        true
    }

    fn complete(&self, context: &CompletionContext) -> ProviderOutput {
        ProviderOutput {
            candidates: (0..self.1)
                .map(|row| {
                    Candidate::new(
                        context.query_id,
                        format!("command-{}-{row}", self.0),
                        "completion pipeline benchmark",
                        None,
                        CandidateAction::None,
                        CandidateSource::Diagnostic,
                        CandidateKind::Diagnostic,
                        Completeness::ActionOnly,
                        RiskLevel::Low,
                        "benchmark",
                    )
                })
                .collect(),
            diagnostics: Vec::new(),
        }
    }
}

/// Measures collection/ranking/batching independently of filesystem and shell
/// latency. Run in release mode with --ignored --nocapture --test-threads=1.
#[test]
#[ignore = "manual release-mode completion pipeline benchmark"]
fn completion_pipeline_throughput() {
    measure_pipeline(8, 64, 100);
}

#[test]
#[ignore = "manual release-mode unlimited completion pipeline benchmark"]
fn unlimited_completion_pipeline_throughput() {
    measure_pipeline(8, 256, 0);
}

fn measure_pipeline(sources: usize, rows_per_source: usize, limit: usize) {
    let mut engine = CompletionEngine::new(limit, 8);
    for index in 0..sources {
        engine.register(FixtureProvider(index, rows_per_source));
    }
    let context = CompletionContext::new(
        QueryId::new(1),
        ShellKind::Zsh,
        PathBuf::from("/tmp"),
        BufferSnapshot::new("com", 3, BufferRevision::new(1), SyncQuality::Exact).expect("buffer"),
    )
    .expect("context");
    for _ in 0..100 {
        black_box(engine.complete(&context));
    }
    let mut durations = Vec::new();
    let mut batches = 0;
    for _ in 0..1_000 {
        let started = Instant::now();
        engine.complete_incremental(
            black_box(&context),
            |output, final_batch| {
                batches += 1;
                if final_batch {
                    let expected = if limit == 0 {
                        sources * rows_per_source
                    } else {
                        limit
                    };
                    assert_eq!(output.candidates.len(), expected);
                }
                black_box(output);
            },
            || false,
        );
        durations.push(started.elapsed());
    }
    durations.sort_unstable();
    eprintln!(
        "{sources} sources x {rows_per_source} candidates, limit={limit}, 1000 queries: p50={:?}, p95={:?}, batches/query={:.2}",
        durations[500],
        durations[950],
        batches as f64 / 1_000.0,
    );
}

/// Exercise the providers used by the shell with a large PATH, directory and
/// history, including records imported without a cwd and from another project.
#[test]
#[ignore = "manual release-mode local provider benchmark"]
fn local_completion_workloads() {
    let bin = tempfile::tempdir().expect("bin");
    let files = tempfile::tempdir().expect("files");
    let cwd = files.path().canonicalize().expect("cwd");
    for row in 0..2_000 {
        let path = bin.path().join(format!("hk-tool-{row:04}"));
        fs::write(&path, b"").expect("command");
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("executable");
        fs::write(cwd.join(format!("file-{row:04}")), b"").expect("file");
    }
    let commands = Arc::new(CommandPathCache::from_path(Some(bin.path().as_os_str())));
    let aliases = Arc::new(AliasCache::default());
    let specs = Arc::new(SpecRegistry::default());
    let help = Arc::new(CommandHelpCache::default());
    let policy = HistoryPolicy::new(1024, &[]).expect("policy");
    let mut history = HistoryIndex::default();
    for row in 0..100_000 {
        let directory = match row % 100 {
            0 => Some(cwd.as_path()),
            1..=49 => Some(bin.path()),
            _ => None,
        };
        history.ingest(
            &format!("echo task-{row:05}"),
            row,
            ShellKind::Zsh,
            directory,
            Some(0),
            &policy,
        );
    }

    let mut engine = CompletionEngine::new(0, 8);
    engine.register(PathCommandProvider::new(Arc::clone(&commands)));
    engine.register(HistoryProvider::new(
        Arc::new(RwLock::new(history)),
        commands,
        Arc::clone(&aliases),
        Arc::clone(&specs),
        Arc::clone(&help),
    ));
    engine.register(FilesystemProvider::new(false, specs, help, aliases));
    for (text, mode, expected) in [
        ("hk-tool-019", CompletionMode::Normal, "hk-tool-0199"),
        ("env hk-tool-", CompletionMode::Normal, "hk-tool-1999"),
        ("", CompletionMode::HistoryNavigation, "echo task-99900"),
        ("echo task-99", CompletionMode::Normal, "echo task-99900"),
        ("tsk99", CompletionMode::HistoryOnly, "echo task-99900"),
        (
            "echo task-99",
            CompletionMode::HistoryNavigation,
            "echo task-99900",
        ),
        ("cat file-199", CompletionMode::Normal, "file-1999"),
    ] {
        measure_local_query(&engine, &cwd, text, mode, expected);
    }
}

fn measure_local_query(
    engine: &CompletionEngine,
    cwd: &Path,
    text: &str,
    mode: CompletionMode,
    expected: &str,
) {
    let context = CompletionContext::new(
        QueryId::new(1),
        ShellKind::Zsh,
        cwd.to_owned(),
        BufferSnapshot::new(text, text.len(), BufferRevision::new(1), SyncQuality::Exact)
            .expect("buffer"),
    )
    .expect("context")
    .with_mode(mode);
    let reference = engine.complete(&context).candidates;
    assert!(
        reference.iter().any(|row| row.display.primary == expected),
        "{text:?}"
    );
    let mut first = Vec::new();
    let mut final_batch = Vec::new();
    for _ in 0..100 {
        let started = Instant::now();
        let mut first_elapsed = None;
        engine.complete_incremental(
            &context,
            |output, done| {
                let elapsed = started.elapsed();
                if !output.candidates.is_empty() {
                    first_elapsed.get_or_insert(elapsed);
                }
                if done {
                    final_batch.push(elapsed);
                    assert_eq!(output.candidates, reference);
                }
            },
            || false,
        );
        first.push(first_elapsed.expect("nonempty batch"));
    }
    first.sort_unstable();
    final_batch.sort_unstable();
    // Compare across builds without the temporary directory in filesystem IDs.
    let mut fingerprint = crc32fast::Hasher::new();
    for row in &reference {
        fingerprint.update(
            format!(
                "{:?}{:?}{:?}{:?}{:?}{:?}{:?}{:?}",
                row.display,
                row.edit,
                row.action,
                row.source,
                row.kind,
                row.completeness,
                row.risk,
                row.score
            )
            .as_bytes(),
        );
    }
    eprintln!(
        "{text:?} {mode:?}: {} rows, fingerprint={:08x}, first p95={:?}, final p50={:?} p95={:?}",
        reference.len(),
        fingerprint.finalize(),
        first[94],
        final_batch[49],
        final_batch[94]
    );
}
