//! Qualify persistent vector search correctness and latency across dimensions and sizes.
//!
//! Run with `cargo run --release -p thingd --no-default-features --features persistent,vectors
//! --example vector_search_profile`.

use std::error::Error;
use std::hint::black_box;
use std::time::Instant;

use thingd::{
    MemoryObject, ObjectStore, PersistentBackend, PersistentEngine, PersistentOpenOptions,
    PersistentSearchMode, VectorSearchOptions, VectorStore,
};

const COLD_SAMPLES: usize = 30;
const WARM_SAMPLES: usize = 30;
const TOP_K: usize = 10;

fn main() -> Result<(), Box<dyn Error>> {
    for (backend, backend_name) in [
        (PersistentBackend::RocksDb, "rocksdb"),
        (PersistentBackend::ThingDb, "thingdb"),
    ] {
        for candidates in [100, 1_000, 10_000] {
            for dimensions in [4, 128] {
                for filtered in [false, true] {
                    profile_case(backend, backend_name, candidates, dimensions, filtered)?;
                }
            }
        }
    }
    Ok(())
}

fn profile_case(
    backend: PersistentBackend,
    backend_name: &str,
    candidates: usize,
    dimensions: usize,
    filtered: bool,
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let collection = format!("vector-profile-{dimensions}-{candidates}");
    {
        let mut store = open_store(directory.path(), backend)?;
        populate(&mut store, &collection, candidates, dimensions)?;
    }

    let query = query_vector(dimensions);
    let options = search_options(filtered);
    let mut first_query = Vec::with_capacity(COLD_SAMPLES);
    for _ in 0..COLD_SAMPLES {
        let store = open_store(directory.path(), backend)?;
        let started = Instant::now();
        let hits = store.vector_search(&collection, &query, options.clone())?;
        first_query.push(started.elapsed().as_nanos());
        validate_hits(&hits, filtered, backend_name, candidates, dimensions)?;
        black_box(hits);
    }

    let store = open_store(directory.path(), backend)?;
    let mut warm = Vec::with_capacity(WARM_SAMPLES);
    let started = Instant::now();
    for _ in 0..WARM_SAMPLES {
        let sample_started = Instant::now();
        let hits = store.vector_search(&collection, &query, options.clone())?;
        warm.push(sample_started.elapsed().as_nanos());
        validate_hits(&hits, filtered, backend_name, candidates, dimensions)?;
        black_box(hits);
    }
    let warm_elapsed_ns = started.elapsed().as_nanos();
    first_query.sort_unstable();
    warm.sort_unstable();
    let filtered_candidates = if filtered {
        candidates.div_ceil(2)
    } else {
        candidates
    };
    let throughput = (WARM_SAMPLES as u128 * 1_000_000_000) / warm_elapsed_ns.max(1);
    println!(
        "backend={backend_name} os={} arch={} storage=temporary-disk candidates={candidates} filtered_candidates={filtered_candidates} dimensions={dimensions} filter={} top_k={TOP_K} first_query_samples={COLD_SAMPLES} warm_samples={WARM_SAMPLES} first_p50_ns={} first_p95_ns={} warm_p50_ns={} warm_p95_ns={} warm_throughput_queries_per_sec={throughput} memory=unavailable",
        std::env::consts::OS,
        std::env::consts::ARCH,
        if filtered { "even" } else { "none" },
        percentile(&first_query, 50),
        percentile(&first_query, 95),
        percentile(&warm, 50),
        percentile(&warm, 95),
    );
    Ok(())
}

fn open_store(
    path: &std::path::Path,
    backend: PersistentBackend,
) -> Result<PersistentEngine, Box<dyn Error>> {
    Ok(PersistentEngine::open_with_options(
        path,
        PersistentOpenOptions {
            backend,
            search_mode: PersistentSearchMode::Disabled,
            ..PersistentOpenOptions::default()
        },
    )?)
}

fn populate(
    store: &mut PersistentEngine,
    collection: &str,
    candidates: usize,
    dimensions: usize,
) -> Result<(), Box<dyn Error>> {
    for index in 0..candidates {
        #[allow(clippy::cast_precision_loss)]
        let ratio = (index as f32 / 100.0).min(1.5);
        let mut vector = vec![0.0; dimensions];
        vector[0] = ratio.sin();
        vector[1] = ratio.cos();
        let group = if index % 2 == 0 { "even" } else { "odd" };
        store.put_object(
            MemoryObject::new(
                collection,
                format!("vec-{index:06}"),
                format!(r#"{{"group":"{group}"}}"#),
            )
            .with_vector(vector),
        )?;
    }
    Ok(())
}

fn query_vector(dimensions: usize) -> Vec<f32> {
    let mut query = vec![0.0; dimensions];
    query[1] = 1.0;
    query
}

fn search_options(filtered: bool) -> VectorSearchOptions {
    VectorSearchOptions {
        top_k: Some(TOP_K),
        filter: filtered.then(|| serde_json::json!({"group": "even"})),
    }
}

fn validate_hits(
    hits: &[thingd::VectorSearchHit],
    filtered: bool,
    backend: &str,
    candidates: usize,
    dimensions: usize,
) -> Result<(), Box<dyn Error>> {
    let expected = (0..TOP_K)
        .map(|rank| {
            let index = if filtered { rank * 2 } else { rank };
            format!("vec-{index:06}")
        })
        .collect::<Vec<_>>();
    if hits.len() != TOP_K
        || hits
            .iter()
            .map(|hit| hit.id.as_str())
            .ne(expected.iter().map(String::as_str))
        || hits.windows(2).any(|pair| pair[0].score < pair[1].score)
        || (filtered && hits.iter().any(|hit| !hit.value.body.contains("\"even\"")))
    {
        return Err(format!(
            "{backend} incorrect vector results: candidates={candidates} dimensions={dimensions} filtered={filtered}"
        )
        .into());
    }
    Ok(())
}

const fn percentile(samples: &[u128], percentile: usize) -> u128 {
    let index = ((samples.len() - 1) * percentile).div_ceil(100);
    samples[index]
}
