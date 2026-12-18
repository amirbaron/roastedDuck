//! The configurable -connect and -serve commands. Interpret optional targets
//! before opening a database, then expand the template selected by the init file.

use crate::shell::Shell;
use crate::state::{MetadataResult, ShellState};
use roastedduck_common::{ByteString, byte_format};

#[derive(Debug)]
pub struct ConnectionCommands {
    pub connect: ByteString,
    pub serve: ByteString,
    pub client: bool,
    kind: Option<ByteString>,
    serve_secret: Option<ByteString>,
    connect_secret: Option<ByteString>,
}

impl Default for ConnectionCommands {
    fn default() -> Self {
        Self {
            connect: "CONNECT '{type|quack}:'{connect_secret|}".into(),
            serve: "CALL quack_serve(create_secret_if_not_exists=true{serve_secret|})".into(),
            client: false,
            kind: None,
            serve_secret: None,
            connect_secret: None,
        }
    }
}

fn quote(input: &[u8]) -> ByteString {
    ByteString::from(input).replace_byte(b'\'', b"''")
}

pub fn parse_target(shell: &mut Shell, args: &[ByteString]) -> MetadataResult {
    let connect = args[0].as_bytes() == b"connect";
    shell.state.connection_commands.client |= connect;
    let Some(target) = args.get(1) else {
        return MetadataResult::Success;
    };
    let mut parts = target.splitn(2, |&byte| byte == b':');
    let kind = parts.next().unwrap_or_default();
    let secret = parts.next();
    if kind.is_empty() || secret.is_some_and(<[u8]>::is_empty) {
        shell.state.print_err(byte_format!(
            "{}: Error: invalid argument ({target}) for '-{}': expected TYPE[:SECRET]\n",
            shell.state.program_name,
            args[0]
        ));
        return MetadataResult::Fail;
    }
    if connect {
        shell.state.connection_commands.kind = Some(kind.into());
        shell.state.connection_commands.connect_secret =
            secret.map(|s| byte_format!(" (SECRET '{}')", quote(s)));
    } else {
        if !kind.eq_ignore_ascii_case(b"quack") {
            shell.state.print_err(byte_format!(
                "{}: Error: cannot serve a database of type '{kind}' - only 'quack' is supported by '-serve'\n",
                shell.state.program_name
            ));
            return MetadataResult::Fail;
        }
        shell.state.connection_commands.serve_secret =
            secret.map(|s| byte_format!(", secret='{}'", quote(s)));
    }
    MetadataResult::Success
}

fn expand(state: &ShellState, template: &ByteString) -> Option<ByteString> {
    let mut result = ByteString::new();
    let mut in_string = false;
    let mut remaining = template.as_bytes();
    let commands = &state.connection_commands;
    while let Some((&byte, rest)) = remaining.split_first() {
        if byte != b'{' {
            in_string ^= byte == b'\'';
            result.push(byte);
            remaining = rest;
            continue;
        }
        let Some(end) = rest.iter().position(|&b| b == b'}') else {
            result.push_bytes(remaining);
            break;
        };
        let mut parts = rest[..end].splitn(2, |&b| b == b'|');
        let name = parts.next().unwrap_or_default();
        let argument = match name {
            b"type" => commands.kind.as_ref(),
            b"connect_secret" => commands.connect_secret.as_ref(),
            b"serve_secret" => commands.serve_secret.as_ref(),
            _ => None,
        };
        if let Some(value) = argument {
            if in_string {
                result.push_bytes(&quote(value));
            } else {
                result.push_bytes(value);
            }
        } else if let Some(default) = parts.next() {
            result.push_bytes(default);
        } else {
            state.print_err(byte_format!(
                "Invalid Command Error: no value provided for parameter '{name}' in command \"{template}\"\n\
                 Provide a value using '-{name} VALUE', or specify a default value using '{{{name}|default}}'\n"
            ));
            return None;
        }
        remaining = &rest[end + 1..];
    }
    Some(result)
}

pub fn run(shell: &mut Shell, args: &[ByteString]) -> MetadataResult {
    let commands = &shell.state.connection_commands;
    let template = if args[0].as_bytes() == b"connect" {
        &commands.connect
    } else {
        &commands.serve
    };
    if let Some(command) = expand(&shell.state, template)
        && shell.run_initial_command(command, true) == 0
    {
        return MetadataResult::Success;
    }
    MetadataResult::Fail
}
