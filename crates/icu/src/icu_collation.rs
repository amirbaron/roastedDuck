//! The collation functions of DuckDB's `icu_extension.cpp`: for every collation a
//! `collate_<name>` function, which the collation pushes into queries and which writes sort
//! keys as blobs, and an `icu_collate_<name>` function, kept for the queries that call it,
//! which writes them in hexadecimal; and `icu_sort_key(text, collator)`.

use std::any::Any;
use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::{BindInput, FunctionData, FunctionState, ScalarFunction, ScalarFunctionSet};
use roastedduck_functions::scalar::executor::{Str, StrOut, unary};
use roastedduck_types::{DataChunk, LogicalType, Vector};

use crate::collation::{Collator, SortKeyBuffer};

const FUNCTION_PREFIX: &str = "collate_";
const HEX_FUNCTION_PREFIX: &str = "icu_collate_";

/// The tag of `icu_noaccent`: PostgreSQL's `ignore_accents`.
const NOACCENT_TAG: &str = "und-u-ks-level1-kc-true";

/// `IcuBindData`: the collator of a collation, and what identifies it.
#[derive(Debug, Clone)]
struct IcuBindData {
    collator: Arc<Collator>,
    language: String,
    country: String,
    tag: String,
}

impl IcuBindData {
    fn for_locale(language: &str, country: &str) -> Result<Self> {
        let collator = if country.is_empty() {
            Collator::new(language)
        } else {
            Collator::new(&format!("{language}_{country}"))
        }?;
        Ok(Self {
            collator: Arc::new(collator),
            language: language.to_owned(),
            country: country.to_owned(),
            tag: String::new(),
        })
    }

    /// A collator from a BCP 47 language tag.
    fn for_tag(tag: &str) -> Result<Self> {
        Ok(Self {
            collator: Arc::new(Collator::from_language_tag(tag)?),
            language: String::new(),
            country: String::new(),
            tag: tag.to_owned(),
        })
    }
}

impl FunctionData for IcuBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn equals(&self, other: &dyn FunctionData) -> bool {
        other.as_any().downcast_ref::<Self>().is_some_and(|other| {
            self.language == other.language && self.country == other.country && self.tag == other.tag
        })
    }
}

/// `IcuBindData::Serialize`.
fn serialize(
    serializer: &mut dyn roastedduck_serde::Serializer,
    bind_data: Option<&dyn FunctionData>,
    _: &ScalarFunction,
) -> Result<()> {
    let info = bind_data
        .and_then(|data| data.as_any().downcast_ref::<IcuBindData>())
        .ok_or_else(|| Error::internal("ICU collation without its collator"))?;
    serializer.write_property(100, "language", info.language.as_str())?;
    serializer.write_property(101, "country", info.country.as_str())?;
    serializer.write_property_with_default(102, "tag", &info.tag)
}

/// `IcuBindData::Deserialize`.
fn deserialize(
    deserializer: &mut dyn roastedduck_serde::Deserializer,
    _: &mut ScalarFunction,
    _: &dyn Any,
) -> Result<Option<Arc<dyn FunctionData>>> {
    let language: String = deserializer.read_property(100, "language")?;
    let country: String = deserializer.read_property(101, "country")?;
    let tag: String = deserializer.read_property_with_default(102, "tag")?;
    let data = if tag.is_empty() {
        IcuBindData::for_locale(&language, &country)?
    } else {
        IcuBindData::for_tag(&tag)?
    };
    Ok(Some(Arc::new(data)))
}

/// The two hexadecimal digits of every byte.
static HEX_PAIRS: [[u8; 2]; 256] = {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut pairs = [[0u8; 2]; 256];
    let mut byte = 0;
    while byte < 256 {
        pairs[byte] = [DIGITS[byte / 16], DIGITS[byte % 16]];
        byte += 1;
    }
    pairs
};

/// Writes the sort key of every string, as a blob or in hexadecimal (`ICUCollateFunction`).
fn collate<const HEX: bool>(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let info = state
        .bind_data
        .as_ref()
        .and_then(|data| data.as_any().downcast_ref::<IcuBindData>())
        .ok_or_else(|| Error::internal("ICU collation without its collator"))?;
    let strings = DataChunk::new(vec![args.column(0).clone()], args.len());
    let mut buffer = SortKeyBuffer::default();
    unary::<Str, StrOut>(&strings, result, |input, out| {
        let key = info.collator.sort_key(input, &mut buffer)?;
        if HEX {
            out.extend(key.iter().flat_map(|&byte| HEX_PAIRS[usize::from(byte)]));
        } else {
            out.extend_from_slice(key);
        }
        Ok(true)
    })
}

/// The function of a collation (`GetCollateFunction`, `GetICUCollateFunction`), whose
/// collator is made from the tag if there is one and from the name otherwise.
fn collate_function<const HEX: bool>(collation: &'static str, tag: &'static str) -> ScalarFunction {
    let (prefix, return_type) = if HEX {
        (HEX_FUNCTION_PREFIX, LogicalType::VARCHAR)
    } else {
        (FUNCTION_PREFIX, LogicalType::BLOB)
    };
    let mut function = ScalarFunction::new(
        format!("{prefix}{collation}"),
        vec![LogicalType::VARCHAR],
        return_type,
        collate::<HEX>,
    )
    .with_bind(move |_, _| {
        let data = if tag.is_empty() {
            let (language, country) = collation.split_once('_').unwrap_or((collation, ""));
            IcuBindData::for_locale(language, country)?
        } else {
            IcuBindData::for_tag(tag)?
        };
        Ok(Some(Arc::new(data) as Arc<dyn FunctionData>))
    })
    .with_serialize(serialize);
    function.deserialize = Some(deserialize);
    function
}

/// The collations with the tags their collators are made from, by function name.
fn collators() -> impl Iterator<Item = (&'static str, &'static str)> {
    Collator::collations()
        .map(|name| (name, ""))
        .chain([("noaccent", NOACCENT_TAG)])
}

/// The collations and their functions (`LoadInternal`).
pub(crate) fn collations() -> Vec<(String, ScalarFunction)> {
    collators()
        .map(|(name, tag)| {
            let collation = if tag.is_empty() {
                name.to_owned()
            } else {
                format!("icu_{name}")
            };
            (collation, collate_function::<false>(name, tag))
        })
        .collect()
}

/// `ICUSortKeyBind`: the collator is a language and a country such as "de_DE", or a
/// language tag such as "en-u-ka-shifted".
fn icu_sort_key_bind(_: &mut ScalarFunction, input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    let collator = roastedduck_functions::constant_argument(input, 1, "collator", "icu_sort_key", false)?
        .to_varchar()?;
    if collator.split('_').filter(|part| !part.is_empty()).count() > 2 {
        return Err(Error::invalid_input("Expected one or two splits"));
    }
    Ok(Some(Arc::new(IcuBindData::for_tag(&collator)?)))
}

/// The `icu_collate_<name>` functions and `icu_sort_key`.
pub(crate) fn sort_key_functions() -> Vec<ScalarFunctionSet> {
    let mut functions: Vec<ScalarFunction> = collators()
        .map(|(name, tag)| collate_function::<true>(name, tag))
        .collect();
    functions.push(
        ScalarFunction::new(
            "icu_sort_key",
            vec![LogicalType::VARCHAR, LogicalType::VARCHAR],
            LogicalType::VARCHAR,
            collate::<true>,
        )
        .with_bind(icu_sort_key_bind),
    );
    functions
        .into_iter()
        .map(|function| {
            let mut set = ScalarFunctionSet::new(function.name.clone());
            set.add(function);
            set
        })
        .collect()
}
