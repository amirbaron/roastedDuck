//! What a service, or the way to it, says went wrong.

use super::{HttpResponse, Protocol, Service, error_codes, xml};

/// Why a call has no result.
#[derive(Debug)]
pub enum CallError {
    Failed(ApiError),
    /// The query was cancelled.
    Interrupted,
}

impl From<ApiError> for CallError {
    fn from(error: ApiError) -> Self {
        Self::Failed(error)
    }
}

/// A failed call, with the name and the message that the AWS SDK for C++ gives it.
#[derive(Debug)]
pub struct ApiError {
    /// Empty if the answer did not name the error.
    pub name: String,
    pub message: String,
    /// The HTTP status, or -1 without an answer.
    pub status: i32,
    pub(super) retryable: bool,
    headers: Vec<(String, String)>,
}

impl ApiError {
    /// An error on this side.
    pub(super) const fn local(message: String) -> Self {
        Self {
            name: String::new(),
            message,
            status: -1,
            retryable: false,
            headers: Vec::new(),
        }
    }

    /// No answer came. The request may go again.
    pub(super) const fn unanswered(message: String) -> Self {
        let mut error = Self::local(message);
        error.retryable = true;
        error
    }

    pub(super) fn named_locally(name: &str, message: String) -> Self {
        Self {
            name: name.to_owned(),
            ..Self::local(message)
        }
    }

    /// The service's address cannot be told from the settings.
    pub(super) fn endpoint(message: &str) -> Self {
        Self::named_locally("CoreErrors::ENDPOINT_RESOLUTION_FAILURE", message.to_owned())
    }

    pub(super) fn from_response(service: &Service, response: HttpResponse) -> Self {
        let mut error = if response.body.is_empty() {
            Self {
                retryable: is_retryable_status(response.status),
                ..Self::local("No response body.".to_owned())
            }
        } else {
            match service.protocol {
                Protocol::Xml => from_xml(service, &response),
                Protocol::Json => from_json(service, &response),
            }
        };
        error.status = i32::from(response.status);
        error.headers = response.headers;
        error
    }

    /// The error with a name and a message, as far as the SDK knows the name.
    fn named(service: &Service, name: &str, message: &str) -> Self {
        if name.is_empty() {
            return Self::local(message.to_owned());
        }
        // A name can come with a namespace before it, or with an address behind it.
        let code = name
            .split_once('#')
            .map(|(_, code)| code)
            .or_else(|| name.split_once(':').map(|(code, _)| code))
            .unwrap_or(name);
        let known = service
            .errors
            .iter()
            .chain(error_codes::COMMON)
            .find(|(known, _)| *known == code);
        match known {
            Some(&(_, retryable)) => Self {
                name: code.to_owned(),
                retryable,
                ..Self::local(message.to_owned())
            },
            None => Self {
                name: name.to_owned(),
                ..Self::local(format!(
                    "Unable to parse ExceptionName: {name} Message: {message}"
                ))
            },
        }
    }

    /// An error of which only the status is known.
    fn from_status(status: u16) -> Self {
        Self {
            retryable: is_retryable_status(status) || (500..600).contains(&status),
            ..Self::local(String::new())
        }
    }

    /// A header of the answer.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

fn from_xml(service: &Service, response: &HttpResponse) -> ApiError {
    let named = xml::parse(&response.body).ok().and_then(|document| {
        let error = if document.name == "Error" {
            &document
        } else {
            document
                .child("Error")
                .or_else(|| document.child("Errors")?.child("Error"))?
        };
        let code = error.optional_text("Code")?.trim();
        Some(ApiError::named(service, code, error.text("Message").trim()))
    });
    named.unwrap_or_else(|| ApiError::from_status(response.status))
}

fn from_json(service: &Service, response: &HttpResponse) -> ApiError {
    let Ok(document) = serde_json::from_slice::<serde_json::Value>(&response.body) else {
        return ApiError {
            retryable: is_retryable_status(response.status),
            ..ApiError::local("Failed to parse error payload: ".to_owned())
        };
    };
    let text = |key: &str| document.get(key).filter(|value| !value.is_null());
    let message = text("Message")
        .or_else(|| text("message"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let name = response
        .header("x-amzn-errortype")
        .or_else(|| text("__type").map(|name| name.as_str().unwrap_or_default()));
    match name {
        Some(name) => ApiError::named(service, name, message),
        None => ApiError {
            message: message.to_owned(),
            ..ApiError::from_status(response.status)
        },
    }
}

/// The statuses after which the SDK tries again if the answer says nothing else.
const fn is_retryable_status(status: u16) -> bool {
    matches!(
        status,
        408 | 419 | 429 | 440 | 500 | 502 | 503 | 504 | 509 | 598 | 599
    )
}

#[cfg(test)]
mod tests {
    use super::ApiError;
    use crate::api::{HttpResponse, Service, cloudformation, s3tables};

    fn error(service: &Service, status: u16, header: Option<&str>, body: &str) -> (String, String, bool) {
        let error = ApiError::from_response(
            service,
            HttpResponse {
                status,
                headers: header
                    .map(|name| ("x-amzn-ErrorType".to_owned(), name.to_owned()))
                    .into_iter()
                    .collect(),
                body: body.as_bytes().to_vec(),
            },
        );
        assert_eq!(error.status, i32::from(status));
        (error.name, error.message, error.retryable)
    }

    #[test]
    fn names_errors_like_the_sdk() {
        let xml = |code: &str| {
            format!(
                "<ErrorResponse><Error><Code>{code}</Code><Message> why </Message></Error></ErrorResponse>"
            )
        };
        let service = &cloudformation::SERVICE;
        let expected =
            |name: &str, message: &str, retryable| (name.to_owned(), message.to_owned(), retryable);
        assert_eq!(
            error(service, 400, None, &xml("ValidationError")),
            expected("ValidationError", "why", false)
        );
        assert_eq!(
            error(service, 400, None, &xml("Throttling")),
            expected("Throttling", "why", true)
        );
        assert_eq!(
            error(service, 403, None, &xml("ExpiredToken")),
            expected(
                "ExpiredToken",
                "Unable to parse ExceptionName: ExpiredToken Message: why",
                false
            )
        );
        assert_eq!(
            error(service, 500, None, ""),
            expected("", "No response body.", true)
        );
        assert_eq!(error(service, 501, None, "<x>"), expected("", "", true));
        assert_eq!(error(service, 404, None, "<x/>"), expected("", "", false));

        let service = &s3tables::SERVICE;
        assert_eq!(
            error(
                service,
                404,
                Some("NotFoundException:http://x"),
                "{\"message\":\"gone\"}"
            ),
            expected("NotFoundException", "gone", false)
        );
        assert_eq!(
            error(
                service,
                429,
                None,
                "{\"__type\":\"a.b#TooManyRequestsException\",\"Message\":\"slow\"}"
            ),
            expected("TooManyRequestsException", "slow", true)
        );
        assert_eq!(
            error(service, 503, None, "nope"),
            expected("", "Failed to parse error payload: ", true)
        );
        assert_eq!(
            error(service, 418, None, "{\"message\":\"m\"}"),
            expected("", "m", false)
        );
    }
}
