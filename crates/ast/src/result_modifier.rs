//! DuckDB 2.0's `LimitModifier`, whose C++ serialization is hand-written
//! (`use_legacy_serialization`): `LIMIT x%` is a `LimitModifier` with a percentage, which
//! storage versions before v2.0.0 hold as the legacy `LIMIT_PERCENT_MODIFIER`.

use roastedduck_serde::{
    DeserializeObject, Deserializer, Result, SerializeObject, Serializer, StorageVersion,
};

use crate::{LimitValueType, ParsedExpression, ResultModifier, ResultModifierType};

/// DuckDB's `LimitModifier`: `LIMIT` / `OFFSET`, as a row count or a percentage.
#[derive(Clone, Debug, PartialEq)]
pub struct LimitModifier {
    /// `limit` (property 200).
    pub limit: Option<Box<ParsedExpression>>,
    /// `offset` (property 201).
    pub offset: Option<Box<ParsedExpression>>,
    /// `limit_type` (property 202): `LIMIT n` or `LIMIT n%`.
    pub limit_type: LimitValueType,
}

impl LimitModifier {
    /// `UseLegacySerialization`.
    fn use_legacy_serialization(&self) -> bool {
        self.limit_type == LimitValueType::Percentage
    }
}

/// The `type` a result modifier is written with: a percentage limit is a
/// `LIMIT_PERCENT_MODIFIER` before v2.0.0 (`LimitModifier::LegacySerialize`).
pub(crate) fn serialized_type(modifier: &ResultModifier, serializer: &dyn Serializer) -> ResultModifierType {
    match modifier {
        ResultModifier::Limit(limit)
            if limit.use_legacy_serialization() && !serializer.should_serialize(StorageVersion::V2_0_0) =>
        {
            ResultModifierType::LegacyLimitPercentModifier
        }
        _ => modifier.result_modifier_type(),
    }
}

impl SerializeObject for LimitModifier {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property_with_default(200, "limit", &self.limit)?;
        serializer.write_property_with_default(201, "offset", &self.offset)?;
        if !self.use_legacy_serialization() || serializer.should_serialize(StorageVersion::V2_0_0) {
            serializer.write_property_with_explicit_default(
                202,
                "limit_type",
                &self.limit_type,
                &LimitValueType::RowCount,
            )?;
        }
        Ok(())
    }
}

impl DeserializeObject for LimitModifier {
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let limit = deserializer.read_property_with_default(200, "limit")?;
        let offset = deserializer.read_property_with_default(201, "offset")?;
        let limit_type =
            deserializer.read_property_with_explicit_default(202, "limit_type", LimitValueType::RowCount)?;
        Ok(Self {
            limit,
            offset,
            limit_type,
        })
    }
}

/// `LegacyLimitPercentModifier::DeserializeLegacyLimitPercentModifier`: a `LimitModifier`
/// with a percentage.
pub(crate) fn read_legacy_limit_percent(deserializer: &mut dyn Deserializer) -> Result<ResultModifier> {
    let limit = deserializer.read_property_with_default(200, "limit")?;
    let offset = deserializer.read_property_with_default(201, "offset")?;
    Ok(ResultModifier::Limit(LimitModifier {
        limit,
        offset,
        limit_type: LimitValueType::Percentage,
    }))
}
