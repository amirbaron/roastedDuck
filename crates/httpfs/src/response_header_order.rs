//! Input order used when the C++ transports construct response headers.

use roastedduck_common::{libcxx::ci_hash, platform_order::UnorderedOrder};

const STATUS: &str = "__RESPONSE_STATUS__";

pub(crate) fn input_order(headers: &[(String, Vec<u8>)], httplib: bool) -> Vec<usize> {
    if httplib {
        // DuckDB 2.0's httplib Headers iterates in insertion order, including
        // repeated fields. HTTPHeaders::Append keeps the first value per key.
        return (0..headers.len()).collect();
    }
    // Curl's HeaderCollector starts each response with this private status entry.
    // TransformResponseCurl reinserts its iteration order into a second map,
    // excluding the marker. Its bucket history still influences that order.
    let mut order = UnorderedOrder::default();
    order.insert(ci_hash(STATUS), STATUS, |a, b| a.eq_ignore_ascii_case(b));
    let mut selected = vec![None];
    for (index, (name, _)) in headers.iter().enumerate() {
        let (inserted, _) = order.insert(ci_hash(name), name.as_str(), |a, b| a.eq_ignore_ascii_case(b));
        if inserted {
            selected.push(Some(index));
        }
    }
    order
        .order()
        .into_iter()
        .filter_map(|index| selected[index])
        .collect()
}
