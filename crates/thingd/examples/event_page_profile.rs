//! Measure bounded newest-first event-page reads as stream history grows.
//!
//! Run with `cargo run --release -p thingd --no-default-features --features persistent
//! --example event_page_profile`.

use std::error::Error;
use std::hint::black_box;
use std::time::Instant;

use thingd::{
    EventLog, ListEventsPageOptions, MemoryEvent, PersistentBackend, PersistentEngine,
    PersistentOpenOptions,
};

const PAGE_SIZE: u64 = 50;
const PAGE_SIZE_USIZE: usize = 50;
const SAMPLES: usize = 30;
const BATCH_SIZE: usize = 1_000;
const STREAM: &str = "event-page-profile";

fn main() -> Result<(), Box<dyn Error>> {
    for (backend, backend_name) in [
        (PersistentBackend::RocksDb, "rocksdb"),
        (PersistentBackend::ThingDb, "thingdb"),
    ] {
        for event_count in [1_000, 10_000, 100_000] {
            let directory = tempfile::tempdir()?;
            let mut store = open_store(directory.path(), backend)?;
            populate(&mut store, event_count)?;
            drop(store);
            println!(
                "backend={backend_name} os={} arch={} storage=temporary-disk events={event_count} page_size={PAGE_SIZE}",
                std::env::consts::OS,
                std::env::consts::ARCH
            );

            let first_samples = profile_first_page(directory.path(), backend, event_count)?;
            let store = open_store(directory.path(), backend)?;
            let cursor = store
                .list_events_page(
                    STREAM,
                    ListEventsPageOptions {
                        limit: Some(PAGE_SIZE),
                        ..Default::default()
                    },
                )?
                .next_cursor
                .ok_or("expected a continuation cursor for the first page")?;
            let next_samples = profile_next_page(&store, &cursor, event_count)?;

            print_samples(backend_name, event_count, "first", &first_samples);
            print_samples(backend_name, event_count, "next", &next_samples);
        }
    }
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
            ..PersistentOpenOptions::default()
        },
    )?)
}

fn populate(store: &mut PersistentEngine, event_count: usize) -> Result<(), Box<dyn Error>> {
    for start in (0..event_count).step_by(BATCH_SIZE) {
        let end = (start + BATCH_SIZE).min(event_count);
        let events = (start..end)
            .map(|index| {
                MemoryEvent::new(STREAM, "benchmark.event", format!(r#"{{"index":{index}}}"#))
            })
            .collect();
        store.append_events_batch(events)?;
    }
    Ok(())
}

fn profile_first_page(
    path: &std::path::Path,
    backend: PersistentBackend,
    event_count: usize,
) -> Result<Vec<u128>, Box<dyn Error>> {
    let mut samples = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let store = open_store(path, backend)?;
        let started = Instant::now();
        let page = store.list_events_page(
            STREAM,
            ListEventsPageOptions {
                limit: Some(PAGE_SIZE),
                ..Default::default()
            },
        )?;
        samples.push(started.elapsed().as_nanos());
        validate_page(&page.events, page.has_more, event_count, "first")?;
        black_box(page);
    }
    Ok(samples)
}

fn profile_next_page(
    store: &PersistentEngine,
    cursor: &str,
    event_count: usize,
) -> Result<Vec<u128>, Box<dyn Error>> {
    let first = store.list_events_page(
        STREAM,
        ListEventsPageOptions {
            limit: Some(PAGE_SIZE),
            ..Default::default()
        },
    )?;
    let first_last_sequence = first
        .events
        .last()
        .ok_or("expected the first event page to be non-empty")?
        .sequence;
    let mut samples = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let started = Instant::now();
        let page = store.list_events_page(
            STREAM,
            ListEventsPageOptions {
                cursor: Some(cursor.to_string()),
                limit: Some(PAGE_SIZE),
                ..Default::default()
            },
        )?;
        samples.push(started.elapsed().as_nanos());
        validate_page(&page.events, page.has_more, event_count, "next")?;
        if page
            .events
            .iter()
            .any(|event| event.sequence >= first_last_sequence)
        {
            return Err("continuation page did not move to older events".into());
        }
        black_box(page);
    }
    Ok(samples)
}

fn validate_page(
    events: &[MemoryEvent],
    has_more: bool,
    event_count: usize,
    page_kind: &str,
) -> Result<(), Box<dyn Error>> {
    if events.len() != PAGE_SIZE_USIZE || !has_more {
        return Err(format!(
            "unexpected {page_kind} page for {event_count} events: returned={} has_more={has_more}",
            events.len()
        )
        .into());
    }
    if events
        .windows(2)
        .any(|pair| pair[0].sequence <= pair[1].sequence)
    {
        return Err(format!("{page_kind} page is not newest-first").into());
    }
    Ok(())
}

fn print_samples(backend: &str, event_count: usize, page: &str, samples: &[u128]) {
    let estimate = PAGE_SIZE_USIZE + 1;
    let scan_budget = PAGE_SIZE
        .saturating_mul(64)
        .max(PAGE_SIZE.saturating_add(1));
    println!(
        "backend={backend} events={event_count} page={page} page_size={PAGE_SIZE} samples={SAMPLES} estimated_sequence_probes={estimate} scan_budget={scan_budget} p50_ns={} p95_ns={}",
        percentile(samples, 50),
        percentile(samples, 95)
    );
}

fn percentile(samples: &[u128], percentile: usize) -> u128 {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let index = ((sorted.len() - 1) * percentile).div_ceil(100);
    sorted[index]
}
