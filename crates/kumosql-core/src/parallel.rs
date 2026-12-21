//! Deterministic data-parallel helpers built purely on `std::thread::scope`.
//!
//! No external dependencies (no thread-pool crate) are used. Every helper:
//! - falls back to sequential execution when the slice is smaller than two chunks
//!   so tiny inputs pay zero thread-spawn overhead;
//! - caps concurrency at `std::thread::available_parallelism()`;
//! - joins all spawned worker threads even if one panics, propagating the first
//!   panic after cleanup;
//! - returns results in **exact input index order** so callers observe
//!   byte-identical output regardless of thread scheduling.

use std::sync::atomic::{AtomicUsize, Ordering};

/// Number of worker threads to use for `len` items given a minimum chunk size.
///
/// Returns `1` when `len == 0`, `min_chunk == 0`, or `len < 2 * min_chunk`.
pub fn worker_count(len: usize, min_chunk: usize) -> usize {
    if len == 0 || min_chunk == 0 || len < min_chunk.saturating_mul(2) {
        return 1;
    }
    let available = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    let max_chunks = (len / min_chunk).max(1);
    available.min(max_chunks).max(1)
}

/// Apply `f` to every element of `items` in parallel using contiguous
/// deterministic chunks, returning results in exact input index order.
///
/// Runs sequentially with zero thread overhead when [`worker_count`] returns `1`.
/// Panics in worker threads are propagated after all sibling threads are joined.
pub fn par_map_ordered<T, R, F>(items: &[T], min_chunk: usize, f: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    let workers = worker_count(items.len(), min_chunk);
    if workers <= 1 {
        return items.iter().map(&f).collect();
    }

    let chunk_size = items.len().div_ceil(workers);
    let chunks: Vec<&[T]> = items.chunks(chunk_size).collect();
    let (last, rest) = chunks
        .split_last()
        .expect("chunks is non-empty when workers > 1");

    let (mut parts, last_part) = std::thread::scope(|scope| {
        let handles: Vec<_> = rest
            .iter()
            .map(|chunk| {
                let f = &f;
                scope.spawn(move || chunk.iter().map(f).collect::<Vec<R>>())
            })
            .collect();

        // Execute the final chunk on the calling thread to avoid one extra spawn.
        let last_part = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            last.iter().map(&f).collect::<Vec<R>>()
        }));

        let mut parts = Vec::with_capacity(handles.len() + 1);
        let mut first_panic = None;
        for handle in handles {
            match handle.join() {
                Ok(part) => parts.push(part),
                Err(payload) => {
                    if first_panic.is_none() {
                        first_panic = Some(payload);
                    }
                }
            }
        }
        if let Some(payload) = first_panic {
            std::panic::resume_unwind(payload);
        }
        match last_part {
            Ok(part) => (parts, part),
            Err(payload) => std::panic::resume_unwind(payload),
        }
    });

    parts.push(last_part);
    let mut out = Vec::with_capacity(items.len());
    for part in parts {
        out.extend(part);
    }
    out
}

/// Apply `f` to every element of `items` in parallel using dynamic index
/// claiming for load-balanced execution on heterogeneous tasks, returning
/// results in **exact input index order**.
///
/// Runs sequentially with zero thread overhead when [`worker_count`] returns `1`.
/// Panics in worker threads are propagated after all sibling threads are joined.
pub fn par_map_balanced<T, R, F>(items: &[T], min_chunk: usize, f: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    let workers = worker_count(items.len(), min_chunk);
    if workers <= 1 {
        return items.iter().map(&f).collect();
    }

    let next_idx = AtomicUsize::new(0);
    let len = items.len();

    let all_pairs: Vec<Vec<(usize, R)>> = std::thread::scope(|scope| {
        let run_worker = || {
            let mut local = Vec::new();
            loop {
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= len {
                    break;
                }
                local.push((idx, f(&items[idx])));
            }
            local
        };

        let handles: Vec<_> = (0..workers - 1).map(|_| scope.spawn(run_worker)).collect();

        let self_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run_worker));

        let mut results = Vec::with_capacity(workers);
        let mut first_panic = None;
        for handle in handles {
            match handle.join() {
                Ok(part) => results.push(part),
                Err(payload) => {
                    if first_panic.is_none() {
                        first_panic = Some(payload);
                    }
                }
            }
        }
        if let Some(payload) = first_panic {
            std::panic::resume_unwind(payload);
        }
        match self_res {
            Ok(part) => results.push(part),
            Err(payload) => std::panic::resume_unwind(payload),
        }
        results
    });

    let mut slots: Vec<Option<R>> = (0..len).map(|_| None).collect();
    for part in all_pairs {
        for (idx, val) in part {
            slots[idx] = Some(val);
        }
    }
    slots
        .into_iter()
        .map(|s| s.expect("every input index was processed"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_count_respects_threshold() {
        assert_eq!(worker_count(0, 4), 1);
        assert_eq!(worker_count(1, 1), 1);
        assert_eq!(worker_count(7, 4), 1);
        assert_eq!(worker_count(8, 0), 1);
        assert!(worker_count(8, 4) >= 1);
        assert!(worker_count(8, 4) <= 2);
    }

    #[test]
    fn par_map_ordered_handles_empty_single_and_large() {
        let empty: Vec<i32> = vec![];
        assert_eq!(par_map_ordered(&empty, 1, |x| x * 2), Vec::<i32>::new());

        let single = vec![42];
        assert_eq!(par_map_ordered(&single, 1, |x| x + 1), vec![43]);

        let small: Vec<usize> = (0..5).collect();
        assert_eq!(
            par_map_ordered(&small, 10, |x| x * 3),
            small.iter().map(|x| x * 3).collect::<Vec<_>>()
        );

        let large: Vec<usize> = (0..1027).collect();
        let expected: Vec<usize> = large
            .iter()
            .map(|x| x.wrapping_mul(2654435761) ^ 0x55)
            .collect();
        let got_a = par_map_ordered(&large, 8, |x| x.wrapping_mul(2654435761) ^ 0x55);
        let got_b = par_map_ordered(&large, 8, |x| x.wrapping_mul(2654435761) ^ 0x55);
        assert_eq!(got_a, expected);
        assert_eq!(got_b, expected);
    }

    #[test]
    fn par_map_balanced_preserves_exact_order() {
        let empty: Vec<i32> = vec![];
        assert_eq!(par_map_balanced(&empty, 1, |x| x * 2), Vec::<i32>::new());

        let single = vec![7];
        assert_eq!(par_map_balanced(&single, 1, |x| x * 2), vec![14]);

        let items: Vec<usize> = (0..513).collect();
        let expected: Vec<usize> = items.iter().map(|x| x * x + 3 * x + 1).collect();
        let got = par_map_balanced(&items, 4, |x| {
            // Simulate uneven work across indices without sleeping.
            let mut acc = 0usize;
            for k in 0..(x % 17) {
                acc = acc.wrapping_add(k);
            }
            let _ = acc;
            x * x + 3 * x + 1
        });
        assert_eq!(got, expected);
    }

    #[test]
    fn par_map_ordered_propagates_worker_panic() {
        let items: Vec<usize> = (0..64).collect();
        let result = std::panic::catch_unwind(|| {
            par_map_ordered(&items, 2, |x| {
                assert!(*x != 5, "boom-ordered");
                *x
            })
        });
        assert!(result.is_err());
    }

    #[test]
    fn par_map_balanced_propagates_worker_panic() {
        let items: Vec<usize> = (0..64).collect();
        let result = std::panic::catch_unwind(|| {
            par_map_balanced(&items, 2, |x| {
                assert!(*x != 5, "boom-balanced");
                *x
            })
        });
        assert!(result.is_err());
    }
}
