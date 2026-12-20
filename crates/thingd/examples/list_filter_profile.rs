//! Compare persistent equality-filter work for declared and undeclared fields.
//!
//! Run with `cargo run --release --no-default-features --features thingdb-backend
//! --example list_filter_profile`.

use std::error::Error;
use std::time::Instant;

use thingd::{
    IndexDefinition, ListObjectsOptions, MemoryObject, ObjectStore, PersistentBackend,
    PersistentEngine, PersistentOpenOptions,
};

const PAGE_SIZE: u64 = 50;
const WARM_SAMPLES: usize = 15;

fn main() -> Result<(), Box<dyn Error>> {
    for size in [10_000, 100_000] {
        let directory = tempfile::tempdir()?;
        let mut store = PersistentEngine::open_with_options(
            directory.path(),
            PersistentOpenOptions {
                backend: PersistentBackend::ThingDb,
                ..PersistentOpenOptions::default()
            },
        )?;
        populate(&mut store, size)?;
        for field in [
            "selectiveIndexed",
            "selectiveUnindexed",
            "broadIndexed",
            "broadUnindexed",
        ] {
            let selectivity = if field.starts_with("selective") {
                "1%"
            } else {
                "50%"
            };
            for offset in [0, PAGE_SIZE] {
                profile_case(&mut store, size, field, selectivity, offset)?;
            }
        }
    }
    Ok(())
}

fn populate(store: &mut PersistentEngine, size: usize) -> Result<(), Box<dyn Error>> {
    for batch_start in (0..size).step_by(1_000) {
        let batch_end = (batch_start + 1_000).min(size);
        let objects = (batch_start..batch_end)
            .map(|index| {
                let selective = if index % 100 == 0 { "needle" } else { "other" };
                let broad = if index % 2 == 0 { "needle" } else { "other" };
                MemoryObject::new(
                    "filter-profile",
                    format!("object-{index:06}"),
                    format!(
                        r#"{{"selectiveIndexed":"{selective}","selectiveUnindexed":"{selective}","broadIndexed":"{broad}","broadUnindexed":"{broad}"}}"#
                    ),
                )
            })
            .collect::<Vec<_>>();
        store.put_objects_batch(objects)?;
    }
    for field in ["selectiveIndexed", "broadIndexed"] {
        store.create_index_definition(IndexDefinition {
            collection: "filter-profile".to_string(),
            field: field.to_string(),
            unique: false,
        })?;
    }
    Ok(())
}

fn profile_case(
    store: &mut PersistentEngine,
    size: usize,
    field: &str,
    selectivity: &str,
    offset: u64,
) -> Result<(), Box<dyn Error>> {
    let options = ListObjectsOptions {
        filter: vec![(field.to_string(), serde_json::json!("needle"))],
        limit: Some(PAGE_SIZE),
        offset: Some(offset),
        ..ListObjectsOptions::default()
    };
    let mut cold = Vec::with_capacity(5);
    let mut cold_rows = Vec::new();
    for _ in 0..5 {
        refresh_indexed_cache(store, size)?;
        let started = Instant::now();
        cold_rows = store.list_objects(Some(&["filter-profile".to_string()]), &options)?;
        cold.push(started.elapsed().as_nanos());
    }
    cold.sort_unstable();
    let mut warm = Vec::with_capacity(WARM_SAMPLES);
    for _ in 0..WARM_SAMPLES {
        let started = Instant::now();
        let rows = store.list_objects(Some(&["filter-profile".to_string()]), &options)?;
        warm.push(started.elapsed().as_nanos());
        std::hint::black_box(rows.len());
    }
    warm.sort_unstable();
    let scan_records = expected_examined(size, field, offset);
    let indexed = field.ends_with("Indexed");
    let selective = field.starts_with("selective");
    let uses_postings = indexed && selective;
    let posting_size = if selective {
        size.div_ceil(100)
    } else {
        size.div_ceil(2)
    };
    let cold_records_examined = if indexed {
        size + if uses_postings {
            posting_size
        } else {
            scan_records
        }
    } else {
        scan_records
    };
    let warm_records_examined = if uses_postings {
        posting_size
    } else {
        scan_records
    };
    println!(
        "records={size} field={field} selectivity={selectivity} page_size={PAGE_SIZE} offset={offset} returned={} cold_records_examined={cold_records_examined} warm_records_examined={warm_records_examined} cold_p50_ns={} cold_p95_ns={} warm_p50_ns={} warm_p95_ns={}",
        cold_rows.len(),
        percentile(&cold, 50),
        percentile(&cold, 95),
        percentile(&warm, 50),
        percentile(&warm, 95),
    );
    Ok(())
}

fn refresh_indexed_cache(store: &mut PersistentEngine, size: usize) -> Result<(), Box<dyn Error>> {
    let index = size.saturating_sub(1);
    let selective = if index % 100 == 0 { "needle" } else { "other" };
    let broad = if index % 2 == 0 { "needle" } else { "other" };
    store.put_object(MemoryObject::new(
        "filter-profile",
        format!("object-{index:06}"),
        format!(
            r#"{{"selectiveIndexed":"{selective}","selectiveUnindexed":"{selective}","broadIndexed":"{broad}","broadUnindexed":"{broad}"}}"#
        ),
    ))?;
    Ok(())
}

fn expected_examined(size: usize, field: &str, offset: u64) -> usize {
    let wanted = usize::try_from(offset).unwrap_or(usize::MAX) + PAGE_SIZE as usize;
    let selective = field.starts_with("selective");
    for index in 0..size {
        let matches = if selective {
            index % 100 == 0
        } else {
            index % 2 == 0
        };
        if matches {
            let matched_so_far = if selective {
                index / 100 + 1
            } else {
                index / 2 + 1
            };
            if matched_so_far == wanted {
                return index + 1;
            }
        }
    }
    size
}

fn percentile(samples: &[u128], percentile: usize) -> u128 {
    let index = ((samples.len() - 1) * percentile).div_ceil(100);
    samples[index]
}
