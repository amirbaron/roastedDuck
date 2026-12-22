//! Signature Version 4 for requests to the services.

use std::time::SystemTime;

use aws_sigv4::http_request::{
    PayloadChecksumKind, PercentEncodingMode, SignableBody, SignableRequest, SigningSettings,
    UriPathNormalizationMode, sign as sign_request,
};
use aws_sigv4::sign::v4;

use super::{HttpRequest, Service};
use crate::Credentials;

/// Adds the headers that prove who sends a request.
pub(super) fn sign(
    request: &mut HttpRequest,
    credentials: &Credentials,
    service: &Service,
    region: &str,
    time: SystemTime,
) -> Result<(), String> {
    let identity = aws_credential_types::Credentials::new(
        credentials.access_key.clone(),
        credentials.secret_key.clone(),
        credentials.session_token.clone(),
        credentials.expires_at,
        "roastedDuck",
    )
    .into();
    let mut settings = SigningSettings::default();
    settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
    if service.is_s3() {
        // S3 signs a path as it is.
        settings.percent_encoding_mode = PercentEncodingMode::Single;
        settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
    }
    let parameters = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name(service.signing_name)
        .time(time)
        .settings(settings)
        .build()
        .map_err(|error| error.to_string())?
        .into();
    let headers = request
        .headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()));
    let signable = SignableRequest::new(
        request.method,
        &request.url,
        headers,
        SignableBody::Bytes(&request.body),
    )
    .map_err(|error| error.to_string())?;
    let (instructions, _) = sign_request(signable, &parameters)
        .map_err(|error| error.to_string())?
        .into_parts();
    for (name, value) in instructions.headers() {
        request.headers.push((name.to_owned(), value.to_owned()));
    }
    Ok(())
}
