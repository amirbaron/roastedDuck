//! Single requests of other extensions, sent like the ones of this extension: with its settings,
//! the HTTP secrets, its retries and its log.
use std::borrow::Cow;

use roastedduck_common::Result;
use ureq::http::Method;

use crate::io_error;
use crate::parameters::{Header, Parameters};
use crate::request::{Request, Session};
use crate::retry::Budget;

/// What a server said to a request, whether it is content with it or not.
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Sends a request for the client whose query the thread works on. The inner error says why
/// no answer came.
pub fn exchange(
    method: &str,
    url: &str,
    headers: &[Header],
    body: &[u8],
) -> Result<std::result::Result<Answer, String>> {
    let method = Method::from_bytes(method.as_bytes()).map_err(io_error)?;
    let url = with_path(url);
    let parameters = Parameters::current(&url)?;
    // These two follow from the URL and the body.
    let mut headers: Vec<_> = headers
        .iter()
        .filter(|(name, _)| {
            !["host", "content-length"]
                .iter()
                .any(|own| name.eq_ignore_ascii_case(own))
        })
        .cloned()
        .collect();
    parameters.configure(&mut headers);
    let request = Request {
        method,
        url: &url,
        access: None,
        headers,
        body,
    };
    let mut budget = Budget::new(parameters.retry);
    let response = Session::current().send(&parameters, &request, &mut budget, None)?;
    if let Some(reason) = response.connection_failure() {
        return Ok(Err(reason));
    }
    let headers = response
        .headers
        .iter()
        .map(|(name, value)| {
            let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
            (name.as_str().to_owned(), value)
        })
        .collect();
    Ok(Ok(Answer {
        status: response.status,
        headers,
        body: response.body,
    }))
}

/// The URL with at least a slash behind the host.
fn with_path(url: &str) -> Cow<'_, str> {
    let host = url.find("://").map_or(0, |scheme| scheme + 3);
    match url[host..].find(['/', '?', '#']) {
        None => format!("{url}/").into(),
        Some(end) if !url[host + end..].starts_with('/') => {
            let (host, rest) = url.split_at(host + end);
            format!("{host}/{rest}").into()
        }
        Some(_) => url.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::with_path;

    #[test]
    fn a_url_gets_a_path() {
        assert_eq!(with_path("https://host"), "https://host/");
        assert_eq!(with_path("https://host?a=/b"), "https://host/?a=/b");
        assert_eq!(with_path("https://host/a?b"), "https://host/a?b");
    }
}
