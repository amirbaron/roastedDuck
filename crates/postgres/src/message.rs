//! The messages a client sends (the frontend half of PostgreSQL's protocol 3).

/// An extended-query parameter: its type as the server described it (0 lets the server
/// infer it) and its bytes in the text or binary format.
#[derive(Clone, Debug)]
pub struct Parameter {
    pub oid: u32,
    pub bytes: Option<Vec<u8>>,
    pub text: bool,
}

/// The encoding in which a statement returns its rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Text,
    Binary,
}

impl Format {
    fn code(self) -> i16 {
        match self {
            Self::Text => 0,
            Self::Binary => 1,
        }
    }
}

/// Appends one message; its length is filled in when the body is complete.
fn message(output: &mut Vec<u8>, tag: u8, body: impl FnOnce(&mut Vec<u8>)) {
    output.push(tag);
    let start = output.len();
    output.extend_from_slice(&[0; 4]);
    body(output);
    let length = (output.len() - start) as u32;
    output[start..start + 4].copy_from_slice(&length.to_be_bytes());
}

/// A C string: it ends at the first NUL byte, like the ones libpq is given.
fn string(output: &mut Vec<u8>, text: &str) {
    let bytes = text.as_bytes();
    let end = bytes.iter().position(|byte| *byte == 0).unwrap_or(bytes.len());
    output.extend_from_slice(&bytes[..end]);
    output.push(0);
}

pub(crate) fn query(output: &mut Vec<u8>, sql: &str) {
    message(output, b'Q', |body| string(body, sql));
}

pub(crate) fn parse(output: &mut Vec<u8>, name: &str, sql: &str, parameters: &[Parameter]) {
    message(output, b'P', |body| {
        string(body, name);
        string(body, sql);
        body.extend_from_slice(&(parameters.len() as i16).to_be_bytes());
        for parameter in parameters {
            body.extend_from_slice(&parameter.oid.to_be_bytes());
        }
    });
}

/// Binds a statement to the unnamed portal.
pub(crate) fn bind(output: &mut Vec<u8>, statement: &str, parameters: &[Parameter], format: Format) {
    message(output, b'B', |body| {
        string(body, "");
        string(body, statement);
        let count = (parameters.len() as i16).to_be_bytes();
        body.extend_from_slice(&count);
        for parameter in parameters {
            body.extend_from_slice(&i16::from(!parameter.text).to_be_bytes());
        }
        body.extend_from_slice(&count);
        for parameter in parameters {
            match &parameter.bytes {
                Some(bytes) => {
                    body.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                    body.extend_from_slice(bytes);
                }
                None => body.extend_from_slice(&(-1i32).to_be_bytes()),
            }
        }
        body.extend_from_slice(&1i16.to_be_bytes());
        body.extend_from_slice(&format.code().to_be_bytes());
    });
}

/// Describes a statement (`S`) or a portal (`P`).
pub(crate) fn describe(output: &mut Vec<u8>, kind: u8, name: &str) {
    message(output, b'D', |body| {
        body.push(kind);
        string(body, name);
    });
}

/// Runs the unnamed portal to its end.
pub(crate) fn execute(output: &mut Vec<u8>) {
    message(output, b'E', |body| {
        string(body, "");
        body.extend_from_slice(&0i32.to_be_bytes());
    });
}

pub(crate) fn close_statement(output: &mut Vec<u8>, name: &str) {
    message(output, b'C', |body| {
        body.push(b'S');
        string(body, name);
    });
}

pub(crate) fn sync(output: &mut Vec<u8>) {
    message(output, b'S', |_| {});
}

pub(crate) fn copy_data(output: &mut Vec<u8>, bytes: &[u8]) {
    message(output, b'd', |body| body.extend_from_slice(bytes));
}

pub(crate) fn copy_done(output: &mut Vec<u8>) {
    message(output, b'c', |_| {});
}

pub(crate) fn copy_fail(output: &mut Vec<u8>, reason: &str) {
    message(output, b'f', |body| string(body, reason));
}

pub(crate) fn terminate(output: &mut Vec<u8>) {
    message(output, b'X', |_| {});
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_carry_their_length() {
        let mut output = Vec::new();
        query(&mut output, "SELECT 1\0; DROP TABLE t");
        assert_eq!(output, b"Q\0\0\0\x0dSELECT 1\0");
        output.clear();
        sync(&mut output);
        assert_eq!(output, b"S\0\0\0\x04");
    }

    #[test]
    fn parameters_are_bound_in_their_own_format() {
        let mut output = Vec::new();
        let parameters = [
            Parameter {
                oid: 25,
                bytes: Some(b"ab".to_vec()),
                text: true,
            },
            Parameter {
                oid: 0,
                bytes: None,
                text: false,
            },
        ];
        bind(&mut output, "s", &parameters, Format::Binary);
        assert_eq!(
            output,
            b"B\0\0\0\x1d\0s\0\0\x02\0\0\0\x01\0\x02\0\0\0\x02ab\xff\xff\xff\xff\0\x01\0\x01"
        );
    }
}
