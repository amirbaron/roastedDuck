//! Why a request got no response, in the words of the HTTP client in use.
use std::io;

use crate::{openssl_tls, proxy};

pub(crate) fn failure_reason(error: &ureq::Error, url: &str, httplib: bool) -> String {
    let code = match error {
        ureq::Error::Io(error) => error.raw_os_error(),
        _ => None,
    };
    let reason = client_reason(error, url, httplib);
    match descriptors_exhausted(code) {
        Some(hint) => format!("Too many open files ({hint}; the HTTP client reported \"{reason}\")"),
        None => reason,
    }
}

/// What to do about a process or a system that has no file descriptors left, be it that `code`
/// says so or that no file can be opened now (`HTTPFSUtil::DescribeRequestError`).
#[cfg(unix)]
fn descriptors_exhausted(code: Option<i32>) -> Option<String> {
    let exhaustion = |code: &i32| matches!(*code, libc::EMFILE | libc::ENFILE);
    let probe = || std::fs::File::open("/dev/null").err()?.raw_os_error();
    let code = code.filter(exhaustion).or_else(|| probe().filter(exhaustion))?;
    if code == libc::ENFILE {
        return Some("the system-wide file table is full".into());
    }
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` can be written.
    let known = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } == 0;
    let limit = if known && limit.rlim_cur != libc::RLIM_INFINITY {
        format!(" of {}", limit.rlim_cur)
    } else {
        String::new()
    };
    Some(format!(
        "the process reached its file descriptor limit{limit}; raise it (ulimit -n) or lower http_client_pool_capacity"
    ))
}

#[cfg(not(unix))]
fn descriptors_exhausted(_: Option<i32>) -> Option<String> {
    None
}

fn client_reason(error: &ureq::Error, url: &str, httplib: bool) -> String {
    if let ureq::Error::Other(error) = error
        && let Some(certificate) = error.downcast_ref::<openssl_tls::CertificateError>()
    {
        let reason = if !httplib {
            "SSL peer certificate or SSH remote key was not OK"
        } else if certificate.hostname {
            "SSL server hostname verification failed"
        } else {
            "SSL server verification failed"
        };
        return reason.into();
    }
    if let ureq::Error::Other(error) = error {
        let reason = if error.is::<openssl_tls::CertificateFileError>() {
            Some(if httplib {
                "SSL certificate loading failed"
            } else {
                "Problem with the SSL CA cert (path? access rights?)"
            })
        } else if error.is::<openssl_tls::HandshakeFailure>() {
            Some(if httplib {
                "SSL connection failed"
            } else {
                "SSL connect error"
            })
        } else if error.is::<proxy::HostNameResolutionError>() {
            Some(if httplib {
                "Could not establish connection"
            } else {
                "Could not resolve hostname"
            })
        } else if error.is::<proxy::ProxyNameResolutionError>() {
            Some(if httplib {
                "Could not establish connection"
            } else {
                "Could not resolve proxy name"
            })
        } else {
            None
        };
        if let Some(reason) = reason {
            return reason.into();
        }
    }
    let connection_reason = if httplib {
        "Could not establish connection"
    } else {
        "Could not connect to server"
    };
    let uri_reason = if httplib {
        if url.starts_with("https://") {
            "SSL connection failed"
        } else {
            connection_reason
        }
    } else {
        "URL using bad/illegal format or missing URL"
    };
    let reason = match error {
        ureq::Error::Timeout(_) if !httplib => Some("Timeout was reached"),
        ureq::Error::Timeout(ureq::Timeout::Connect) => Some("Connection timed out"),
        ureq::Error::Timeout(ureq::Timeout::Resolve) | ureq::Error::ConnectionFailed => {
            Some(connection_reason)
        }
        ureq::Error::Timeout(
            ureq::Timeout::PerRead | ureq::Timeout::RecvResponse | ureq::Timeout::RecvBody,
        ) => Some("Failed to read connection"),
        ureq::Error::Timeout(
            ureq::Timeout::PerWrite | ureq::Timeout::SendRequest | ureq::Timeout::SendBody,
        ) => Some("Failed to write connection"),
        ureq::Error::HostNotFound if httplib => Some(connection_reason),
        ureq::Error::BadUri(_) => Some(uri_reason),
        ureq::Error::Io(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::AddrNotAvailable
                    | io::ErrorKind::NetworkUnreachable
                    | io::ErrorKind::HostUnreachable
            ) =>
        {
            Some(connection_reason)
        }
        #[cfg(unix)]
        ureq::Error::Io(error) if matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) => {
            Some(connection_reason)
        }
        ureq::Error::Http(error) if error.to_string().contains("uri") => Some(uri_reason),
        _ => None,
    };
    reason.map_or_else(|| error.to_string(), str::to_owned)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn exhausted_descriptors_are_named() {
        let error = |code| ureq::Error::Io(std::io::Error::from_raw_os_error(code));
        let text = super::failure_reason(&error(libc::EMFILE), "http://host", false);
        let start = "Too many open files (the process reached its file descriptor limit";
        assert!(text.starts_with(start), "{text}");
        let end = "raise it (ulimit -n) or lower http_client_pool_capacity; the HTTP client reported \"Could not connect to server\")";
        assert!(text.ends_with(end), "{text}");
        assert_eq!(
            super::failure_reason(&error(libc::ENFILE), "http://host", true),
            "Too many open files (the system-wide file table is full; the HTTP client reported \"Could not establish connection\")"
        );
        assert_eq!(
            super::failure_reason(&error(libc::ECONNREFUSED), "http://host", false),
            "Could not connect to server"
        );
    }
}
