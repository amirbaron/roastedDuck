//! The options of `CREATE INDEX ... USING HNSW` (`HNSWIndex::CreatePlan`).

use roastedduck_common::{Error, Result, byte_format};
use roastedduck_hnsw::{Config, Metric};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use crate::index::SecondaryIndexSpec;

fn integer_option(value: &Value, name: &str, minimum: i32) -> Result<usize> {
    if value.logical_type() != &LogicalType::INTEGER {
        return Err(Error::binder(format!("HNSW index '{name}' must be an integer")));
    }
    let value = value
        .as_i32()
        .ok_or_else(|| Error::internal("Calling GetValueInternal on a value that is NULL"))?;
    if value < minimum {
        return Err(Error::binder(format!(
            "HNSW index '{name}' must be at least {minimum}"
        )));
    }
    Ok(value as usize)
}

pub(super) fn parse_config(spec: &SecondaryIndexSpec) -> Result<Config> {
    let mut metric = Metric::L2Squared;
    let mut m = None;
    let mut m0 = None;
    let mut construction = None;
    let mut search = None;
    // Upstream validates options before the number/type of key expressions.
    for (name, value) in spec.options.iter() {
        if name.eq_ignore_ascii_case("metric") {
            if value.logical_type() != &LogicalType::VARCHAR {
                return Err(Error::binder("HNSW index 'metric' must be a string"));
            }
            // GetValue<string>() uses Value::ToString, including typed NULL.
            let value = value.to_varchar_bytes()?;
            metric = if value.eq_ignore_ascii_case("l2sq") {
                Metric::L2Squared
            } else if value.eq_ignore_ascii_case("cosine") {
                Metric::Cosine
            } else if value.eq_ignore_ascii_case("ip") {
                Metric::InnerProduct
            } else {
                return Err(Error::binder(
                    "HNSW index 'metric' must be one of: 'ip', 'cosine', 'l2sq'",
                ));
            };
        } else if name.eq_ignore_ascii_case("ef_construction") {
            construction = Some(integer_option(value, "ef_construction", 1)?);
        } else if name.eq_ignore_ascii_case("ef_search") {
            search = Some(integer_option(value, "ef_search", 1)?);
        } else if name.eq_ignore_ascii_case("M") {
            m = Some(integer_option(value, "M", 2)?);
        } else if name.eq_ignore_ascii_case("M0") {
            m0 = Some(integer_option(value, "M0", 2)?);
        } else {
            return Err(Error::binder(byte_format!(
                "Unknown option for HNSW index: '{name}'"
            )));
        }
    }
    if spec.key_types.len() != 1 {
        return Err(Error::binder(
            "HNSW indexes can only be created over a single column of keys.",
        ));
    }
    let Some((child, dimensions)) = spec.key_types[0].array_child() else {
        return Err(Error::binder("HNSW index keys must be of type FLOAT[N]"));
    };
    if child.id() != LogicalTypeId::Float {
        return Err(Error::binder("HNSW index key type must be one of: 'FLOAT[N]'"));
    }
    let mut config = Config::new(dimensions as usize, metric);
    if let Some(m) = m {
        config.m = m;
        config.m0 = m
            .checked_mul(2)
            .ok_or_else(|| Error::invalid_input("HNSW configuration exceeds addressable allocation size"))?;
    }
    if let Some(m0) = m0 {
        config.m0 = m0;
    }
    if let Some(ef) = construction {
        config.ef_construction = ef;
    }
    if let Some(ef) = search {
        config.ef_search = ef;
    }
    Ok(config)
}
