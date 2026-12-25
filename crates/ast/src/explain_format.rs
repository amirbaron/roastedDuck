//! The format of an `EXPLAIN` or a profile.
//!
//! DuckDB 1.5.6 had an `ExplainFormat` enum (`duckdb/common/enums/explain_format.hpp`). 2.0.1
//! replaced it with `ProfilerPrintFormat`, a class that names a renderer of its registry
//! (`PRINT_FORMATS`), so the format is no longer an enum `tools/codegen` can generate from
//! 2.0.1's headers. roastedDuck keeps 1.5.6's members with their numbers and adds the
//! registry's other names after them.

use roastedduck_serde::{Deserialize, Deserializer, Result, Serialize, Serializer, read_enum, write_enum};

/// A format of 2.0.1's renderer registry: 1.5.6's `ExplainFormat` members first, then the
/// names 2.0.1 added.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum ExplainFormat {
    Default = 0,
    Text = 1,
    Json = 2,
    Html = 3,
    Graphviz = 4,
    Yaml = 5,
    Mermaid = 6,
    QueryTree = 7,
    QueryTreeOptimizer = 8,
    NoOutput = 9,
    Compact = 10,
    /// Colored text for the shell's terminal; needs a [`PlanPresenter`].
    ///
    /// [`PlanPresenter`]: roastedduck_common::tree_renderer::PlanPresenter
    ShellExplainPrinter = 11,
    /// A page the shell opens in a browser; needs a presenter too.
    Web = 12,
}

impl ExplainFormat {
    /// Every member, in declaration order.
    pub const ALL: [Self; 13] = [
        Self::Default,
        Self::Text,
        Self::Json,
        Self::Html,
        Self::Graphviz,
        Self::Yaml,
        Self::Mermaid,
        Self::QueryTree,
        Self::QueryTreeOptimizer,
        Self::NoOutput,
        Self::Compact,
        Self::ShellExplainPrinter,
        Self::Web,
    ];

    /// The member's name in upper case, as `EnumUtil::ToChars` printed 1.5.6's members.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Default => "DEFAULT",
            Self::Text => "TEXT",
            Self::Json => "JSON",
            Self::Html => "HTML",
            Self::Graphviz => "GRAPHVIZ",
            Self::Yaml => "YAML",
            Self::Mermaid => "MERMAID",
            Self::QueryTree => "QUERY_TREE",
            Self::QueryTreeOptimizer => "QUERY_TREE_OPTIMIZER",
            Self::NoOutput => "NO_OUTPUT",
            Self::Compact => "COMPACT",
            Self::ShellExplainPrinter => "SHELL_EXPLAIN_PRINTER",
            Self::Web => "WEB",
        }
    }

    /// The formats of DuckDB 2.0.1's renderer registry (`PRINT_FORMATS`), by the name
    /// `EXPLAIN (FORMAT ...)` and `enable_profiling` take, in registry order.
    pub const PRINT_FORMATS: [(&'static str, Self); 11] = [
        ("default", Self::Default),
        ("text", Self::Text),
        ("query_tree", Self::QueryTree),
        ("query_tree_optimizer", Self::QueryTreeOptimizer),
        ("no_output", Self::NoOutput),
        ("json", Self::Json),
        ("html", Self::Html),
        ("graphviz", Self::Graphviz),
        ("yaml", Self::Yaml),
        ("mermaid", Self::Mermaid),
        ("compact", Self::Compact),
    ];

    /// The formats the shell adds to the registry (`ProfilerExtension::Register`). A client
    /// that did not add them refuses them with [`Self::check_presenter`].
    const CLIENT_FORMATS: [(&'static str, Self); 2] = [
        ("shell_explain_printer", Self::ShellExplainPrinter),
        ("web", Self::Web),
    ];

    /// `LookupProfilerPrintFormat`: the format called `name` (case-insensitive), or the
    /// error listing the valid names.
    pub fn from_print_format(name: &str) -> Result<Self> {
        let lower = name.to_lowercase();
        Self::PRINT_FORMATS
            .iter()
            .chain(&Self::CLIENT_FORMATS)
            .find(|(candidate, _)| *candidate == lower)
            .map(|(_, format)| *format)
            .ok_or_else(|| Self::unknown(name))
    }

    /// Refuses a format of the shell in a client that has no presenter for it.
    pub fn check_presenter(self, has_presenter: bool) -> Result<()> {
        match Self::CLIENT_FORMATS.iter().find(|(_, format)| *format == self) {
            Some((name, _)) if !has_presenter => Err(Self::unknown(name)),
            _ => Ok(()),
        }
    }

    /// Whether `EXPLAIN` shows only the physical plan in this format, whatever
    /// `explain_output` says (`TreeRenderer::RendersSinglePlan`).
    pub fn renders_single_plan(self) -> bool {
        self == Self::Web
    }

    fn unknown(name: &str) -> roastedduck_common::Error {
        let names: Vec<&str> = Self::PRINT_FORMATS.iter().map(|(name, _)| *name).collect();
        roastedduck_common::Error::invalid_input(format!(
            "\"{name}\" is not a valid FORMAT argument, valid options are: {}",
            names.join(", ")
        ))
    }

    /// The member called `name` (ASCII case-insensitive), by [`Self::name`].
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|format| format.name().eq_ignore_ascii_case(name))
    }

    /// The member with this numeric value.
    pub const fn from_repr(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Default),
            1 => Some(Self::Text),
            2 => Some(Self::Json),
            3 => Some(Self::Html),
            4 => Some(Self::Graphviz),
            5 => Some(Self::Yaml),
            6 => Some(Self::Mermaid),
            7 => Some(Self::QueryTree),
            8 => Some(Self::QueryTreeOptimizer),
            9 => Some(Self::NoOutput),
            10 => Some(Self::Compact),
            11 => Some(Self::ShellExplainPrinter),
            12 => Some(Self::Web),
            _ => None,
        }
    }
}

impl Serialize for ExplainFormat {
    fn serialize(&self, serializer: &mut dyn Serializer) -> Result<()> {
        write_enum(serializer, self.name(), |serializer| {
            serializer.write_u8(*self as u8);
        });
        Ok(())
    }
}

impl Deserialize for ExplainFormat {
    fn deserialize(deserializer: &mut dyn Deserializer) -> Result<Self> {
        read_enum(deserializer, "ExplainFormat", Self::from_name, |deserializer| {
            Ok(Self::from_repr(deserializer.read_u8()?))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::ExplainFormat;

    #[test]
    fn names_and_numbers_round_trip() {
        for format in ExplainFormat::ALL {
            assert_eq!(ExplainFormat::from_name(format.name()), Some(format));
            assert_eq!(
                ExplainFormat::from_name(&format.name().to_lowercase()),
                Some(format)
            );
            assert_eq!(ExplainFormat::from_repr(format as u8), Some(format));
        }
        assert_eq!(
            ExplainFormat::from_print_format("Query_Tree").unwrap(),
            ExplainFormat::QueryTree
        );
        assert!(ExplainFormat::from_print_format("tree").is_err());
        assert!(ExplainFormat::Web.check_presenter(true).is_ok());
        assert!(ExplainFormat::Web.check_presenter(false).is_err());
        assert!(ExplainFormat::Json.check_presenter(false).is_ok());
    }
}
