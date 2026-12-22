use std::collections::HashSet;

use super::*;

/// Numbers in `-1..1` from a linear congruential generator.
struct Numbers(u64);

impl Numbers {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (self.0 >> 40) as f32 / (1 << 23) as f32 - 1.0
    }

    fn vectors(&mut self, rows: usize, dimensions: usize) -> Vec<f32> {
        (0..rows * dimensions).map(|_| self.next()).collect()
    }
}

fn index(dimensions: usize, metric: Metric) -> Result<Hnsw> {
    Hnsw::new(Config::new(dimensions, metric))
}

fn built(vectors: &[f32], dimensions: usize, metric: Metric, threads: usize) -> Result<Hnsw> {
    let keys: Vec<i64> = (0..(vectors.len() / dimensions) as i64).collect();
    let build = index(dimensions, metric)?.build(&keys, vectors, threads)?;
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| build.run(&|| false));
        }
    });
    Ok(build.finish())
}

fn saved(index: &Hnsw) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    index.save(&HashSet::new(), &mut |part| {
        bytes.extend_from_slice(part);
        Ok(())
    })?;
    Ok(bytes)
}

fn loaded(dimensions: usize, mut bytes: &[u8]) -> Result<Hnsw> {
    let mut index = index(dimensions, Metric::L2Squared)?;
    index.load(4, &mut |part| {
        let (read, rest) = bytes
            .split_at_checked(part.len())
            .ok_or_else(|| Error::invalid_input("the index ends too early"))?;
        part.copy_from_slice(read);
        bytes = rest;
        Ok(())
    })?;
    Ok(index)
}

/// FNV-1a.
fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn search(index: &Hnsw, query: &[f32], count: usize, allowed: impl FnMut(i64) -> bool) -> Result<Vec<i64>> {
    let neighbors = index.search(query, count, 64, allowed)?;
    assert!(neighbors.is_sorted_by(|left, right| left.distance <= right.distance));
    Ok(neighbors.iter().map(|neighbor| neighbor.key).collect())
}

/// How many of the 10 nearest vectors a search finds, on average over the queries.
fn recall(index: &Hnsw, vectors: &[f32], dimensions: usize, metric: Metric) -> Result<f64> {
    let queries = Numbers(99).vectors(100, dimensions);
    let mut found = 0;
    for query in queries.chunks(dimensions) {
        let mut exact: Vec<(f32, i64)> = vectors
            .chunks(dimensions)
            .zip(0..)
            .filter(|(_, key)| index.contains(*key))
            .map(|(vector, key)| (metric.distance(query, vector), key))
            .collect();
        exact.sort_by(|left, right| left.0.total_cmp(&right.0));
        let exact: HashSet<i64> = exact.iter().take(10).map(|(_, key)| *key).collect();
        let keys = search(index, query, 10, |_| true)?;
        assert_eq!(keys.len(), 10);
        found += keys.iter().filter(|key| exact.contains(key)).count();
    }
    Ok(found as f64 / 1000.0)
}

/// The hashes are those of the files `USearch` 2.26.1 saves after the same calls.
#[test]
#[cfg(target_arch = "aarch64")]
fn the_saved_graph_is_that_of_usearch() -> Result<()> {
    for (metric, dimensions, expected) in [
        (Metric::L2Squared, 3, 0x5186_2256_2040_50ca),
        (Metric::Cosine, 21, 0x3115_eaa5_7a7c_1c18),
        (Metric::InnerProduct, 40, 0xbf7a_57c2_b517_040d),
    ] {
        let vectors = Numbers(1).vectors(700, dimensions);
        let row = |row: usize| &vectors[row * dimensions..][..dimensions];
        let mut index = index(dimensions, metric)?;
        index.reserve(512, 3);
        for key in 0..500 {
            index.add(key as i64, row(key))?;
        }
        for key in (0..500).step_by(3) {
            assert!(index.remove(key));
        }
        index.reserve(1024, 3);
        for key in 500..700 {
            index.add(key as i64, row(key))?;
        }
        assert_eq!(hash(&saved(&index)?), expected, "{metric:?}");
    }
    Ok(())
}

#[test]
fn a_build_by_one_thread_equals_single_insertions() -> Result<()> {
    let vectors = Numbers(2).vectors(1000, 8);
    let build = built(&vectors, 8, Metric::Cosine, 1)?;
    let mut single = index(8, Metric::Cosine)?;
    single.reserve(1000, 1);
    for (vector, key) in vectors.chunks(8).zip(0..) {
        single.add(key, vector)?;
    }
    assert_eq!(hash(&saved(&build)?), hash(&saved(&single)?));
    assert_eq!(build.stats(), single.stats());
    Ok(())
}

#[test]
fn searches_find_the_nearest_vectors() -> Result<()> {
    for metric in [Metric::L2Squared, Metric::Cosine, Metric::InnerProduct] {
        for threads in [1, 4] {
            let vectors = Numbers(3).vectors(4000, 16);
            let mut index = built(&vectors, 16, metric, threads)?;
            let before = recall(&index, &vectors, 16, metric)?;
            assert!(before > 0.93, "{metric:?} with {threads} threads: {before}");
            for key in (0..4000).filter(|key| key % 4 != 0) {
                assert!(index.remove(key));
            }
            index.compact();
            assert_eq!(index.len(), 1000);
            let after = recall(&index, &vectors, 16, metric)?;
            assert!(
                after > 0.8,
                "{metric:?} with {threads} threads after removals: {after}"
            );
        }
    }
    Ok(())
}

#[test]
fn a_saved_index_goes_on_like_the_original() -> Result<()> {
    let vectors = Numbers(4).vectors(600, 5);
    let mut original = built(&vectors[..2500], 5, Metric::InnerProduct, 1)?;
    let mut hidden = Vec::new();
    original.save(&(100..200).collect(), &mut |part| {
        hidden.extend_from_slice(part);
        Ok(())
    })?;
    for key in 100..200 {
        original.remove(key);
    }
    let bytes = saved(&original)?;
    assert_eq!(hash(&hidden), hash(&bytes));
    let mut copy = loaded(5, &bytes)?;
    assert_eq!(copy.config().metric, Metric::InnerProduct);
    assert_eq!(copy.len(), 400);
    assert_eq!(hash(&saved(&copy)?), hash(&bytes));
    // The free slots are used in the order of the slots, so both graphs stay the same.
    for index in [&mut original, &mut copy] {
        for (vector, key) in vectors[2500..].chunks(5).zip(500..) {
            index.add(key, vector)?;
        }
    }
    assert_eq!(hash(&saved(&copy)?), hash(&saved(&original)?));
    Ok(())
}

#[test]
fn only_allowed_keys_are_found() -> Result<()> {
    let vectors = Numbers(5).vectors(2000, 4);
    let index = built(&vectors, 4, Metric::L2Squared, 1)?;
    let keys = search(&index, &vectors[..4], 20, |key| key % 50 == 0)?;
    assert_eq!(keys.len(), 20);
    assert_eq!(keys[0], 0);
    assert!(keys.iter().all(|key| key % 50 == 0));
    assert_eq!(search(&index, &vectors[..4], 20, |_| false)?, []);
    Ok(())
}

#[test]
fn an_empty_index_can_be_used() -> Result<()> {
    let mut index = index(3, Metric::L2Squared)?;
    assert_eq!(search(&index, &[0.0; 3], 5, |_| true)?, []);
    assert!(!index.remove(1));
    index.compact();
    assert_eq!(index.stats().max_level, 0);
    assert_eq!(loaded(3, &saved(&index)?)?.len(), 0);

    index.reserve(4, 1);
    index.add(7, &[1.0; 3])?;
    assert!(index.remove(7));
    assert_eq!(search(&index, &[0.0; 3], 5, |_| true)?, []);
    index.add(8, &[2.0; 3])?;
    assert_eq!(search(&index, &[0.0; 3], 5, |_| true)?, [8]);
    Ok(())
}

#[test]
fn wrong_calls_are_errors() -> Result<()> {
    let config = |m, m0| Config {
        m,
        m0,
        ..Config::new(2, Metric::L2Squared)
    };
    assert!(Hnsw::new(config(1, 2)).is_err());
    assert!(Hnsw::new(config(16, 8)).is_err());
    assert!(Hnsw::new(config(16, usize::MAX)).is_err());

    let mut index = index(2, Metric::L2Squared)?;
    assert!(index.add(1, &[0.0; 2]).is_err(), "no room");
    index.reserve(1, 1);
    assert!(index.add(1, &[0.0; 3]).is_err(), "other dimensions");
    index.add(1, &[0.0; 2])?;
    assert!(index.add(1, &[0.0; 2]).is_err(), "the key exists");
    assert!(index.add(2, &[0.0; 2]).is_err(), "no room left");
    assert!(index.search(&[0.0; 3], 1, 64, |_| true).is_err());
    Ok(())
}

/// Reading a damaged index is an error or gives an index that can be searched.
#[test]
fn damaged_bytes_are_no_crash() -> Result<()> {
    let vectors = Numbers(6).vectors(60, 2);
    let bytes = saved(&built(&vectors, 2, Metric::L2Squared, 1)?)?;
    for length in (0..bytes.len()).step_by(7) {
        assert!(loaded(2, &bytes[..length]).is_err());
    }
    for position in 0..bytes.len() {
        for bit in [0, 3, 7] {
            let mut damaged = bytes.clone();
            damaged[position] ^= 1 << bit;
            if let Ok(index) = loaded(2, &damaged) {
                search(&index, &[0.5; 2], 10, |_| true)?;
            }
        }
    }
    Ok(())
}
