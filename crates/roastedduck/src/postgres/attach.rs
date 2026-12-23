//! The options of `ATTACH ... (TYPE postgres)` (`postgres_storage.cpp`).
use roastedduck_common::{Error, Result, byte_format};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

/// Whether an attached database is read with the text protocol (`PostgresTextProtocolMode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TextMode {
    /// As the settings and the server want it.
    #[default]
    Auto,
    Text,
    Binary,
}

#[derive(Debug)]
pub(crate) struct AttachConfig {
    pub isolation: &'static str,
    /// The schemas that the attached database has, or all.
    pub schemas: Vec<String>,
    pub secret: String,
    pub secret_table: String,
    pub explicit_secret_table: bool,
    pub text_mode: TextMode,
    /// What the shell's prompt shows, if not the address of the server.
    pub connect_display: String,
}

impl AttachConfig {
    pub fn parse(info: &roastedduck_ast::AttachInfo) -> Result<Self> {
        let mut config = Self {
            isolation: "REPEATABLE READ",
            schemas: Vec::new(),
            secret: String::new(),
            secret_table: "duckdb_secrets".into(),
            explicit_secret_table: false,
            text_mode: TextMode::Auto,
            connect_display: String::new(),
        };
        for (name, value) in info.options.iter() {
            match name.to_ascii_lowercase().as_bytes() {
                b"type" | b"readonly" | b"read_only" | b"readwrite" | b"read_write" | b"hidden"
                | b"default_table" => {}
                b"secret" => config.secret = value.to_varchar()?,
                b"schema" => config.schemas = schemas(value)?,
                b"isolation_level" => config.isolation = isolation_level(value)?,
                b"use_text_protocol" => config.text_mode = text_mode(value)?,
                b"secret_storage_table" => {
                    config.secret_table = value.to_varchar()?;
                    config.explicit_secret_table = true;
                }
                b"connect_display" => config.connect_display = connect_display(value)?,
                _ => {
                    return Err(Error::binder(byte_format!(
                        "Unrecognized option for Postgres attach: {name}"
                    )));
                }
            }
        }
        Ok(config)
    }
}

fn schemas(value: &Value) -> Result<Vec<String>> {
    if value.is_null() {
        return Err(Error::binder("Value for \"SCHEMA\" option must not be null"));
    }
    let ty = value.logical_type();
    match ty.id() {
        LogicalTypeId::Varchar => {
            let name = value.to_varchar()?;
            if name.is_empty() {
                return Err(Error::binder("Value \"SCHEMA\" option must be not empty"));
            }
            Ok(vec![name])
        }
        LogicalTypeId::List if ty.child_type() == Some(&LogicalType::VARCHAR) => value
            .children()
            .unwrap_or_default()
            .iter()
            .map(|name| {
                if name.is_null() {
                    return Err(Error::binder("Values for \"SCHEMA\" option must not be null"));
                }
                let name = name.to_varchar()?;
                if name.is_empty() {
                    return Err(Error::binder("Values \"SCHEMA\" option must be not empty"));
                }
                Ok(name)
            })
            .collect(),
        id => {
            let option = if id == LogicalTypeId::List {
                "\"SCHEMA\""
            } else {
                "`SCHEMA`"
            };
            Err(Error::binder(format!(
                "Value for {option} option must be either \"VARCHAR\" or \"VARCHAR[]\", was: \"{ty}\""
            )))
        }
    }
}

fn isolation_level(value: &Value) -> Result<&'static str> {
    let value = value.to_varchar()?;
    ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"]
        .into_iter()
        .find(|level| level.eq_ignore_ascii_case(&value))
        .ok_or_else(|| {
            Error::binder(format!(
                "Invalid value \"{value}\" for isolation_level, expected READ COMMITTED, REPEATABLE READ or SERIALIZABLE"
            ))
        })
}

fn text_mode(value: &Value) -> Result<TextMode> {
    if value.is_null() {
        return Err(Error::binder(
            "Value for \"USE_TEXT_PROTOCOL\" option must not be null",
        ));
    }
    // A BOOLEAN is written as one of these words too.
    let text = value.to_varchar()?;
    match text.to_ascii_lowercase().as_str() {
        "auto" => Ok(TextMode::Auto),
        "true" => Ok(TextMode::Text),
        "false" => Ok(TextMode::Binary),
        _ => Err(Error::binder(format!(
            "Invalid value \"{text}\" for use_text_protocol, expected TRUE, FALSE or AUTO"
        ))),
    }
}

/// The prompt shows this text as it is, so nothing in it may take over the terminal.
fn connect_display(value: &Value) -> Result<String> {
    const MAX_WIDTH: usize = 1024;
    if value.is_null() {
        return Err(Error::binder(
            "Value for \"CONNECT_DISPLAY\" option must not be null",
        ));
    }
    let display = String::from_utf8(value.to_varchar_bytes()?.as_bytes().to_vec())
        .map_err(|_| Error::binder("Value for \"CONNECT_DISPLAY\" option must be valid UTF-8"))?;
    if display.chars().any(char::is_control) {
        return Err(Error::binder(
            "Value for \"CONNECT_DISPLAY\" option must not contain control characters - the value is rendered directly into the shell prompt",
        ));
    }
    let width = roastedduck_common::tree_renderer::text::render_length(display.as_bytes());
    if width > MAX_WIDTH {
        return Err(Error::binder(format!(
            "Value for \"CONNECT_DISPLAY\" option must be at most {MAX_WIDTH} columns wide, was {width}"
        )));
    }
    Ok(display)
}
