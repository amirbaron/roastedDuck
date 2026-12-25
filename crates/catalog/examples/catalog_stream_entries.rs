//! Splits a checkpointed catalog stream into its entries, to compare the catalogs of two
//! database files entry by entry (`scripts/storage-tests/catalog_stream.py` extracts the
//! stream from a file).
//!
//! ```text
//! cargo run -p roastedduck-catalog --example catalog_stream_entries -- STREAM VERSION
//! ```
//!
//! Prints one JSON line per entry: its catalog type, its byte range in the stream, the hex
//! of its bytes and its `CreateInfo` as `json_serialize_sql` would write it at `VERSION`
//! (`v1.0.0`, `v2.0.0`, ...), read the way a database stored at that version is read.
use roastedduck_ast::CatalogType;
use roastedduck_catalog::checkpoint::read_create_info_property;
use roastedduck_common::{Error, Result};
use roastedduck_serde::binary::BinaryDeserializer;
use roastedduck_serde::json::{JsonOptions, JsonSerializer, write_json};
use roastedduck_serde::{Deserializer, SerializationOptions, StorageCompatibility};
use roastedduck_storage::checkpoint::pointers::{
    BlockPointer, deserialize_index_storage_info, deserialize_meta_block_pointer,
};

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .flat_map(|&byte| {
            [
                b"0123456789abcdef"[usize::from(byte >> 4)],
                b"0123456789abcdef"[usize::from(byte & 15)],
            ]
        })
        .map(char::from)
        .collect()
}

fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.extend(format!("\\u{:04x}", c as u32).chars()),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Skips an optional list of objects read by `read`.
fn skip_list(
    d: &mut dyn Deserializer,
    field: u16,
    tag: &'static str,
    read: impl Fn(&mut dyn Deserializer) -> Result<()>,
) -> Result<()> {
    if d.on_optional_property_begin(field, tag)? {
        let count = d.on_list_begin()?;
        for _ in 0..count {
            d.on_object_begin()?;
            read(d)?;
            d.on_object_end()?;
        }
        d.on_list_end()?;
        d.on_optional_property_end(true)
    } else {
        d.on_optional_property_end(false)
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let [_, path, version] = args.as_slice() else {
        return Err(Error::invalid_input("expected STREAM VERSION"));
    };
    let stream = std::fs::read(path).map_err(|error| Error::invalid_input(error.to_string()))?;
    let compatibility = StorageCompatibility::from_version_name(version)?;
    let mut deserializer =
        BinaryDeserializer::new(&stream).with_storage_version(compatibility.storage_version);
    deserializer.begin()?;
    let d: &mut dyn Deserializer = &mut deserializer;
    d.on_property_begin(100, "catalog_entries")?;
    let count = d.on_list_begin()?;
    for _ in 0..count {
        let start = deserializer.position();
        let d: &mut dyn Deserializer = &mut deserializer;
        d.on_object_begin()?;
        let ty: CatalogType = d.read_property(99, "type")?;
        let tag = match ty {
            CatalogType::SchemaEntry => "schema",
            CatalogType::TypeEntry => "type",
            CatalogType::MacroEntry => "macro",
            CatalogType::TableMacroEntry => "table_macro",
            CatalogType::SequenceEntry => "sequence",
            CatalogType::TableEntry => "table",
            CatalogType::ViewEntry => "view",
            CatalogType::IndexEntry => "index",
            CatalogType::TriggerEntry => "trigger",
            _ => return Err(Error::invalid_input(format!("unexpected catalog type {ty:?}"))),
        };
        let info = read_create_info_property(d, 100, ty, tag)?;
        let info_end = deserializer.position();
        let d: &mut dyn Deserializer = &mut deserializer;
        match ty {
            CatalogType::TableEntry => {
                d.read_object_property(101, "table_pointer", deserialize_meta_block_pointer)?;
                let _: u64 = d.read_property(102, "total_rows")?;
                skip_list(d, 103, "index_pointers", |d| {
                    BlockPointer::deserialize_fields(d).map(drop)
                })?;
                skip_list(d, 104, "index_storage_infos", |d| {
                    deserialize_index_storage_info(d).map(drop)
                })?;
                let _: Option<u64> = d.read_optional(105, "next_row_id")?;
            }
            CatalogType::IndexEntry => {
                if d.on_optional_property_begin(101, "root_block_pointer")? {
                    d.on_object_begin()?;
                    BlockPointer::deserialize_fields(d)?;
                    d.on_object_end()?;
                    d.on_optional_property_end(true)?;
                } else {
                    d.on_optional_property_end(false)?;
                }
            }
            _ => {}
        }
        d.on_object_end()?;
        let end = deserializer.position();
        let options = SerializationOptions {
            compatibility: compatibility.clone(),
            ..SerializationOptions::default()
        };
        let json = JsonSerializer::serialize(
            &info,
            JsonOptions {
                skip_null: true,
                skip_empty: true,
                skip_default: true,
            },
            options,
        )?;
        println!(
            "{{\"type\":\"{tag}\",\"start\":{start},\"info_end\":{info_end},\"end\":{end},\"bytes\":\"{}\",\"info\":{}}}",
            hex(&stream[start..end]),
            quoted(&write_json(&json, false))
        );
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
