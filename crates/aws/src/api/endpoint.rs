//! Where the services are.

use super::{ApiError, Service, escape_segment};

/// The domain of the partition a region is in.
fn dns_suffix(region: &str) -> &'static str {
    const SUFFIXES: [(&str, &str); 6] = [
        ("cn-", "amazonaws.com.cn"),
        ("us-iso-", "c2s.ic.gov"),
        ("us-isob-", "sc2s.sgov.gov"),
        ("eu-isoe-", "cloud.adc-e.uk"),
        ("us-isof-", "csp.hci.ic.gov"),
        ("eusc-", "amazonaws.eu"),
    ];
    SUFFIXES
        .iter()
        .find(|(prefix, _)| region.starts_with(prefix))
        .map_or("amazonaws.com", |(_, suffix)| suffix)
}

/// The endpoint of a service in a region, without a slash at the end.
pub(super) fn regional(service: &Service, region: &str) -> Result<String, ApiError> {
    if !is_host_label(region) {
        return Err(ApiError::endpoint(if service.is_s3() {
            "A region must be set when sending requests to S3."
        } else {
            "Invalid Configuration: Missing Region"
        }));
    }
    let suffix = dns_suffix(region);
    Ok(format!("https://{}.{region}.{suffix}", service.host_label))
}

/// The host and the port of an endpoint.
pub(super) fn authority(endpoint: &str) -> &str {
    let rest = endpoint.split_once("://").map_or(endpoint, |(_, rest)| rest);
    rest.split('/').next().unwrap_or_default()
}

fn is_host_label(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && !label.starts_with('-')
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// The endpoint and the path of a bucket. The bucket's name is a part of the host where that is
/// possible, and the first part of the path otherwise.
pub(super) fn of_bucket(endpoint: &str, bucket: &str) -> Result<(String, String), ApiError> {
    if bucket.starts_with("arn:") || bucket.ends_with("--x-s3") || bucket.ends_with("--op-s3") {
        return Err(ApiError::endpoint(&format!(
            "'{bucket}' is not the name of a general purpose bucket"
        )));
    }
    let authority = authority(endpoint);
    let (scheme, path) = (
        endpoint.split_once("://").map_or("https", |(scheme, _)| scheme),
        endpoint
            .split_once("://")
            .map_or("", |(_, rest)| &rest[authority.len()..]),
    );
    let host = authority.rsplit_once(':').map_or(authority, |(host, _)| host);
    // A certificate for the endpoint does not cover a name with dots.
    let labels_fit = is_virtual_hostable(bucket) && (scheme == "http" || !bucket.contains('.'));
    if labels_fit && !is_address(host) {
        return Ok((format!("{scheme}://{bucket}.{authority}{path}"), "/".to_owned()));
    }
    Ok((endpoint.to_owned(), format!("/{}", escape_segment(bucket))))
}

fn is_virtual_hostable(bucket: &str) -> bool {
    (3..=63).contains(&bucket.len())
        && !is_address(bucket)
        && bucket.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
}

fn is_address(host: &str) -> bool {
    host.starts_with('[') || host.parse::<std::net::Ipv4Addr>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::{of_bucket, regional};
    use crate::api::{cloudformation, s3};

    #[test]
    fn finds_the_hosts_of_the_partitions() {
        // As DuckDB's extension chooses them.
        for (region, host) in [
            ("us-east-1", "s3.us-east-1.amazonaws.com"),
            ("us-gov-west-1", "s3.us-gov-west-1.amazonaws.com"),
            ("cn-north-1", "s3.cn-north-1.amazonaws.com.cn"),
            ("us-iso-east-1", "s3.us-iso-east-1.c2s.ic.gov"),
            ("us-isob-east-1", "s3.us-isob-east-1.sc2s.sgov.gov"),
            ("eu-isoe-west-1", "s3.eu-isoe-west-1.cloud.adc-e.uk"),
            ("us-isof-south-1", "s3.us-isof-south-1.csp.hci.ic.gov"),
            ("eusc-de-east-1", "s3.eusc-de-east-1.amazonaws.eu"),
        ] {
            assert_eq!(regional(&s3::SERVICE, region).unwrap(), format!("https://{host}"));
        }
        let error = regional(&cloudformation::SERVICE, "bad region").unwrap_err();
        assert_eq!(error.message, "Invalid Configuration: Missing Region");
    }

    #[test]
    fn puts_the_bucket_into_the_host_or_the_path() {
        let split = |endpoint: &str, bucket: &str| of_bucket(endpoint, bucket).unwrap();
        let aws = "https://s3.eu-west-1.amazonaws.com";
        assert_eq!(
            split(aws, "buck"),
            ("https://buck.s3.eu-west-1.amazonaws.com".into(), "/".into())
        );
        for bucket in ["b.c", "B_c", "ab", "a..b", "-abc", "1.2.3.4"] {
            assert_eq!(split(aws, bucket), (aws.into(), format!("/{bucket}")));
        }
        assert_eq!(split(aws, "a/b"), (aws.into(), "/a%2Fb".into()));
        assert_eq!(
            split("http://localhost:9000/base", "b.c"),
            ("http://b.c.localhost:9000/base".into(), "/".into())
        );
        assert_eq!(
            split("http://127.0.0.1:9000", "buck"),
            ("http://127.0.0.1:9000".into(), "/buck".into())
        );
        assert!(of_bucket(aws, "x--use1-az4--x-s3").is_err());
    }
}
