//! Errors of the server and of its connection, in the texts libpq gives them.
use roastedduck_common::{Error, ErrorKind};

/// What a connection reports when the server ends it, as libpq does.
pub(crate) const CLOSED: &str = "server closed the connection unexpectedly\n\t\
     This probably means the server terminated abnormally\n\t\
     before or while processing the request.\n";

/// The fields of an `ErrorResponse` message that are shown.
#[derive(Clone, Debug, Default)]
pub(crate) struct ServerError {
    severity: String,
    message: String,
    detail: Option<String>,
    hint: Option<String>,
}

impl ServerError {
    pub(crate) fn parse(mut body: &[u8]) -> Self {
        let mut error = Self::default();
        while let Some((&field, rest)) = body.split_first() {
            if field == 0 {
                break;
            }
            let end = rest.iter().position(|byte| *byte == 0).unwrap_or(rest.len());
            let text = String::from_utf8_lossy(&rest[..end]).into_owned();
            match field {
                b'S' => error.severity = text,
                b'M' => error.message = text,
                b'D' => error.detail = Some(text),
                b'H' => error.hint = Some(text),
                _ => {}
            }
            body = rest.get(end + 1..).unwrap_or_default();
        }
        error
    }

    /// The message in the format of `PostgresUtils::GetErrorMessage`. The query is not part
    /// of it: it can hold the values of filters and parameters.
    pub(crate) fn text(&self) -> String {
        let severity = if self.severity.is_empty() {
            "ERROR"
        } else {
            &self.severity
        };
        let mut text = format!("{severity}:  {}\n", self.message);
        for (label, value) in [("DETAIL", &self.detail), ("HINT", &self.hint)] {
            if let Some(value) = value {
                text.push_str(label);
                text.push_str(":  ");
                text.push_str(value);
                text.push('\n');
            }
        }
        text
    }

    pub(crate) fn into_error(self) -> Error {
        Error::new(ErrorKind::Io, self.text())
    }
}

/// An error of the connection itself.
pub(crate) fn connection_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message.into())
}

/// The text of an error with which the server refuses a connection.
pub(crate) fn refusal_message(error: &tokio_postgres::error::DbError) -> String {
    ServerError {
        severity: error.severity().to_owned(),
        message: error.message().to_owned(),
        detail: error.detail().map(str::to_owned),
        hint: error.hint().map(str::to_owned),
    }
    .text()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_have_the_format_of_libpq() {
        let error = ServerError::parse(
            b"SERROR\0VERROR\0C42P01\0Mrelation \"x\" does not exist\0DmoRe\0Hhelp\0P15\0\0",
        );
        assert_eq!(
            error.text(),
            "ERROR:  relation \"x\" does not exist\nDETAIL:  moRe\nHINT:  help\n"
        );
        assert_eq!(ServerError::parse(b"Mx\0\0").text(), "ERROR:  x\n");
        assert_eq!(ServerError::parse(b"Mcut").text(), "ERROR:  cut\n");
    }
}
