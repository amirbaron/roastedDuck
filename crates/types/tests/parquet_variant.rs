//! The Parquet encoding of VARIANTs: its key dictionaries, deep values and offsets.
use roastedduck_common::Result;
use roastedduck_types::parquet_variant::encode::{AnalyzeData, ValueEncoder, write_metadata};
use roastedduck_types::parquet_variant::{ValueDecoder, VariantMetadata};
use roastedduck_types::variant::{VariantAccess, VariantChild, VariantData, VariantLogicalType};
use roastedduck_types::variant_vector::VariantVectorBuilder;
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

fn metadata_of(keys: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    write_metadata(keys.iter().copied(), &mut out).unwrap();
    out
}

fn variant_of(build: impl FnOnce(&mut VariantVectorBuilder) -> Result<()>) -> Result<VariantData> {
    let mut out = VariantVectorBuilder::default();
    out.start_row();
    build(&mut out)?;
    VariantData::from_vector(&out.finish(&LogicalType::variant()), 0).map(Option::unwrap)
}

fn decode(metadata: &VariantMetadata<'_>, data: &[u8]) -> Result<VariantData> {
    variant_of(|out| ValueDecoder::default().decode(metadata, data, 0, out))
}

#[test]
fn variant_dictionary_keys_preserve_valid_bytes_and_reject_invalid_utf8() {
    for byte in 0..=255u8 {
        let key = [b'k', byte, b'x'];
        let encoded = metadata_of(&[&key]);
        assert!(encoded.ends_with(&key));
        if std::str::from_utf8(&key).is_err() {
            let error = VariantMetadata::new(&encoded).unwrap_err();
            assert_eq!(error.kind(), roastedduck_common::ErrorKind::Io);
            assert!(error.raw_message().contains("dictionary key isn't valid UTF8"));
            continue;
        }
        let metadata = VariantMetadata::new(&encoded).unwrap();
        assert_eq!(metadata.key(0).unwrap(), key);
        assert!(metadata.key(1).is_err());
        // One OBJECT child with field_id 0, offsets 0..1, primitive true.
        let native = decode(&metadata, &[2, 1, 0, 0, 1, 4]).unwrap();
        assert_eq!(native.keys.len(), 1);
        assert_eq!(native.keys[0].as_bytes(), key);
        let value = native.find_key(native.nested(0).unwrap(), &key).unwrap();
        assert_eq!(native.to_sql_value(value.unwrap()).unwrap(), Value::boolean(true));
    }
}

#[test]
fn deep_variant_round_trip_and_schema_cutoff() {
    const DEPTH: u32 = 40_000;
    let data = variant_of(|out| {
        for level in 0..DEPTH {
            let is_object = level % 2 == 1;
            let kind = if is_object {
                VariantLogicalType::Object
            } else {
                VariantLogicalType::Array
            };
            let child = out.push_container(kind, 1)?;
            let keys_index = is_object.then(|| out.push_key(b"k")).transpose()?;
            let values_index = level + 1;
            out.set_child(
                child,
                VariantChild {
                    keys_index,
                    values_index,
                },
            );
        }
        out.push_scalar(VariantLogicalType::BoolTrue, &[])
    })
    .unwrap();
    let mut stats = AnalyzeData::default();
    stats.analyze(&data, 0).unwrap();
    let schema = stats.shredded_type().unwrap();
    let mut ty = &schema;
    for _ in 0..16 {
        let fields = ty.child_type().unwrap().struct_children().unwrap();
        assert_eq!(fields.len(), 1);
        ty = &fields[0].1;
    }
    assert_eq!(ty.id(), LogicalTypeId::Variant);
    let keys: Vec<&[u8]> = data.keys.iter().map(|key| key.as_bytes()).collect();
    let metadata = metadata_of(&keys);
    let metadata = VariantMetadata::new(&metadata).unwrap();
    let mut bytes = Vec::new();
    assert!(
        ValueEncoder::default()
            .encode(&data, 0, None, &mut bytes)
            .unwrap()
    );
    assert_eq!(decode(&metadata, &bytes).unwrap(), data);
    assert!(decode(&metadata, &bytes[..bytes.len() - 1]).is_err());
}

#[test]
fn sibling_offsets_and_excluded_keys() {
    // {"a":[true,false],"b":false} with nested offsets relative to each payload.
    let metadata = metadata_of(&[b"a", b"b"]);
    let metadata = VariantMetadata::new(&metadata).unwrap();
    let bytes = [2, 2, 0, 1, 0, 7, 8, 3, 2, 0, 1, 2, 4, 8, 8];
    let row = decode(&metadata, &bytes).unwrap();
    let encode = |excluded: &[&'static [u8]]| {
        let excluded = excluded.iter().copied().collect();
        let mut out = Vec::new();
        ValueEncoder::default()
            .encode(&row, 0, Some(&excluded), &mut out)
            .unwrap()
            .then_some(out)
    };
    assert_eq!(encode(&[]).unwrap(), bytes);
    assert_eq!(encode(&[b"a"]).unwrap(), [2, 1, 1, 0, 1, 8]);
    assert_eq!(encode(&[b"a", b"b"]), None);
}

#[test]
fn fields_are_sorted_and_unique() {
    // The ids 0, 1 and 2 stand for "b", "a" and again "b".
    let metadata = metadata_of(&[b"b", b"a", b"b"]);
    let metadata = VariantMetadata::new(&metadata).unwrap();
    let row = decode(&metadata, &[2, 2, 0, 1, 0, 1, 2, 4, 8]).unwrap();
    assert_eq!(row.keys, ["a", "b"]);
    let text = row.to_sql_value(0).unwrap().to_varchar().unwrap();
    assert_eq!(text, "{'a': false, 'b': true}");
    let error = decode(&metadata, &[2, 2, 0, 2, 0, 1, 2, 4, 8]).unwrap_err();
    assert_eq!(
        error.raw_message(),
        "Invalid VARIANT: object contains the key \"b\" more than once"
    );
}
