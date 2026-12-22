//! The window functions (DuckDB's `WindowFunction` and the entries of
//! `src/function/window`): what the catalog lists and the binder checks calls against.

use roastedduck_ast::ExpressionType;
use roastedduck_types::{LogicalType, LogicalTypeId, TemplateTypeInfo, TypeInfo};

/// The types the signatures of window functions use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowType {
    BigInt,
    Double,
    Any,
    /// The template `T`: the type of the first argument.
    Template,
}

impl WindowType {
    pub fn logical_type(self) -> LogicalType {
        match self {
            Self::BigInt => LogicalType::BIGINT,
            Self::Double => LogicalType::DOUBLE,
            Self::Any => LogicalType::ANY,
            Self::Template => LogicalType::with_info(
                LogicalTypeId::Template,
                TypeInfo::Template(TemplateTypeInfo { name: "T".into() }),
            ),
        }
    }
}

/// A function that is only computed over a window (DuckDB's `WindowFunction`). Each has one
/// overload.
#[derive(Debug, PartialEq, Eq)]
pub struct WindowFunction {
    pub name: &'static str,
    /// The function this one is another name of.
    pub alias_of: Option<&'static str>,
    pub window_type: ExpressionType,
    pub parameters: &'static [(&'static str, WindowType)],
    /// How many of the parameters have no default.
    pub required: usize,
    pub return_type: WindowType,
    /// The signature in the "candidate functions" of a failed call.
    pub signature: &'static str,
    pub description: &'static str,
    pub examples: &'static [&'static str],
    pub categories: &'static [&'static str],
}

impl WindowFunction {
    /// The function computing `window_type`.
    pub fn of(window_type: ExpressionType) -> Option<&'static Self> {
        WINDOW_FUNCTIONS
            .iter()
            .find(|function| function.window_type == window_type)
    }
}

/// Every window function, by name.
pub static WINDOW_FUNCTIONS: &[WindowFunction] = &[
    WindowFunction {
        name: "cume_dist",
        alias_of: None,
        window_type: ExpressionType::WindowCumeDist,
        parameters: &[],
        required: 0,
        return_type: WindowType::Double,
        signature: "() -> DOUBLE",
        description: "The number of partition rows preceding or peer with current row / total partition rows.",
        examples: &["CUME_DIST() OVER (PARTITION BY event ORDER BY points)"],
        categories: &[],
    },
    WindowFunction {
        name: "dense_rank",
        alias_of: None,
        window_type: ExpressionType::WindowRankDense,
        parameters: &[],
        required: 0,
        return_type: WindowType::BigInt,
        signature: "() -> BIGINT",
        description: "The rank of the current row without gaps",
        examples: &["DENSE_RANK() OVER (PARTITION BY event ORDER BY points)"],
        categories: &[],
    },
    WindowFunction {
        name: "fill",
        alias_of: None,
        window_type: ExpressionType::WindowFill,
        parameters: &[("expr", WindowType::Any)],
        required: 1,
        return_type: WindowType::Any,
        signature: "(expr ANY) -> ANY",
        description: "Fill in missing values using linear interpolation with ORDER BY as the X-axis.",
        examples: &["FILL(usage) OVER (PARTITION BY customer ORDER BY date)"],
        categories: &[],
    },
    WindowFunction {
        name: "first_value",
        alias_of: None,
        window_type: ExpressionType::WindowFirstValue,
        parameters: &[("expr", WindowType::Any)],
        required: 1,
        return_type: WindowType::Any,
        signature: "(expr ANY) -> ANY",
        description: "The first value of expr in the frame. Can IGNORE or RESPECT NULLS.",
        examples: &["FIRST_VALUE(athlete) OVER (PARTITION BY event ORDER BY points) AS gold"],
        categories: &[],
    },
    WindowFunction {
        name: "lag",
        alias_of: None,
        window_type: ExpressionType::WindowLag,
        parameters: &[
            ("col", WindowType::Template),
            ("offset", WindowType::BigInt),
            ("default", WindowType::Any),
        ],
        required: 1,
        return_type: WindowType::Template,
        signature: r#"(col T, "offset" BIGINT := 1, "default" ANY := NULL) -> T"#,
        description: "The value of expr n rows after the current row, or the default. Can IGNORE or RESPECT NULLS.",
        examples: &["LAG(athlete, 1, NULL) OVER (PARTITION BY event ORDER BY points) AS defeated_by"],
        categories: &[],
    },
    WindowFunction {
        name: "last_value",
        alias_of: None,
        window_type: ExpressionType::WindowLastValue,
        parameters: &[("expr", WindowType::Any)],
        required: 1,
        return_type: WindowType::Any,
        signature: "(expr ANY) -> ANY",
        description: "The last value of expr in the frame. Can IGNORE or RESPECT NULLS.",
        examples: &["LAST_VALUE(athlete) OVER (PARTITION BY event ORDER BY points) AS bottom"],
        categories: &[],
    },
    WindowFunction {
        name: "lead",
        alias_of: None,
        window_type: ExpressionType::WindowLead,
        parameters: &[
            ("col", WindowType::Template),
            ("offset", WindowType::BigInt),
            ("default", WindowType::Any),
        ],
        required: 1,
        return_type: WindowType::Template,
        signature: r#"(col T, "offset" BIGINT := 1, "default" ANY := NULL) -> T"#,
        description: "The value of expr n rows after the current row, or the default. Can IGNORE or RESPECT NULLS.",
        examples: &["LEAD(athlete, 1, NULL) OVER (PARTITION BY event ORDER BY points) AS victorious_over"],
        categories: &[],
    },
    WindowFunction {
        name: "nth_value",
        alias_of: None,
        window_type: ExpressionType::WindowNthValue,
        parameters: &[("expr", WindowType::Any), ("n", WindowType::BigInt)],
        required: 2,
        return_type: WindowType::Any,
        signature: "(expr ANY, n BIGINT) -> ANY",
        description: "The nth value of expr in the frame. Can IGNORE or RESPECT NULLS.",
        examples: &["NTH_VALUE(athlete, 2) OVER (PARTITION BY event ORDER BY points) AS silver"],
        categories: &[],
    },
    WindowFunction {
        name: "ntile",
        alias_of: None,
        window_type: ExpressionType::WindowNtile,
        parameters: &[("num_buckets", WindowType::BigInt)],
        required: 1,
        return_type: WindowType::BigInt,
        signature: "(num_buckets BIGINT) -> BIGINT",
        description: "The row bucket in a window partition for a given bucket count",
        examples: &["NTILE(12) OVER (PARTITION BY client ORDER BY month)"],
        categories: &[],
    },
    WindowFunction {
        name: "percent_rank",
        alias_of: None,
        window_type: ExpressionType::WindowPercentRank,
        parameters: &[],
        required: 0,
        return_type: WindowType::Double,
        signature: "() -> DOUBLE",
        description: "The relative rank of the current row as a fraction",
        examples: &["PERCENT_RANK() OVER (PARTITION BY event ORDER BY points)"],
        categories: &[],
    },
    WindowFunction {
        name: "rank",
        alias_of: None,
        window_type: ExpressionType::WindowRank,
        parameters: &[],
        required: 0,
        return_type: WindowType::BigInt,
        signature: "() -> BIGINT",
        description: "The rank of the current row with gaps",
        examples: &["RANK() OVER (PARTITION BY event ORDER BY points)"],
        categories: &[],
    },
    WindowFunction {
        name: "rank_dense",
        alias_of: Some("dense_rank"),
        window_type: ExpressionType::WindowRankDense,
        parameters: &[],
        required: 0,
        return_type: WindowType::BigInt,
        signature: "() -> BIGINT",
        description: "The rank of the current row without gaps",
        examples: &["DENSE_RANK() OVER (PARTITION BY event ORDER BY points)"],
        categories: &[],
    },
    WindowFunction {
        name: "row_number",
        alias_of: None,
        window_type: ExpressionType::WindowRowNumber,
        parameters: &[],
        required: 0,
        return_type: WindowType::BigInt,
        signature: "() -> BIGINT",
        description: "The row number in a window partition",
        examples: &["ROW_NUMBER() OVER (PARTITION BY client ORDER BY date)"],
        categories: &[],
    },
];
