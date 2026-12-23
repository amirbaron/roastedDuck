//! Parquet VARIANT dictionary keys must contain valid UTF-8.
use roastedduck_common::ByteString;
use roastedduck_types::Value;
use roastedduck_types::parquet_variant::{VariantMetadata, decode, encode::metadata_blob};
use roastedduck_types::variant_value::VariantValue;
#[test]
fn variant_dictionary_keys_preserve_valid_bytes_and_reject_invalid_utf8() {
    for byte in 0..=255u8 {
        let key = ByteString::from(vec![b'k', byte, b'x']);
        let encoded = metadata_blob(std::slice::from_ref(&key)).unwrap();
        assert!(encoded.ends_with(key.as_bytes()));
        if std::str::from_utf8(key.as_bytes()).is_err() {
            let error = VariantMetadata::new(&encoded).unwrap_err();
            assert_eq!(error.kind(), roastedduck_common::ErrorKind::Io);
            assert!(error.raw_message().contains("dictionary key isn't valid UTF8"));
            continue;
        }
        let metadata = VariantMetadata::new(&encoded).unwrap();
        assert_eq!(metadata.strings, vec![key.clone()]);
        // One OBJECT child with field_id 0, offsets 0..1, primitive true.
        let value = decode(&metadata, &[2, 1, 0, 0, 1, 4], 0).unwrap();
        let VariantValue::Object(fields) = &value else {
            panic!("not an object");
        };
        assert_eq!(
            fields.get(&key),
            Some(&VariantValue::Primitive(Value::boolean(true)))
        );
        let native = roastedduck_types::variant_value::to_variant_data(&[value]).unwrap();
        assert_eq!(native[0].as_ref().unwrap().keys, vec![key]);
    }
}

#[test]
fn deep_variant_round_trip_and_schema_cutoff() {
    use roastedduck_types::LogicalTypeId;
    use roastedduck_types::parquet_variant::encode::{AnalyzeData, encode_value};
    use roastedduck_types::variant_value::to_variant_data;

    let mut value = VariantValue::Primitive(Value::boolean(true));
    for i in 0..40_000 {
        value = if i % 2 == 0 {
            VariantValue::Object([("k".into(), value)].into_iter().collect())
        } else {
            VariantValue::Array(vec![value])
        };
    }
    let rows = to_variant_data(&[value]).unwrap();
    let data = rows[0].as_ref().unwrap();
    let mut stats = AnalyzeData::default();
    stats.analyze(Some(data), 0).unwrap();
    let schema = stats.shredded_type().unwrap();
    let mut ty = &schema;
    for _ in 0..16 {
        let fields = ty.child_type().unwrap().struct_children().unwrap();
        assert_eq!(fields.len(), 1);
        ty = &fields[0].1;
    }
    assert_eq!(ty.id(), LogicalTypeId::Variant);
    let metadata = VariantMetadata::new(&metadata_blob(&data.keys).unwrap()).unwrap();
    let bytes = encode_value(Some(data), 0, None).unwrap().unwrap();
    let decoded = decode(&metadata, &bytes, 0).unwrap();
    assert_eq!(to_variant_data(&[decoded]).unwrap(), rows);
    assert!(decode(&metadata, &bytes[..bytes.len() - 1], 0).is_err());
}

#[test]
fn sibling_offsets_and_excluded_keys() {
    use roastedduck_types::parquet_variant::encode::encode_value;
    use roastedduck_types::variant_value::to_variant_data;
    // {"a":[true,false],"b":false} with nested offsets relative to each payload.
    let metadata = VariantMetadata::new(&metadata_blob(&["a".into(), "b".into()]).unwrap()).unwrap();
    let bytes = [2, 2, 0, 1, 0, 7, 8, 3, 2, 0, 1, 2, 4, 8, 8];
    let rows = to_variant_data(&[decode(&metadata, &bytes, 0).unwrap()]).unwrap();
    let row = rows[0].as_ref();
    assert_eq!(encode_value(row, 0, None).unwrap().unwrap(), bytes);
    let key = ByteString::from("a");
    let excluded = [&key].into_iter().collect();
    assert_eq!(
        encode_value(row, 0, Some(&excluded)).unwrap().unwrap(),
        [2, 1, 1, 0, 1, 8]
    );
}
