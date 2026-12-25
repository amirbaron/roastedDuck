//! Reading DuckDB write-ahead-log files (unencrypted), entry by entry.
//!
//! A WAL starts with a header object (`WAL_VERSION`), followed by entries of the form
//! `[u64 size][u64 checksum][size bytes]`, each a `BinarySerializer` object whose first
//! property (100) is the `WALType`.

use roastedduck_ast::{AlterInfoKind, CreateInfo, ParseInfo};
use roastedduck_serde::binary::{BinaryDeserializer, BinarySerializer};
use roastedduck_serde::{
    DeserializeObject, DeserializePointee, Deserializer, Pointee, SerializationOptions, SerializeObject,
    Serializer, StorageCompatibility, deserialize_present, serialize_present,
};

/// `WALType` values of entries holding a serialized catalog entry (a `CreateInfo`).
pub const CREATE_ENTRY_TYPES: &[(u8, &str)] = &[
    (1, "CREATE_TABLE"),
    (5, "CREATE_VIEW"),
    (8, "CREATE_SEQUENCE"),
    (11, "CREATE_MACRO"),
    (13, "CREATE_TYPE"),
    (21, "CREATE_TABLE_MACRO"),
    (23, "CREATE_INDEX"),
];

/// `WALType::ALTER_INFO`, an entry holding an `AlterInfo` (`ParseInfo`).
pub const ALTER_INFO: u8 = 20;

/// One WAL entry.
#[derive(Debug, Clone, Copy)]
pub struct Entry<'a> {
    pub wal_type: u8,
    /// The whole serialized object.
    pub payload: &'a [u8],
}

/// Splits a WAL file into entries; returns `None` if the file is malformed.
pub fn entries(data: &[u8]) -> Option<Vec<Entry<'_>>> {
    // The header is a bare object: skip it by reading its known properties.
    let mut header = BinaryDeserializer::new(data);
    {
        let d: &mut dyn Deserializer = &mut header;
        d.on_object_begin().ok()?;
        let _: u8 = d.read_property(100, "wal_type").ok()?;
        let _: u64 = d.read_property(101, "version").ok()?;
        let _: Option<Vec<u8>> = d.read_optional(102, "db_identifier").ok()?;
        let _: Option<u64> = d.read_optional(103, "checkpoint_iteration").ok()?;
        d.on_object_end().ok()?;
    }
    let mut position = header.position();
    let mut result = Vec::new();
    while position < data.len() {
        let size = u64::from_le_bytes(data.get(position..position + 8)?.try_into().ok()?);
        let start = position + 16;
        let end = start.checked_add(usize::try_from(size).ok()?)?;
        let payload = data.get(start..end)?;
        let mut d = BinaryDeserializer::new(payload);
        let reader: &mut dyn Deserializer = &mut d;
        reader.on_object_begin().ok()?;
        let wal_type: u8 = reader.read_property(100, "wal_type").ok()?;
        result.push(Entry { wal_type, payload });
        position = end;
    }
    Some(result)
}

/// A catalog entry that did not survive the round trip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    /// What the entry is (`CREATE TABLE_ENTRY`), or `unreadable`.
    pub kind: String,
    pub detail: String,
}

/// Round-trips the catalog entry of a WAL entry (a `CreateInfo` or `AlterInfo`) through
/// roastedduck's parse tree: `None` for entries that hold none, else the entry's kind or
/// how it differs.
pub fn check_entry(
    entry: &Entry<'_>,
    compatibility: &StorageCompatibility,
) -> Option<Result<String, Mismatch>> {
    if CREATE_ENTRY_TYPES.iter().any(|(t, _)| *t == entry.wal_type) {
        Some(round_trip::<CreateInfo>(
            entry.payload,
            compatibility,
            describe_create,
        ))
    } else if entry.wal_type == ALTER_INFO {
        Some(round_trip::<ParseInfo>(
            entry.payload,
            compatibility,
            describe_parse_info,
        ))
    } else {
        None
    }
}

/// Round-trips a whole WAL entry of a type generated from DuckDB's `wal.json` through
/// roastedduck's entry struct (`WalDropTable`, `WalUseTable`, ...): `None` for other entry
/// types, else the entry's kind or how it differs.
pub fn check_wal_entry(entry: &Entry<'_>, compatibility: &StorageCompatibility) -> Option<Result<String, Mismatch>> {
    use roastedduck_storage::wal as w;
    fn round<T: DeserializeObject + SerializeObject>(
        name: &str,
        payload: &[u8],
        compatibility: &StorageCompatibility,
    ) -> Result<String, Mismatch> {
        round_trip_entry::<T>(&format!("WAL {name}"), payload, compatibility)
    }
    let payload = entry.payload;
    Some(match entry.wal_type {
        1 => round::<w::WalCreateTable>("CREATE_TABLE", payload, compatibility),
        2 => round::<w::WalDropTable>("DROP_TABLE", payload, compatibility),
        3 => round::<w::WalCreateSchema>("CREATE_SCHEMA", payload, compatibility),
        4 => round::<w::WalDropSchema>("DROP_SCHEMA", payload, compatibility),
        5 => round::<w::WalCreateView>("CREATE_VIEW", payload, compatibility),
        6 => round::<w::WalDropView>("DROP_VIEW", payload, compatibility),
        8 => round::<w::WalCreateSequence>("CREATE_SEQUENCE", payload, compatibility),
        9 => round::<w::WalDropSequence>("DROP_SEQUENCE", payload, compatibility),
        10 => round::<w::WalSequenceValue>("SEQUENCE_VALUE", payload, compatibility),
        11 => round::<w::WalCreateMacro>("CREATE_MACRO", payload, compatibility),
        12 => round::<w::WalDropMacro>("DROP_MACRO", payload, compatibility),
        13 => round::<w::WalCreateType>("CREATE_TYPE", payload, compatibility),
        14 => round::<w::WalDropType>("DROP_TYPE", payload, compatibility),
        21 => round::<w::WalCreateTableMacro>("CREATE_TABLE_MACRO", payload, compatibility),
        22 => round::<w::WalDropTableMacro>("DROP_TABLE_MACRO", payload, compatibility),
        24 => round::<w::WalDropIndex>("DROP_INDEX", payload, compatibility),
        25 => round::<w::WalUseTable>("USE_TABLE", payload, compatibility),
        99 => round::<w::WalCheckpoint>("CHECKPOINT", payload, compatibility),
        _ => return None,
    })
}

/// Reads a whole WAL entry (its type, then `T`'s properties), writes it back, and compares
/// the bytes.
fn round_trip_entry<T: DeserializeObject + SerializeObject>(
    kind: &str,
    payload: &[u8],
    compatibility: &StorageCompatibility,
) -> Result<String, Mismatch> {
    let read_error = |e: roastedduck_common::Error| Mismatch {
        kind: kind.to_owned(),
        detail: format!("unreadable: {e}"),
    };
    let mut deserializer = BinaryDeserializer::new(payload);
    deserializer.on_object_begin().map_err(read_error)?;
    let wal_type: u8 = (&mut deserializer as &mut dyn Deserializer)
        .read_property(100, "wal_type")
        .map_err(read_error)?;
    let value = T::deserialize_fields(&mut deserializer).map_err(read_error)?;
    deserializer.on_object_end().map_err(read_error)?;
    let mut serializer = BinarySerializer::new(SerializationOptions {
        compatibility: compatibility.clone(),
        ..SerializationOptions::default()
    });
    {
        let s: &mut dyn Serializer = &mut serializer;
        s.on_object_begin();
        s.write_property(100, "wal_type", &wal_type).map_err(read_error)?;
        value.serialize_fields(s).map_err(read_error)?;
        s.on_object_end();
    }
    let written = serializer.bytes();
    if written == payload {
        return Ok(kind.to_owned());
    }
    let at = written
        .iter()
        .zip(payload)
        .position(|(a, b)| a != b)
        .unwrap_or(written.len().min(payload.len()));
    Err(Mismatch {
        kind: kind.to_owned(),
        detail: format!(
            "first difference at byte {at} of {} (written {})",
            payload.len(),
            written.len()
        ),
    })
}

/// Reads property 101 of a WAL entry as `T`, writes it back, and compares the bytes.
fn round_trip<T: Pointee + DeserializePointee>(
    payload: &[u8],
    compatibility: &StorageCompatibility,
    describe: impl Fn(&T) -> String,
) -> Result<String, Mismatch> {
    let read_error = |e: roastedduck_common::Error| Mismatch {
        kind: "unreadable".to_owned(),
        detail: e.to_string(),
    };
    let mut deserializer = BinaryDeserializer::new(payload);
    deserializer.on_object_begin().map_err(read_error)?;
    (&mut deserializer as &mut dyn Deserializer)
        .read_property::<u8>(100, "wal_type")
        .map_err(read_error)?;
    deserializer.on_property_begin(101, "info").map_err(read_error)?;
    let start = deserializer.position();
    let value: T = deserialize_present(&mut deserializer, "WAL entry").map_err(read_error)?;
    let original = &payload[start..deserializer.position()];
    let kind = describe(&value);
    let mut serializer = BinarySerializer::new(SerializationOptions {
        compatibility: compatibility.clone(),
        ..SerializationOptions::default()
    });
    serialize_present(&value, &mut serializer).map_err(|e| Mismatch {
        kind: kind.clone(),
        detail: e.to_string(),
    })?;
    let written = serializer.bytes();
    if written == original {
        return Ok(kind);
    }
    let at = written
        .iter()
        .zip(original)
        .position(|(a, b)| a != b)
        .unwrap_or(written.len().min(original.len()));
    let context = |bytes: &[u8]| {
        format!(
            "{:02x?}",
            &bytes[at.saturating_sub(8)..(at + 24).min(bytes.len())]
        )
    };
    Err(Mismatch {
        kind,
        detail: format!(
            "first difference at byte {at} of {} (written {})\n  expected {}\n  actual   {}",
            original.len(),
            written.len(),
            context(original),
            context(written)
        ),
    })
}

fn describe_create(info: &CreateInfo) -> String {
    format!("CREATE {}", info.catalog_type().name())
}

fn describe_parse_info(info: &ParseInfo) -> String {
    match info {
        ParseInfo::Alter(alter) => match &alter.kind {
            AlterInfoKind::AlterTable(table) => format!("ALTER TABLE {}", table.alter_table_type().name()),
            other => format!("ALTER {}", other.alter_type().name()),
        },
        other => other.parse_info_type().name().to_owned(),
    }
}
