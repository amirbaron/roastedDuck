//! The pseudo text generator (DuckDB's `dbgen/text.cpp`): a pool of sentences built from
//! a small grammar, from which the comment columns take random slices.
//!
//! DuckDB 2.0.1 generates each chunk independently from a checkpoint. A pool
//! lives for one dbgen invocation, including its parallel workers.

use std::sync::{LazyLock, OnceLock};

use super::bm_utils::Distribution;
use super::dists::{Distributions, distributions};
use super::dss::{INITIAL_SEEDS, PS_CMNT_LEN, Seed, V_STR_HGH, V_STR_LOW, stream};
use super::rnd::dss_random;
use super::text_pool_checkpoints::CHECKPOINTS;

const CHUNK_SIZE: usize = 1 << 18;
const TEXT_POOL_SIZE: usize = (CHECKPOINTS.len() - 1) * CHUNK_SIZE;
/// PARTSUPP has the longest comments. A small overlap permits a borrowed
/// slice across a boundary without requiring adjacent allocations.
const OVERLAP: usize = (PS_CMNT_LEN as f64 * V_STR_HGH) as usize - 1;

/// A lookup table from a drawn weight to the member it selects (`gen_index`).
struct WordIndex {
    words: Vec<&'static [u8]>,
    max_weight: i64,
}

impl WordIndex {
    fn new(dist: &Distribution) -> Self {
        let max_weight = dist.max_weight();
        let words = (0..=max_weight)
            .map(|w| {
                let i = dist.list.iter().position(|&(weight, _)| weight >= w).unwrap_or(0);
                dist.member(i)
            })
            .collect();
        Self { words, max_weight }
    }

    /// `gen_text_index`: a word chosen by weight, followed by a space.
    fn push(&self, dest: &mut Vec<u8>, seed: &mut Seed) {
        let j = dss_random(1, self.max_weight, seed);
        dest.extend_from_slice(self.words[j as usize]);
        dest.push(b' ');
    }
}

/// The form chosen by one draw from a grammar distribution: the number of its first
/// `forms` cumulative weights below the draw.
fn pick_form(dist: &Distribution, forms: usize, seed: &mut Seed) -> usize {
    let j = dss_random(1, dist.max_weight(), seed);
    dist.list[..forms]
        .iter()
        .filter(|&&(weight, _)| weight < j)
        .count()
}

/// The sentence generator of `init_text_pool`.
struct SentenceGenerator<'a> {
    dists: &'a Distributions,
    nouns: WordIndex,
    adjectives: WordIndex,
    adverbs: WordIndex,
    auxillaries: WordIndex,
    verbs: WordIndex,
    prepositions: WordIndex,
}

impl<'a> SentenceGenerator<'a> {
    fn new(dists: &'a Distributions) -> Self {
        Self {
            dists,
            nouns: WordIndex::new(&dists.nouns),
            adjectives: WordIndex::new(&dists.adjectives),
            adverbs: WordIndex::new(&dists.adverbs),
            auxillaries: WordIndex::new(&dists.auxillaries),
            verbs: WordIndex::new(&dists.verbs),
            prepositions: WordIndex::new(&dists.prepositions),
        }
    }

    /// `gen_vp`: a verb phrase (`V`, `X V`, `V D` or `X V D`).
    fn gen_vp(&self, dest: &mut Vec<u8>, seed: &mut Seed) {
        match pick_form(&self.dists.vp, 3, seed) {
            0 => self.verbs.push(dest, seed),
            1 => {
                self.auxillaries.push(dest, seed);
                self.verbs.push(dest, seed);
            }
            2 => {
                self.verbs.push(dest, seed);
                self.adverbs.push(dest, seed);
            }
            _ => {
                self.auxillaries.push(dest, seed);
                self.verbs.push(dest, seed);
                self.adverbs.push(dest, seed);
            }
        }
    }

    /// `gen_np`: a noun phrase (`N`, `J N`, `J, J N` or `D J N`).
    fn gen_np(&self, dest: &mut Vec<u8>, seed: &mut Seed) {
        match pick_form(&self.dists.np, 3, seed) {
            0 => self.nouns.push(dest, seed),
            1 => {
                self.adjectives.push(dest, seed);
                self.nouns.push(dest, seed);
            }
            2 => {
                self.adjectives.push(dest, seed);
                // "adjective, adjective noun": the comma replaces the space.
                dest.pop();
                dest.extend_from_slice(b", ");
                self.adjectives.push(dest, seed);
                self.nouns.push(dest, seed);
            }
            _ => {
                self.adverbs.push(dest, seed);
                self.adjectives.push(dest, seed);
                self.nouns.push(dest, seed);
            }
        }
    }

    /// `gen_preposition`: a preposition, "the" and a noun phrase.
    fn gen_preposition(&self, dest: &mut Vec<u8>, seed: &mut Seed) {
        self.prepositions.push(dest, seed);
        dest.extend_from_slice(b"the ");
        self.gen_np(dest, seed);
    }

    /// `gen_terminator`: the punctuation ending a sentence, which abuts the previous
    /// word, and a space.
    fn gen_terminator(&self, dest: &mut Vec<u8>, seed: &mut Seed) {
        dest.pop();
        dest.extend_from_slice(self.dists.terminators.pick(seed));
        dest.push(b' ');
    }

    /// `gen_sentence`: a sentence of one of the five grammar forms, then a space.
    fn gen_sentence(&self, dest: &mut Vec<u8>, seed: &mut Seed) {
        match pick_form(&self.dists.grammar, 4, seed) {
            0 => {
                self.gen_np(dest, seed);
                self.gen_vp(dest, seed);
            }
            1 => {
                self.gen_np(dest, seed);
                self.gen_vp(dest, seed);
                self.gen_preposition(dest, seed);
            }
            2 => {
                self.gen_np(dest, seed);
                self.gen_vp(dest, seed);
                self.gen_np(dest, seed);
            }
            3 => {
                self.gen_np(dest, seed);
                self.gen_preposition(dest, seed);
                self.gen_vp(dest, seed);
                self.gen_np(dest, seed);
            }
            _ => {
                self.gen_np(dest, seed);
                self.gen_preposition(dest, seed);
                self.gen_vp(dest, seed);
                self.gen_preposition(dest, seed);
            }
        }
        self.gen_terminator(dest, seed);
    }
}

/// Coordinates into the shared pool. Row structs can be reused by each worker.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Comment {
    offset: usize,
    length: usize,
}

#[derive(Debug)]
pub(super) struct TextPool {
    chunks: Box<[OnceLock<Box<[u8]>>]>,
}

impl Default for TextPool {
    fn default() -> Self {
        Self {
            chunks: (0..CHECKPOINTS.len() - 1).map(|_| OnceLock::new()).collect(),
        }
    }
}

impl TextPool {
    pub(super) fn get(&self, comment: Comment) -> &[u8] {
        let chunk = comment.offset / CHUNK_SIZE;
        let start = comment.offset % CHUNK_SIZE;
        let bytes = self.chunks[chunk].get_or_init(|| generate_chunk(chunk));
        &bytes[start..start + comment.length]
    }
}

fn generate_chunk(chunk: usize) -> Box<[u8]> {
    static GENERATOR: LazyLock<SentenceGenerator<'static>> =
        LazyLock::new(|| SentenceGenerator::new(distributions()));
    let (offset, initial) = CHECKPOINTS[chunk];
    let mut seed = INITIAL_SEEDS[stream::TEXT_POOL_SD];
    seed.value = i64::from(initial);
    let skip = chunk * CHUNK_SIZE - offset as usize;
    let mut bytes = Vec::with_capacity(CHUNK_SIZE + OVERLAP + 512);
    while bytes.len() < skip + CHUNK_SIZE + OVERLAP {
        GENERATOR.gen_sentence(&mut bytes, &mut seed);
    }
    bytes.copy_within(skip..skip + CHUNK_SIZE + OVERLAP, 0);
    bytes.truncate(CHUNK_SIZE + OVERLAP);
    bytes.into_boxed_slice()
}

/// `dbg_text_source`: two independent draws, in the original order.
pub(super) fn text(avg: i32, seed: &mut Seed) -> Comment {
    let avg = f64::from(avg);
    let min = (avg * V_STR_LOW) as i64;
    let max = (avg * V_STR_HGH) as i64;
    debug_assert!(max <= OVERLAP as i64 + 1);
    Comment {
        offset: dss_random(0, TEXT_POOL_SIZE as i64 - max, seed) as usize,
        length: dss_random(min, max, seed) as usize,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_share_the_same_text_at_boundaries() {
        assert_eq!(TEXT_POOL_SIZE, 300 * 1024 * 1024);
        assert_eq!(
            INITIAL_SEEDS[stream::TEXT_POOL_SD].value,
            i64::from(CHECKPOINTS[0].1)
        );
        let pool = TextPool::default();
        for i in [1, 2, 512, 1199] {
            let across = pool.get(Comment {
                offset: i * CHUNK_SIZE - 1,
                length: 1 + OVERLAP,
            });
            let next = pool.get(Comment {
                offset: i * CHUNK_SIZE,
                length: OVERLAP,
            });
            assert_eq!(&across[1..], next);
        }
        assert_eq!(
            pool.chunks.iter().filter(|chunk| chunk.get().is_some()).count(),
            7
        );
    }
}
