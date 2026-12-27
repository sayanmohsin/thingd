//! Compare persistent equality-filter work for declared and undeclared fields.
//!
//! Run with `cargo run --release --no-default-features --features persistent
//! --example list_filter_profile`.

use std::error::Error;
use std::time::Instant;

use thingd::{
    IndexDefinition, ListObjectsOptions, MemoryObject, ObjectStore, PersistentBackend,
    PersistentEngine, PersistentOpenOptions,
};

const PAGE_SIZE: u64 = 50;
const PAGE_SIZE_USIZE: usize = 50;
const COLD_SAMPLES: usize = 30;
const WARM_SAMPLES: usize = 30;

fn main() -> Result<(), Box<dyn Error>> {
    for (backend, backend_name) in [
        (PersistentBackend::RocksDb, "rocksdb"),
        (PersistentBackend::ThingDb, "thingdb"),
    ] {
        for size in [10_000, 100_000] {
            let directory = tempfile::tempdir()?;
            let mut store = PersistentEngine::open_with_options(
                directory.path(),
                PersistentOpenOptions {
                    backend,
                    ..PersistentOpenOptions::default()
                },
            )?;
            populate(&mut store, size)?;
            println!(
                "backend={backend_name} os={} arch={} storage=temporary-disk write_scope={}",
                std::env::consts::OS,
                std::env::consts::ARCH,
                if std::env::var_os("THINGD_PROFILE_UNRELATED_WRITE").is_some() {
                    "unrelated_collection"
                } else {
                    "indexed_collection"
                }
            );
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
                    profile_case(&mut store, backend_name, size, field, selectivity, offset)?;
                }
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
    backend: &str,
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
    let expected = expected_ids(size, field, offset);
    let unrelated_write = std::env::var_os("THINGD_PROFILE_UNRELATED_WRITE").is_some();
    if unrelated_write {
        // Prime the cache before measuring writes to a different collection.
        store.list_objects(Some(&["filter-profile".to_string()]), &options)?;
    }
    let mut cold = Vec::with_capacity(COLD_SAMPLES);
    let mut cold_rows = Vec::new();
    for _ in 0..COLD_SAMPLES {
        refresh_indexed_cache(store, size)?;
        let started = Instant::now();
        cold_rows = store.list_objects(Some(&["filter-profile".to_string()]), &options)?;
        cold.push(started.elapsed().as_nanos());
        validate_rows(&cold_rows, &expected, backend, size, field, offset)?;
    }
    cold.sort_unstable();
    let mut warm = Vec::with_capacity(WARM_SAMPLES);
    for _ in 0..WARM_SAMPLES {
        let started = Instant::now();
        let rows = store.list_objects(Some(&["filter-profile".to_string()]), &options)?;
        warm.push(started.elapsed().as_nanos());
        validate_rows(&rows, &expected, backend, size, field, offset)?;
        std::hint::black_box(rows);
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
    let cold_records_examined = if indexed && !unrelated_write {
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
        "backend={backend} records={size} field={field} selectivity={selectivity} page_size={PAGE_SIZE} offset={offset} returned={} records_examined_estimate_cold={cold_records_examined} records_examined_estimate_warm={warm_records_examined} cold_samples={COLD_SAMPLES} warm_samples={WARM_SAMPLES} cold_p50_ns={} cold_p95_ns={} warm_p50_ns={} warm_p95_ns={}",
        cold_rows.len(),
        percentile(&cold, 50),
        percentile(&cold, 95),
        percentile(&warm, 50),
        percentile(&warm, 95),
    );
    Ok(())
}

fn expected_ids(size: usize, field: &str, offset: u64) -> Vec<String> {
    (0..size)
        .filter(|index| {
            if field.starts_with("selective") {
                index % 100 == 0
            } else {
                index % 2 == 0
            }
        })
        .skip(usize::try_from(offset).unwrap_or(usize::MAX))
        .take(PAGE_SIZE_USIZE)
        .map(|index| format!("object-{index:06}"))
        .collect()
}

fn validate_rows(
    rows: &[MemoryObject],
    expected: &[String],
    backend: &str,
    size: usize,
    field: &str,
    offset: u64,
) -> Result<(), Box<dyn Error>> {
    let actual = rows
        .iter()
        .map(|row| row.key.id.as_str())
        .collect::<Vec<_>>();
    let expected = expected.iter().map(String::as_str).collect::<Vec<_>>();
    if actual != expected {
        return Err(format!(
            "{backend} correctness mismatch: records={size} field={field} offset={offset}"
        )
        .into());
    }
    Ok(())
}

fn refresh_indexed_cache(store: &mut PersistentEngine, size: usize) -> Result<(), Box<dyn Error>> {
    // Optional mixed-workload scenario: writes to a different collection.
    if std::env::var_os("THINGD_PROFILE_UNRELATED_WRITE").is_some() {
        store.put_object(MemoryObject::new("other-collection", "write", "{}"))?;
        return Ok(());
    }
    let index = size.saturating_sub(1);
    let selective = if index.is_multiple_of(100) {
        "needle"
    } else {
        "other"
    };
    let broad = if index.is_multiple_of(2) {
        "needle"
    } else {
        "other"
    };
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
    let wanted = usize::try_from(offset).unwrap_or(usize::MAX) + PAGE_SIZE_USIZE;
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

const fn percentile(samples: &[u128], percentile: usize) -> u128 {
    let index = ((samples.len() - 1) * percentile).div_ceil(100);
    samples[index]
}
