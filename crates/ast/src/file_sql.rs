//! SQL for file and database statements used by statement verification
//! and by COPY query nodes inside a WITH clause.

use crate::keyword::{sql_identifier_bytes as ident, sql_string_bytes as string};
use crate::{
    AttachInfo, CopyInfo, DetachInfo, ExportStatement, OnCreateConflict, OnEntryNotFound,
    QualifiedNameToStringMode,
};
use roastedduck_common::{ByteString, byte_format as format};

fn options_sql(options: &[ByteString]) -> ByteString {
    if options.is_empty() {
        ByteString::new()
    } else {
        format!(" ({})", ByteString::join(options, ", "))
    }
}

impl CopyInfo {
    fn options_sql(&self) -> ByteString {
        let mut options = Vec::new();
        if !self.format.is_empty() && !self.is_format_auto_detected {
            options.push(format!("FORMAT {}", string(&self.format)));
        }
        for (name, expr) in self.parsed_options.iter() {
            let key = ident(name);
            options.push(match expr {
                Some(expr) => format!("{key} {expr}"),
                None => key,
            });
        }
        for (name, values) in self.options.iter() {
            let key = ident(name);
            options.push(match values.as_slice() {
                [] => key,
                [value] => format!("{key} {}", value.to_sql_string()),
                values => {
                    let parts: Vec<_> = values
                        .iter()
                        .map(roastedduck_types::Value::to_sql_string)
                        .collect();
                    format!("{key} ({})", ByteString::join(&parts, ", "))
                }
            });
        }
        options_sql(&options)
    }

    /// Render the COPY body, without a terminator for use as a query node.
    pub fn to_sql_bytes(&self) -> ByteString {
        let mut source = if let Some(query) = &self.select_statement {
            format!("({query})")
        } else {
            self.qualified_name
                .to_sql(QualifiedNameToStringMode::HideDefaultSchema)
        };
        if !self.select_list.is_empty() {
            let names: Vec<_> = self.select_list.iter().map(|name| ident(name)).collect();
            source.push_bytes(options_sql(&names));
        }
        let file = if let Some(expr) = &self.file_path_expression
            && self.file_path.is_empty()
        {
            format!("({expr})")
        } else {
            format!(" {}", string(&self.file_path))
        };
        // DuckDB prints two spaces before the path of a COPY TO.
        let direction = if self.is_from { "FROM" } else { "TO " };
        format!("COPY {source} {direction}{file}{}", self.options_sql())
    }
}

impl ExportStatement {
    pub fn to_sql_bytes(&self) -> ByteString {
        let mut text = ByteString::from("EXPORT DATABASE ");
        if !self.database.is_empty() {
            text.push_bytes(ident(&self.database));
            text.push_bytes(" TO ");
        }
        text.push_bytes(string(&self.info.file_path));
        text.push_bytes(self.info.options_sql());
        text
    }
}

impl AttachInfo {
    /// A file attachment. External resource references use their own grammar.
    pub fn file_sql(&self) -> Option<ByteString> {
        if self.external_resource.is_some() {
            return None;
        }
        let mut text = ByteString::from("ATTACH");
        match self.on_conflict {
            OnCreateConflict::IgnoreOnConflict => text.push_bytes(" IF NOT EXISTS"),
            OnCreateConflict::ReplaceOnConflict => text.push_bytes(" OR REPLACE"),
            _ => {}
        }
        text.push_bytes(" DATABASE ");
        text.push_bytes(
            self.parsed_path
                .as_ref()
                .map_or_else(|| string(&self.path), |expr| expr.to_sql_bytes()),
        );
        if !self.name.is_empty() {
            text.push_bytes(" AS ");
            text.push_bytes(ident(&self.name));
        }
        let mut options = Vec::new();
        for (key, expr) in self.parsed_options.iter() {
            options.push(format!("{} {expr}", ident(key)));
        }
        for (key, value) in self.options.iter() {
            options.push(format!("{} {}", ident(key), value.to_sql_string()));
        }
        text.push_bytes(options_sql(&options));
        Some(text)
    }
}

impl DetachInfo {
    pub fn to_sql_bytes(&self) -> ByteString {
        let guard = if self.if_not_found == OnEntryNotFound::ReturnNull {
            "IF EXISTS "
        } else {
            ""
        };
        format!("DETACH {guard}{}", ident(&self.name))
    }
}

fn resource_sql(resource: &crate::ExternalResourceOptions) -> ByteString {
    if !resource.reference_name.is_empty() {
        return format!("EXTERNAL RESOURCE {}", ident(resource.reference_name.as_bytes()));
    }
    let mut options = Vec::new();
    for (key, expr) in resource.parsed_params.iter() {
        options.push(format!("{} {expr}", ident(key)));
    }
    for (key, value) in resource.params.iter() {
        options.push(format!("{} {}", ident(key.as_bytes()), value.to_sql_string()));
    }
    format!(
        "NEW TEMPORARY EXTERNAL RESOURCE {}{}",
        string(resource.provider.as_bytes()),
        options_sql(&options)
    )
}

impl crate::ConnectStatement {
    pub fn to_sql_bytes(&self) -> ByteString {
        let info = &self.info;
        let target = if let Some(resource) = &info.external_resource {
            format!("TO {}", resource_sql(resource))
        } else if info.target_is_local {
            return "CONNECT LOCAL".into();
        } else if info.name.is_empty() {
            return "CONNECT".into();
        } else if info.name_is_string_literal {
            string(&info.name)
        } else {
            ident(&info.name)
        };
        let mut options = Vec::new();
        for (key, expr) in self.parsed_options.iter() {
            options.push(format!("{} {expr}", ident(key)));
        }
        for (key, value) in info.options.iter() {
            options.push(format!("{} {}", ident(key.as_bytes()), value.to_sql_string()));
        }
        format!("CONNECT {target}{}", options_sql(&options))
    }
}
