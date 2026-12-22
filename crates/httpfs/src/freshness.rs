//! How long the data of a response may be used again, from its caching headers (RFC 9111;
//! `ComputeCacheValidUntil` and `ApplyCachePolicy`).
use std::time::{Duration, SystemTime};

use roastedduck_function::external_file_cache::Freshness;
use ureq::http::HeaderMap;

/// When a request was sent and its response arrived.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Exchange {
    pub sent: SystemTime,
    pub received: SystemTime,
}

/// The limit a response sets; `None` when its headers say nothing. `varied` names the
/// headers a user added to the request: the cache does not know them, so a response that
/// depends on one of them is not used again.
pub(crate) fn of_response(
    headers: &HeaderMap,
    exchange: Exchange,
    varied: &[(String, String)],
) -> Option<Freshness> {
    let private = has_directive(headers, "no-store") || has_directive(headers, "private");
    if private || varies(headers, varied) {
        return Some(Freshness::Never);
    }
    lifetime(headers, exchange)
}

/// The limit of a response that may be kept.
fn lifetime(headers: &HeaderMap, exchange: Exchange) -> Option<Freshness> {
    if has_directive(headers, "no-cache") {
        return Some(Freshness::Never);
    }
    let date = date(headers, "date");
    let lifetime =
        match seconds_directive(headers, "s-maxage").or_else(|| seconds_directive(headers, "max-age")) {
            Some(seconds) => seconds,
            None if headers.contains_key("expires") => expires_after(headers, date, exchange),
            None => return None,
        };
    Some(
        lifetime
            .and_then(|lifetime| deadline(headers, exchange, date, lifetime))
            .map_or(Freshness::Never, Freshness::Until),
    )
}

/// The time between `Date` and `Expires`; `None` if a date is malformed.
fn expires_after(
    headers: &HeaderMap,
    date: Option<Option<SystemTime>>,
    exchange: Exchange,
) -> Option<Duration> {
    let expires = self::date(headers, "expires")??;
    let from = match date {
        Some(date) => date?,
        None => exchange.received,
    };
    let lifetime = expires.duration_since(from).unwrap_or_default();
    Some(Duration::from_secs(lifetime.as_secs()))
}

/// When data that is fresh for `lifetime` turns stale, in microseconds since the epoch,
/// given how old it was when it arrived; `None` if it was stale by then.
fn deadline(
    headers: &HeaderMap,
    exchange: Exchange,
    date: Option<Option<SystemTime>>,
    lifetime: Duration,
) -> Option<i64> {
    let age = headers
        .get("age")
        .and_then(|value| value.to_str().ok()?.trim().parse().ok())
        .unwrap_or(0);
    let delay = exchange
        .received
        .duration_since(exchange.sent)
        .unwrap_or_default();
    let apparent_age = date
        .flatten()
        .and_then(|date| exchange.received.duration_since(date).ok())
        .unwrap_or_default();
    let age = Duration::from_secs(age).saturating_add(delay).max(apparent_age);
    let left = lifetime.checked_sub(age).filter(|left| !left.is_zero())?;
    let received = exchange.received.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    i64::try_from(received.checked_add(left)?.as_micros()).ok()
}

/// The value of a date header: `Some(None)` if there is one that is no date.
fn date(headers: &HeaderMap, name: &str) -> Option<Option<SystemTime>> {
    let value = headers.get(name)?;
    Some(
        value
            .to_str()
            .ok()
            .and_then(|value| httpdate::parse_http_date(value).ok()),
    )
}

/// The directives of all `Cache-Control` headers. A comma inside a quoted value splits it
/// too, which at worst finds a directive that forbids reuse.
fn directives(headers: &HeaderMap) -> impl Iterator<Item = (&str, Option<&str>)> {
    headers
        .get_all("cache-control")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|directive| match directive.split_once('=') {
            Some((name, value)) => (name.trim(), Some(value.trim())),
            None => (directive.trim(), None),
        })
}

fn has_directive(headers: &HeaderMap, name: &str) -> bool {
    directives(headers).any(|(directive, _)| directive.eq_ignore_ascii_case(name))
}

/// The seconds a directive gives: `Some(None)` if it is there twice or gives no number.
fn seconds_directive(headers: &HeaderMap, name: &str) -> Option<Option<Duration>> {
    let mut values = directives(headers)
        .filter(|(directive, _)| directive.eq_ignore_ascii_case(name))
        .filter_map(|(_, value)| value);
    let value = values.next()?;
    let value = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value);
    let once = values.next().is_none();
    Some(value.parse().ok().filter(|_| once).map(Duration::from_secs))
}

fn varies(headers: &HeaderMap, request: &[(String, String)]) -> bool {
    headers
        .get_all("vary")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|field| field == "*" || request.iter().any(|(name, _)| field.eq_ignore_ascii_case(name)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Test assertions")]
mod tests {
    use super::*;

    const DATE: &str = "Sun, 06 Nov 1994 08:49:37 GMT";
    const DATE_MICROS: i64 = 784_111_777_000_000;

    /// The limit of a response with `headers` that arrived at [`DATE`], one second after
    /// its request.
    fn limit(headers: &[(&'static str, &str)]) -> Option<Freshness> {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.append(*name, value.parse().unwrap());
        }
        let received = httpdate::parse_http_date(DATE).unwrap();
        let exchange = Exchange {
            sent: received - Duration::from_secs(1),
            received,
        };
        of_response(&map, exchange, &[("X-Tenant".to_owned(), "a".to_owned())])
    }

    fn until(seconds: i64) -> Option<Freshness> {
        Some(Freshness::Until(DATE_MICROS + seconds * 1_000_000))
    }

    const NEVER: Option<Freshness> = Some(Freshness::Never);

    #[test]
    fn the_first_of_s_maxage_max_age_and_expires_counts() {
        let expires = ("expires", "Sun, 06 Nov 1994 09:49:37 GMT");
        assert_eq!(limit(&[]), None);
        assert_eq!(limit(&[("cache-control", "public")]), None);
        assert_eq!(limit(&[expires]), until(3599));
        assert_eq!(limit(&[expires, ("cache-control", "max-age=60")]), until(59));
        assert_eq!(
            limit(&[("cache-control", "max-age=60, S-MaxAge=\"10\"")]),
            until(9)
        );
        assert_eq!(
            limit(&[expires, ("date", "Sun, 06 Nov 1994 08:49:27 GMT")]),
            until(3600)
        );
    }

    #[test]
    fn the_age_of_the_response_counts() {
        let minute = ("cache-control", "max-age=60");
        assert_eq!(limit(&[minute, ("age", "20")]), until(39));
        assert_eq!(limit(&[minute, ("age", "old")]), until(59));
        assert_eq!(limit(&[minute, ("age", "59")]), NEVER);
        assert_eq!(limit(&[minute, ("age", "18446744073709551615")]), NEVER);
        assert_eq!(
            limit(&[minute, ("date", "Sun, 06 Nov 1994 08:49:07 GMT")]),
            until(30)
        );
        assert_eq!(limit(&[minute, ("date", "yesterday")]), until(59));
    }

    #[test]
    fn what_forbids_reuse_or_makes_no_sense_grants_none() {
        for value in [
            "no-cache",
            "no-store, max-age=60",
            "private, max-age=60",
            "max-age=60, max-age=60",
            "max-age=soon",
            "max-age=-1",
            "max-age=0",
            "max-age=18446744073709551615",
            "no-cache=\"set-cookie\"",
        ] {
            assert_eq!(limit(&[("cache-control", value)]), NEVER, "{value}");
        }
        assert_eq!(limit(&[("expires", "0")]), NEVER);
        assert_eq!(limit(&[("expires", DATE), ("date", "0")]), NEVER);
        assert_eq!(limit(&[("vary", "Accept, *")]), NEVER);
        assert_eq!(limit(&[("vary", "accept"), ("vary", "x-tenant")]), NEVER);
        assert_eq!(limit(&[("vary", "Accept-Encoding")]), None);
    }
}
