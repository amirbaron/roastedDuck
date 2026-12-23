//! String similarity: `levenshtein`/`editdist3` (DuckDB's `levenshtein.cpp`),
//! `damerau_levenshtein`, `hamming`/`mismatches`, `jaccard`, `jaro_similarity` and
//! `jaro_winkler_similarity` (the rapidfuzz-based `jaro_winkler.cpp`). Since 2.0.1 they compare
//! characters (code points), not the bytes of their UTF-8 encoding; ASCII strings take the byte path.

use std::collections::{HashMap, HashSet};

use roastedduck_common::{ContractedMulAdd, Error, Result};
use roastedduck_function::{FunctionClient, FunctionState, ScalarFunction, ScalarFunctionSet};
use roastedduck_types::{DataChunk, LogicalType, Vector};

use crate::scalar::executor::{Str, binary, str_at, ternary};
use crate::scalar::string::like::glob_character;

/// 2.0.1's `GetStringCharacters`: the code points of a UTF-8 string.
fn characters(input: &[u8]) -> Vec<i32> {
    let mut result = Vec::with_capacity(input.len());
    let mut pos = 0;
    while pos < input.len() {
        let (character, len) = glob_character(input, pos);
        result.push(character);
        pos += len;
    }
    result
}

/// DuckDB's `LevenshteinDistance` (two-row dynamic programming).
fn levenshtein_of<T: PartialEq>(client: &FunctionClient, text: &[T], target: &[T]) -> Result<usize> {
    if text.is_empty() {
        return Ok(target.len());
    }
    if target.is_empty() {
        return Ok(text.len());
    }
    let mut previous: Vec<usize> = (0..=target.len()).collect();
    let mut current = vec![0; target.len() + 1];
    for (i, t) in text.iter().enumerate() {
        client.interrupt_check()?;
        current[0] = i + 1;
        for (j, g) in target.iter().enumerate() {
            let deletion = previous[j + 1] + 1;
            let insertion = current[j] + 1;
            let substitution = previous[j] + usize::from(t != g);
            current[j + 1] = deletion.min(substitution.min(insertion));
        }
        std::mem::swap(&mut previous, &mut current);
    }
    Ok(previous[target.len()])
}

/// 2.0.1's `LevenshteinDistance` of two strings: between their characters.
fn levenshtein(client: &FunctionClient, text: &[u8], target: &[u8]) -> Result<usize> {
    if text.is_ascii() && target.is_ascii() {
        levenshtein_of(client, text, target)
    } else {
        levenshtein_of(client, &characters(text), &characters(target))
    }
}

/// DuckDB's `DamerauLevenshteinDistance` (unrestricted, with adjacent transpositions);
/// `key` numbers the characters below `alphabet` (the last-match table).
fn damerau_levenshtein_of<T: Copy + PartialEq>(
    client: &FunctionClient,
    source: &[T],
    target: &[T],
    key: impl Fn(T) -> usize,
    alphabet: usize,
) -> Result<usize> {
    if source.is_empty() || target.is_empty() {
        return Ok(source.len() + target.len());
    }
    // A transposition only reads the row preceding the most recent occurrence
    // of its target character. Retain those rows instead of allocating the
    // entire matrix before the first interrupt check.
    let infinity = source.len() + target.len() + 1;
    let width = target.len() + 2;
    let mut previous: Vec<_> = std::iter::once(infinity).chain(0..=target.len()).collect();
    let mut current = vec![infinity; width];
    let mut history: Vec<Option<(usize, Vec<usize>)>> = vec![None; alphabet];
    for (i, &character) in source.iter().enumerate() {
        client.interrupt_check()?;
        current[1] = i + 1;
        let mut last_target_match = 0;
        for (j, &other) in target.iter().enumerate() {
            let transposition = match &history[key(other)] {
                Some((row_index, row)) => {
                    row[last_target_match] + (i - row_index) + 1 + (j - last_target_match)
                }
                None => infinity,
            };
            let cost = if character == other {
                last_target_match = j + 1;
                0
            } else {
                1
            };
            current[j + 2] = (previous[j + 1] + cost)
                .min(current[j + 1] + 1)
                .min(previous[j + 2] + 1)
                .min(transposition);
        }
        let recycled = history[key(character)].replace((i + 1, previous));
        previous = current;
        current = recycled.map_or_else(|| vec![infinity; width], |(_, row)| row);
    }
    Ok(previous[target.len() + 1])
}

/// 2.0.1's `DamerauLevenshteinDistance` of two strings: between their characters.
fn damerau_levenshtein(client: &FunctionClient, source: &[u8], target: &[u8]) -> Result<usize> {
    if source.is_ascii() && target.is_ascii() {
        return damerau_levenshtein_of(client, source, target, usize::from, 256);
    }
    // number the characters densely for the last-match table
    let mut ids: HashMap<i32, usize> = HashMap::new();
    let mut dense = |input: &[u8]| -> Vec<usize> {
        characters(input)
            .into_iter()
            .map(|character| {
                let next = ids.len();
                *ids.entry(character).or_insert(next)
            })
            .collect()
    };
    let (source, target) = (dense(source), dense(target));
    let alphabet = ids.len();
    damerau_levenshtein_of(client, &source, &target, |id| id, alphabet)
}

/// DuckDB's `Mismatches`.
fn mismatches<T: PartialEq>(left: &[T], right: &[T]) -> Result<i64> {
    if left.len() != right.len() {
        return Err(Error::invalid_input(
            "Mismatch Function: Strings must be of equal length!",
        ));
    }
    if left.is_empty() {
        return Err(Error::invalid_input(
            "Mismatch Function: Strings must be of length > 0!",
        ));
    }
    Ok(left.iter().zip(right).filter(|(a, b)| a != b).count() as i64)
}

/// 2.0.1's `MismatchesScalarFunction`: positions whose characters differ.
fn hamming(left: &[u8], right: &[u8]) -> Result<i64> {
    if left.is_ascii() && right.is_ascii() {
        mismatches(left, right)
    } else {
        mismatches(&characters(left), &characters(right))
    }
}

/// 2.0.1's `JaccardSimilarity`: of the sets of characters.
fn jaccard(left: &[u8], right: &[u8]) -> Result<f64> {
    if left.is_empty() || right.is_empty() {
        return Err(Error::invalid_input("Jaccard Function: An argument too short!"));
    }
    let (intersection, union) = if left.is_ascii() && right.is_ascii() {
        let set = |input: &[u8]| {
            let mut bits = [false; 256];
            for &byte in input {
                bits[usize::from(byte)] = true;
            }
            bits
        };
        let (a, b) = (set(left), set(right));
        let intersection = a.iter().zip(&b).filter(|(x, y)| **x && **y).count();
        let union = a.iter().zip(&b).filter(|(x, y)| **x || **y).count();
        (intersection, union)
    } else {
        let a: HashSet<i32> = characters(left).into_iter().collect();
        let b: HashSet<i32> = characters(right).into_iter().collect();
        let intersection = a.iter().filter(|character| b.contains(character)).count();
        (intersection, a.len() + b.len() - intersection)
    };
    Ok(intersection as f64 / union as f64)
}

/// rapidfuzz's `jaro_similarity` with `P` = `pattern` and `T` = `text`.
fn jaro_of<T: Copy + PartialEq>(pattern: &[T], text: &[T], score_cutoff: f64) -> f64 {
    let (p_len, t_len) = (pattern.len(), text.len());
    if p_len == 0 || t_len == 0 {
        return 0.0;
    }
    let min_len = p_len.min(t_len) as f64;
    let upper_bound = (min_len / p_len as f64 + min_len / t_len as f64 + 1.0) / 3.0;
    if upper_bound < score_cutoff {
        return 0.0;
    }
    if p_len == 1 && t_len == 1 {
        return f64::from(u8::from(pattern[0] == text[0]));
    }
    let bound = p_len.max(t_len) / 2 - 1;
    let mut p_flag = vec![false; p_len];
    let mut t_flag = vec![false; t_len];
    let mut common = 0usize;
    for (j, t) in text.iter().enumerate() {
        let low = j.saturating_sub(bound);
        let high = (j + bound).min(p_len - 1);
        if low > high {
            continue;
        }
        for i in low..=high {
            if !p_flag[i] && pattern[i] == *t {
                p_flag[i] = true;
                t_flag[j] = true;
                common += 1;
                break;
            }
        }
    }
    if common == 0 {
        return 0.0;
    }
    let common_f = common as f64;
    let filter = (common_f / p_len as f64 + common_f / t_len as f64 + 1.0) / 3.0;
    if filter < score_cutoff {
        return 0.0;
    }
    let mut transpositions = 0usize;
    let mut k = 0;
    for (j, t) in text.iter().enumerate() {
        if t_flag[j] {
            while !p_flag[k] {
                k += 1;
            }
            if pattern[k] != *t {
                transpositions += 1;
            }
            k += 1;
        }
    }
    let transpositions = (transpositions / 2) as f64;
    let mut similarity = 0.0;
    similarity += common_f / p_len as f64;
    similarity += common_f / t_len as f64;
    similarity += (common_f - transpositions) / common_f;
    let similarity = similarity / 3.0;
    if similarity >= score_cutoff {
        similarity
    } else {
        0.0
    }
}

/// rapidfuzz's `jaro_winkler_similarity` with prefix weight 0.1.
fn jaro_winkler_of<T: Copy + PartialEq>(pattern: &[T], text: &[T], score_cutoff: f64) -> f64 {
    const PREFIX_WEIGHT: f64 = 0.1;
    let max_prefix = pattern.len().min(text.len()).min(4);
    let prefix = pattern
        .iter()
        .zip(text)
        .take(max_prefix)
        .take_while(|(a, b)| a == b)
        .count() as f64;
    let mut jaro_cutoff = score_cutoff;
    if jaro_cutoff > 0.7 {
        let prefix_similarity = prefix * PREFIX_WEIGHT;
        jaro_cutoff = if prefix_similarity >= 1.0 {
            0.7
        } else {
            0.7f64.max((prefix_similarity - jaro_cutoff) / (prefix_similarity - 1.0))
        };
    }
    let mut similarity = jaro_of(pattern, text, jaro_cutoff);
    if similarity > 0.7 {
        // Clang contracts `Sim += prefix * weight * (1.0 - Sim)` into an FMA.
        similarity = (prefix * PREFIX_WEIGHT).contracted_mul_add(1.0 - similarity, similarity);
    }
    if similarity >= score_cutoff {
        similarity
    } else {
        0.0
    }
}

/// 2.0.1's `JaroScalarFunction`: between characters unless both strings are ASCII.
fn jaro(pattern: &[u8], text: &[u8], score_cutoff: f64) -> f64 {
    if pattern.is_ascii() && text.is_ascii() {
        jaro_of(pattern, text, score_cutoff)
    } else {
        jaro_of(&characters(pattern), &characters(text), score_cutoff)
    }
}

/// 2.0.1's `JaroWinklerScalarFunction`: between characters unless both strings are ASCII.
fn jaro_winkler(pattern: &[u8], text: &[u8], score_cutoff: f64) -> f64 {
    if pattern.is_ascii() && text.is_ascii() {
        jaro_winkler_of(pattern, text, score_cutoff)
    } else {
        jaro_winkler_of(&characters(pattern), &characters(text), score_cutoff)
    }
}

type Similarity = fn(&[u8], &[u8], f64) -> f64;

/// DuckDB's `TemplatedJaroWinklerFunction`: when exactly one string argument is constant
/// (and, since 2.0.1, ASCII) it is the pattern (`CachedJaroSimilarity`), otherwise the first
/// argument is.
fn jaro_kernel(similarity: Similarity) -> impl Fn(&DataChunk, &mut FunctionState, &mut Vector) -> Result<()> {
    move |args, _, result| {
        let first_constant = args.column(0).is_constant();
        let second_constant = args.column(1).is_constant();
        // 2.0.1 caches only a constant made of ASCII characters
        let swap =
            second_constant && !first_constant && str_at(args.column(1), 0).is_none_or(<[u8]>::is_ascii);
        let compute = move |left: &[u8], right: &[u8], cutoff: f64| {
            if swap {
                similarity(right, left, cutoff)
            } else {
                similarity(left, right, cutoff)
            }
        };
        if args.column_count() == 2 {
            binary::<Str, Str, f64>(args, result, |left, right, out| {
                *out = compute(left, right, 0.0);
                Ok(true)
            })
        } else {
            ternary::<Str, Str, f64, f64>(args, result, |left, right, cutoff, out| {
                *out = compute(left, right, cutoff);
                Ok(true)
            })
        }
    }
}

fn jaro_set(name: &str, similarity: Similarity) -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new(name);
    for arguments in [
        vec![LogicalType::VARCHAR, LogicalType::VARCHAR],
        vec![LogicalType::VARCHAR, LogicalType::VARCHAR, LogicalType::DOUBLE],
    ] {
        set.add(ScalarFunction::new(
            name,
            arguments,
            LogicalType::DOUBLE,
            jaro_kernel(similarity),
        ));
    }
    set
}

fn distance_set(name: &str, op: fn(&FunctionClient, &[u8], &[u8]) -> Result<i64>) -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new(name);
    set.add(
        ScalarFunction::new(
            name,
            vec![LogicalType::VARCHAR, LogicalType::VARCHAR],
            LogicalType::BIGINT,
            move |args, state, result| {
                let client = crate::scalar::system::client(state)?;
                binary::<Str, Str, i64>(args, result, |left, right, out| {
                    *out = op(&client, left, right)?;
                    Ok(true)
                })
            },
        )
        .with_bind(crate::scalar::system::bind_client),
    );
    set
}

/// Every similarity function set with its aliases.
pub fn similarity_functions() -> Vec<(ScalarFunctionSet, &'static [&'static str])> {
    let mut jaccard_set = ScalarFunctionSet::new("jaccard");
    jaccard_set.add(ScalarFunction::new(
        "jaccard",
        vec![LogicalType::VARCHAR, LogicalType::VARCHAR],
        LogicalType::DOUBLE,
        |args, _, result| {
            binary::<Str, Str, f64>(args, result, |left, right, out| {
                *out = jaccard(left, right)?;
                Ok(true)
            })
        },
    ));
    vec![
        (
            distance_set(
                "levenshtein",
                |client, a, b| Ok(levenshtein(client, a, b)? as i64),
            ),
            &["editdist3"],
        ),
        (
            distance_set("damerau_levenshtein", |client, a, b| {
                Ok(damerau_levenshtein(client, a, b)? as i64)
            }),
            &[],
        ),
        (
            distance_set("hamming", |_, a, b| hamming(a, b)).fallible(),
            &["mismatches"],
        ),
        (jaccard_set.fallible(), &[]),
        (jaro_set("jaro_similarity", jaro), &[]),
        (jaro_set("jaro_winkler_similarity", jaro_winkler), &[]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distance_kernels_observe_deadlines() {
        let client = FunctionClient::default();
        client.set_query_deadline(Some(std::time::Instant::now()));
        for f in [levenshtein, damerau_levenshtein] {
            for text in ["abc", "café"] {
                let error = f(&client, text.as_bytes(), b"cab").unwrap_err();
                assert_eq!(error.raw_message(), "Query exceeded maximum execution time");
            }
        }
    }

    #[test]
    fn distances() {
        let client = FunctionClient::default();
        assert_eq!(levenshtein(&client, b"kitten", b"sitting").unwrap(), 3);
        assert_eq!(damerau_levenshtein(&client, b"ca", b"abc").unwrap(), 2);
        assert_eq!(damerau_levenshtein(&client, b"abcd", b"acbd").unwrap(), 1);
        assert!((jaro(b"MARTHA", b"MARHTA", 0.0) - 0.944_444_444_444_444_4).abs() < 1e-12);
        assert!((jaro_winkler(b"MARTHA", b"MARHTA", 0.0) - 0.961_111_111_111_111_1).abs() < 1e-12);
    }
}
