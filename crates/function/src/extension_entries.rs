//! The entries of DuckDB's `duckdb/main/extension_entries.hpp`: which extension provides a
//! function, setting, type, copy function or collation that is not in the catalog.

mod tables;

pub use tables::*;

/// The catalog type of an extension function (the `CatalogType` of `ExtensionFunctionEntry`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionFunctionType {
    Scalar,
    Aggregate,
    Table,
    Pragma,
    Macro,
    TableMacro,
}

impl ExtensionFunctionType {
    /// `CatalogTypeToString`.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Scalar => "Scalar Function",
            Self::Aggregate => "Aggregate Function",
            Self::Table => "Table Function",
            Self::Pragma => "Pragma Function",
            Self::Macro => "Macro Function",
            Self::TableMacro => "Table Macro Function",
        }
    }
}

/// `ExtensionHelper::FindExtensionInFunctionEntries`: the extensions and types of the
/// functions named `name`.
pub fn find_extension_functions(name: impl AsRef<[u8]>) -> Vec<(&'static str, ExtensionFunctionType)> {
    let name = name.as_ref();
    EXTENSION_FUNCTIONS
        .iter()
        .filter(|(entry, _, _)| entry.as_bytes().eq_ignore_ascii_case(name))
        .map(|&(_, extension, ty)| (extension, ty))
        .collect()
}

/// `ExtensionHelper::FindExtensionInEntries`: the extension of `name` in `entries`.
pub fn find_extension(name: impl AsRef<[u8]>, entries: &[(&str, &'static str)]) -> Option<&'static str> {
    let name = name.as_ref();
    entries
        .iter()
        .find(|(entry, _)| entry.as_bytes().eq_ignore_ascii_case(name))
        .map(|&(_, extension)| extension)
}

/// `ExtensionHelper::CanAutoloadExtension`.
pub fn can_autoload_extension(name: &str) -> bool {
    AUTOLOADABLE_EXTENSIONS.contains(&name)
}

/// `ExtensionHelper::AddExtensionInstallHintToErrorMsg` under the settings
/// `autoload_known_extensions` and `autoinstall_known_extensions`.
pub fn add_install_hint(base: &str, extension: &str, autoload: bool, autoinstall: bool) -> String {
    let hint = if !can_autoload_extension(extension) {
        format!(
            "Please try installing and loading the {extension} extension:\nINSTALL {extension};\nLOAD \
             {extension};\n\n"
        )
    } else if !autoload {
        format!(
            "Please try installing and loading the {extension} extension by running:\nINSTALL {extension};\nLOAD \
             {extension};\n\nAlternatively, consider enabling auto-install and auto-load by running:\nSET \
             autoinstall_known_extensions=1;\nSET autoload_known_extensions=1;"
        )
    } else if !autoinstall {
        format!(
            "Please try installing the {extension} extension by running:\nINSTALL {extension};\n\nAlternatively, \
             consider enabling autoinstall by running:\nSET autoinstall_known_extensions=1;"
        )
    } else {
        return base.to_owned();
    };
    format!("{base}\n\n{hint}")
}

/// Native base message with the same static extension install hint.
pub fn add_install_hint_bytes(
    base: &[u8],
    extension: &str,
    autoload: bool,
    autoinstall: bool,
) -> roastedduck_common::ByteString {
    let mut message = roastedduck_common::ByteString::from(base);
    message.push_bytes(add_install_hint("", extension, autoload, autoinstall));
    message
}

/// [`add_install_hint`] under the connection's settings.
pub fn add_client_install_hint(client: &crate::FunctionClient, base: &str, extension: &str) -> String {
    let setting = |name: &str| {
        client
            .settings()
            .and_then(|settings| settings.current_setting(name).ok())
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    };
    add_install_hint(
        base,
        extension,
        setting("autoload_known_extensions"),
        setting("autoinstall_known_extensions"),
    )
}

/// Native error prefix with the same extension-install suffix and settings.
pub fn add_client_install_hint_bytes(
    client: &crate::FunctionClient,
    base: impl AsRef<[u8]>,
    extension: &str,
) -> roastedduck_common::ByteString {
    let mut out = roastedduck_common::ByteString::from(base.as_ref());
    out.push_bytes(add_client_install_hint(client, "", extension));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_functions_and_entries() {
        assert_eq!(
            find_extension_functions("JSON"),
            vec![("json", ExtensionFunctionType::Macro)]
        );
        assert_eq!(find_extension("s3_region", EXTENSION_SETTINGS), Some("httpfs"));
        assert_eq!(find_extension("de", EXTENSION_COLLATIONS), Some("icu"));
        assert_eq!(find_extension("httpfsinfo", EXTENSION_LOG_TYPES), Some("httpfs"));
        assert!(can_autoload_extension("json"));
        assert!(!can_autoload_extension("spatial"));
    }
}
