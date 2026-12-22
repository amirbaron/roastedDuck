//! Serialization of vectors and data chunks (DuckDB's `Vector::Serialize/Deserialize` and
//! `DataChunk::Serialize/Deserialize`), used by the WAL, by table samples and by the Quack
//! protocol.
//!
//! Quack reads chunks a peer sent, so nothing here trusts its input: a count is checked
//! against the bytes that are really there before memory is allocated for it, and every
//! index (dictionary selections, list entries, string lengths) is checked before use.

use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_serde::{Deserializer, Serializer, StorageVersion};
use roastedduck_types::{
    DataChunk, GeometryStorageType, ListEntry, LogicalType, LogicalTypeId, PhysicalType, SelectionVector,
    StringHeap, StringT, ValidityMask, Vector, VectorKind, geometry,
};

use crate::table::variant_column_data::from_shredded_columns;

/// The serialization version that added GEOMETRY to the core (`Geometry::VERSION_ADDED`).
const GEOMETRY_VERSION_ADDED: StorageVersion = StorageVersion::V1_5_0;

/// The string DuckDB writes for a NULL string (`NullValue<string_t>`, `str_nil`).
const NULL_STRING: &[u8] = b"\x80";

/// The most bytes a constant or sequence vector may expand to inside a nested vector. Its
/// serialized form does not grow with its rows, so a few bytes could ask for any amount.
const MAX_EXPANDED_BYTES: usize = 1 << 30;

/// The numbers of DuckDB's `VectorType`.
mod vector_type {
    pub const FLAT: u8 = 0;
    pub const CONSTANT: u8 = 2;
    pub const DICTIONARY: u8 = 3;
    pub const SEQUENCE: u8 = 4;
    pub const SHREDDED: u8 = 5;
}

/// How [`serialize_chunk`] writes vectors that are not flat (the `compressed_serialization`
/// parameter of DuckDB's `Serialize`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorCompression {
    /// Every vector is written flat.
    Flat,
    /// Constant, dictionary, sequence and shredded vectors keep their form where that is
    /// smaller. Readers know it from serialization version 1.3.0 on.
    Compressed,
}

/// Whether a type is stored as fixed-size values (`TypeIsConstantSize`).
fn is_constant_size(ty: &LogicalType) -> bool {
    !matches!(
        ty.physical_type(),
        PhysicalType::Varchar | PhysicalType::List | PhysicalType::Struct | PhysicalType::Array
    )
}

/// `NullValue<T>()` in storage order: what `VectorOperations::WriteToStorage` puts in the
/// slots of NULL rows, which hold whatever was there before.
fn null_value(ty: PhysicalType) -> Option<Vec<u8>> {
    Some(match ty {
        // DuckDB writes a BOOL as an `int8_t`.
        PhysicalType::Bool | PhysicalType::Int8 => i8::MIN.to_le_bytes().to_vec(),
        PhysicalType::Int16 => i16::MIN.to_le_bytes().to_vec(),
        PhysicalType::Int32 => i32::MIN.to_le_bytes().to_vec(),
        PhysicalType::Int64 => i64::MIN.to_le_bytes().to_vec(),
        PhysicalType::Int128 => i128::MIN.to_le_bytes().to_vec(),
        PhysicalType::UInt8
        | PhysicalType::UInt16
        | PhysicalType::UInt32
        | PhysicalType::UInt64
        | PhysicalType::UInt128 => vec![0; ty.size()],
        PhysicalType::Float => f32::NAN.to_le_bytes().to_vec(),
        PhysicalType::Double => f64::NAN.to_le_bytes().to_vec(),
        PhysicalType::Interval => [
            i32::MIN.to_le_bytes().as_slice(),
            &i32::MIN.to_le_bytes(),
            &i64::MIN.to_le_bytes(),
        ]
        .concat(),
        _ => return None,
    })
}

/// A property holding raw bytes (`WriteProperty(field_id, tag, data_ptr_t, count)`).
fn write_data_property(serializer: &mut dyn Serializer, field_id: u16, tag: &'static str, bytes: &[u8]) {
    serializer.on_property_begin(field_id, tag);
    serializer.write_data(bytes);
    serializer.on_property_end();
}

/// `Vector::Serialize` of the first `count` rows.
pub fn serialize_vector(
    serializer: &mut dyn Serializer,
    vector: &Vector,
    count: usize,
    compression: VectorCompression,
) -> Result<()> {
    if compression == VectorCompression::Compressed
        && serializer.should_serialize(StorageVersion::V1_3_0)
        && serialize_compressed(serializer, vector, count)?
    {
        return Ok(());
    }
    serialize_flat(serializer, &vector.flattened(count), count, compression)
}

/// The forms of `Vector::Serialize` other than flat; `false` if the vector has to be
/// written flat.
fn serialize_compressed(serializer: &mut dyn Serializer, vector: &Vector, count: usize) -> Result<bool> {
    match vector.kind() {
        VectorKind::Constant if count >= 1 => {
            serializer.write_property(90, "vector_type", &vector_type::CONSTANT)?;
            serialize_vector(serializer, vector, 1, VectorCompression::Flat)?;
            Ok(true)
        }
        VectorKind::Dictionary => serialize_dictionary(serializer, vector, count),
        VectorKind::Sequence => {
            let Some((start, increment)) = vector.sequence_parts() else {
                return Ok(false);
            };
            serializer.write_property(90, "vector_type", &vector_type::SEQUENCE)?;
            serializer.write_property(91, "seq_start", &start)?;
            serializer.write_property(92, "seq_increment", &increment)?;
            Ok(true)
        }
        VectorKind::Shredded if serializer.should_serialize(StorageVersion::V2_0_0) => {
            let Some((pool, tree)) = vector.shredded_data().and_then(|data| data.components()) else {
                return Ok(false);
            };
            // The pool is a STRUCT with the layout of a VARIANT.
            let pool = pool.reinterpret(roastedduck_types::variant::unshredded_type())?;
            let ty = LogicalType::struct_type(vec![
                ("unshredded".into(), pool.logical_type().clone()),
                ("shredded".into(), tree.logical_type().clone()),
            ]);
            let shredded = Vector::flat_with_children(ty, vec![pool, tree.clone()], count);
            serializer.write_property(90, "vector_type", &vector_type::SHREDDED)?;
            serializer.on_property_begin(91, "shredded_type");
            serializer.write_object(shredded.logical_type())?;
            serializer.on_property_end();
            serializer.write_object_property(92, "shredded_data", |s| {
                serialize_vector(s, &shredded, count, VectorCompression::Compressed)
            })?;
            Ok(true)
        }
        VectorKind::Constant | VectorKind::Flat | VectorKind::Shredded => Ok(false),
    }
}

/// `DictionaryBuffer::TrySerialize`: a vector over a whole storage dictionary, if it uses
/// less than half as many entries as it has rows. Only the used entries are written.
fn serialize_dictionary(serializer: &mut dyn Serializer, vector: &Vector, count: usize) -> Result<bool> {
    let Some((dictionary, sel, info)) = vector.storage_dictionary_parts() else {
        return Ok(false);
    };
    const UNSEEN: u32 = u32::MAX;
    let mut positions = vec![UNSEEN; info.size()];
    let mut used = Vec::new();
    let mut selection = Vec::with_capacity(4 * count);
    for &entry in &sel.as_slice()[..count] {
        let Some(position) = positions.get_mut(entry as usize) else {
            return Ok(false);
        };
        if *position == UNSEEN {
            *position = used.len() as u32;
            used.push(entry);
        }
        selection.extend_from_slice(&position.to_le_bytes());
    }
    if used.len() * 2 >= count {
        return Ok(false);
    }
    serializer.write_property(90, "vector_type", &vector_type::DICTIONARY)?;
    write_data_property(serializer, 91, "sel_vector", &selection);
    serializer.write_property(92, "dict_count", &(used.len() as u64))?;
    // The vector may have another type of the same layout than its dictionary.
    let entries = dictionary.reinterpret(vector.logical_type().clone())?;
    let entry_count = used.len();
    let entries = entries.slice(&SelectionVector::new(used));
    serialize_vector(serializer, &entries, entry_count, VectorCompression::Flat)?;
    Ok(true)
}

/// A flat vector's rows; its children keep their form if `compression` says so.
fn serialize_flat(
    serializer: &mut dyn Serializer,
    flat: &Vector,
    count: usize,
    compression: VectorCompression,
) -> Result<()> {
    let ty = flat.logical_type();
    let is_geometry = ty.id() == LogicalTypeId::Geometry;
    let wkb_geometry = is_geometry && serializer.should_serialize(GEOMETRY_VERSION_ADDED);
    if wkb_geometry {
        serializer.write_property(99, "geometry_format", &GeometryStorageType::Wkb)?;
    }
    let has_validity_mask = flat.validity().count_valid(0..count) < count;
    serializer.write_property(100, "has_validity_mask", &has_validity_mask)?;
    if has_validity_mask {
        let mut words = vec![u64::MAX; count.div_ceil(64)];
        for row in (0..count).filter(|&row| flat.is_null(row)) {
            words[row / 64] &= !(1 << (row % 64));
        }
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        write_data_property(serializer, 101, "validity", &bytes);
    }
    if is_constant_size(ty) {
        let width = ty.physical_type().size();
        let bytes = flat
            .data_bytes()
            .get(..count * width)
            .ok_or_else(|| Error::internal("vector with fewer slots than rows"))?;
        match null_value(ty.physical_type()) {
            Some(null) if has_validity_mask => {
                let mut bytes = bytes.to_vec();
                for row in (0..count).filter(|&row| flat.is_null(row)) {
                    bytes[row * width..(row + 1) * width].copy_from_slice(&null);
                }
                write_data_property(serializer, 102, "data", &bytes);
            }
            _ => write_data_property(serializer, 102, "data", bytes),
        }
        return Ok(());
    }
    if is_geometry && !wkb_geometry {
        // Older serialization versions get the spatial extension's legacy format.
        return serializer.write_list_property(102, "data", count, |s, row| {
            if flat.is_null(row) {
                s.write_string_bytes(NULL_STRING);
            } else {
                s.write_string_bytes(&geometry::to_spatial(flat.string_bytes(row))?);
            }
            Ok(())
        });
    }
    match ty.physical_type() {
        PhysicalType::Varchar if !is_geometry && serializer.should_serialize(StorageVersion::V2_0_0) => {
            serialize_strings(serializer, flat, count)
        }
        PhysicalType::Varchar => serializer.write_list_property(102, "data", count, |s, row| {
            if flat.is_null(row) {
                s.write_string_bytes(NULL_STRING);
            } else {
                s.write_string_bytes(flat.string_bytes(row));
            }
            Ok(())
        }),
        PhysicalType::Struct => {
            let children = flat.struct_children().unwrap_or_default();
            serializer.write_list_property(103, "children", children.len(), |s, index| {
                s.write_object_with(|s| serialize_vector(s, &children[index], count, compression))
            })
        }
        PhysicalType::List => {
            let entries = flat.values::<ListEntry>();
            let (child, list_size) = flat
                .list_child()
                .ok_or_else(|| Error::internal("list vector without a child"))?;
            serializer.write_property(104, "list_size", &(list_size as u64))?;
            serializer.write_list_property(105, "entries", count, |s, row| {
                let entry = if flat.is_null(row) {
                    ListEntry::default()
                } else {
                    entries[row]
                };
                s.on_object_begin();
                s.write_property(100, "offset", &entry.offset)?;
                s.write_property(101, "length", &entry.length)?;
                s.on_object_end();
                Ok(())
            })?;
            serializer.write_object_property(106, "child", |s| {
                serialize_vector(s, child, list_size, compression)
            })
        }
        PhysicalType::Array => {
            let size = ty.array_child().map_or(0, |(_, size)| size as usize);
            let child = flat
                .array_child()
                .ok_or_else(|| Error::internal("array vector without a child"))?;
            serializer.write_property(103, "array_size", &(size as u64))?;
            serializer.write_object_property(104, "child", |s| {
                serialize_vector(s, child, size * count, compression)
            })
        }
        other => Err(Error::internal(format!(
            "Unimplemented variable width type for Vector::Serialize! ({other:?})"
        ))),
    }
}

/// The strings of a flat vector as version 2.0.0 writes them: every length (0 for NULL),
/// then the bytes of the non-NULL strings.
fn serialize_strings(serializer: &mut dyn Serializer, flat: &Vector, count: usize) -> Result<()> {
    let strings = flat.unified::<StringT>();
    let mut lengths = Vec::with_capacity(4 * count);
    let mut total = 0;
    for row in 0..count {
        let length = if strings.is_valid(row) {
            strings.values[strings.slot(row)].len()
        } else {
            0
        };
        total += length;
        let length =
            u32::try_from(length).map_err(|_| Error::internal("string exceeds the range of a uint32"))?;
        lengths.extend_from_slice(&length.to_le_bytes());
    }
    let mut bytes = Vec::with_capacity(total);
    for row in (0..count).filter(|&row| strings.is_valid(row)) {
        bytes.extend_from_slice(flat.string_value(&strings.values[strings.slot(row)]));
    }
    serializer.write_property(107, "byte_data_length", &(total as u64))?;
    write_data_property(serializer, 108, "length_data", &lengths);
    write_data_property(serializer, 109, "byte_data", &bytes);
    Ok(())
}

/// Whether a vector is a column of a chunk, or a part of another vector.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    /// Operators read a column in any form.
    Column,
    /// The children of nested vectors are flat.
    Child,
}

/// `Vector::Deserialize` of `count` rows of type `ty`.
pub fn deserialize_vector(
    deserializer: &mut dyn Deserializer,
    ty: &LogicalType,
    count: usize,
) -> Result<Vector> {
    // Types nest as deep as the sender likes.
    roastedduck_common::stack::grow(|| read_vector(deserializer, ty, count, Level::Column))
}

fn read_child(deserializer: &mut dyn Deserializer, ty: &LogicalType, count: usize) -> Result<Vector> {
    roastedduck_common::stack::grow(|| read_vector(deserializer, ty, count, Level::Child))
}

/// `vector` as `level` needs it: flat inside another vector.
fn expanded(vector: Vector, count: usize, level: Level) -> Result<Vector> {
    if level == Level::Column {
        return Ok(vector);
    }
    if Vector::flat_buffer_bytes(vector.logical_type(), count) > MAX_EXPANDED_BYTES {
        return Err(Error::serialization(format!(
            "Failed to deserialize vector: a compressed child vector of {count} rows is too large"
        )));
    }
    Ok(vector.flattened(count))
}

fn read_vector(
    deserializer: &mut dyn Deserializer,
    ty: &LogicalType,
    count: usize,
    level: Level,
) -> Result<Vector> {
    let form: u8 = deserializer.read_property_with_explicit_default(90, "vector_type", vector_type::FLAT)?;
    match form {
        vector_type::FLAT => read_flat(deserializer, ty, count),
        vector_type::CONSTANT => {
            // A constant's own form is flat: DuckDB writes one level only.
            let mut single = read_child(deserializer, ty, 1)?;
            single.make_constant();
            expanded(single, count, level)
        }
        vector_type::DICTIONARY => {
            let selection = read_u32s(deserializer, 91, "sel_vector", count)?;
            let entries = read_size(deserializer, 92, "dict_count")?;
            if let Some(index) = selection.iter().find(|&&index| index as usize >= entries) {
                return Err(Error::serialization(format!(
                    "Failed to deserialize dictionary vector: selection index {index} is out of range of the \
                     dictionary of size {entries}"
                )));
            }
            let dictionary = read_child(deserializer, ty, entries)?;
            expanded(dictionary.slice(&SelectionVector::new(selection)), count, level)
        }
        vector_type::SEQUENCE => {
            let start: i64 = deserializer.read_property(91, "seq_start")?;
            let increment: i64 = deserializer.read_property(92, "seq_increment")?;
            if !ty.is_integral() {
                return Err(Error::serialization(format!(
                    "Failed to deserialize vector: a sequence of type {ty}"
                )));
            }
            expanded(
                Vector::sequence_with_count(ty.clone(), start, increment, count),
                count,
                level,
            )
        }
        vector_type::SHREDDED => {
            let shredded = read_shredded(deserializer, ty, count)?;
            Ok(match level {
                Level::Column => shredded,
                Level::Child => shredded.flattened(count),
            })
        }
        other => Err(Error::serialization(format!(
            "Unsupported vector type {other} for deserialization"
        ))),
    }
}

/// `ShreddedVectorBuffer::Deserialize`.
fn read_shredded(deserializer: &mut dyn Deserializer, ty: &LogicalType, count: usize) -> Result<Vector> {
    if ty.id() != LogicalTypeId::Variant {
        return Err(Error::serialization(
            "Shredded vectors can only be deserialized as VARIANT vectors",
        ));
    }
    deserializer.on_property_begin(91, "shredded_type")?;
    let shredded_type: LogicalType = deserializer.read_object()?;
    deserializer.on_property_end()?;
    let pool_type = match shredded_type.struct_children() {
        Some([(_, pool), _]) if shredded_type.id() == LogicalTypeId::Struct => pool,
        _ => {
            return Err(Error::serialization(
                "Shredded vector data must be a struct with two children",
            ));
        }
    };
    if *pool_type != roastedduck_types::variant::unshredded_type() {
        return Err(Error::serialization(
            "Shredded vector data's first child must be the canonical VARIANT struct",
        ));
    }
    let data =
        deserializer.read_object_property(92, "shredded_data", |d| read_child(d, &shredded_type, count))?;
    let Some([pool, tree]) = data.struct_children() else {
        return Err(Error::internal("shredded vector without its two children"));
    };
    if contains_variant(tree.logical_type()) {
        return Err(Error::serialization(
            "Shredded vector data's second child cannot itself contain a VARIANT type",
        ));
    }
    from_shredded_columns(pool.clone(), tree.clone(), count)
}

fn contains_variant(ty: &LogicalType) -> bool {
    ty.id() == LogicalTypeId::Variant
        || ty.child_type().is_some_and(contains_variant)
        || ty.array_child().is_some_and(|(child, _)| contains_variant(child))
        || ty
            .struct_children()
            .is_some_and(|fields| fields.iter().any(|(_, field)| contains_variant(field)))
}

/// A count property, which has to fit this machine.
fn read_size(deserializer: &mut dyn Deserializer, field_id: u16, tag: &'static str) -> Result<usize> {
    usize::try_from(deserializer.read_property::<u64>(field_id, tag)?)
        .map_err(|_| Error::serialization("Failed to deserialize vector: count out of range"))
}

/// Raw bytes for `count` slots of `width` bytes, allocated once they are known to be there.
fn read_slots(
    deserializer: &mut dyn Deserializer,
    field_id: u16,
    tag: &'static str,
    count: usize,
    width: usize,
) -> Result<Vec<u8>> {
    let size = count
        .checked_mul(width)
        .ok_or_else(|| Error::serialization("Failed to deserialize vector: count out of range"))?;
    deserializer.on_property_begin(field_id, tag)?;
    let bytes = deserializer.read_data(size)?;
    deserializer.on_property_end()?;
    Ok(bytes)
}

fn read_u32s(
    deserializer: &mut dyn Deserializer,
    field_id: u16,
    tag: &'static str,
    count: usize,
) -> Result<Vec<u32>> {
    let bytes = read_slots(deserializer, field_id, tag, count, 4)?;
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| u32::from_le_bytes(*chunk))
        .collect())
}

/// `CheckDeserializedListCount`.
fn check_list_count(entries: usize, count: usize) -> Result<()> {
    if entries != count {
        return Err(Error::serialization(format!(
            "Failed to deserialize vector: expected {count} entries but got {entries}"
        )));
    }
    Ok(())
}

/// `CheckDeserializedListIndex`.
fn check_list_index(index: usize, count: usize) -> Result<()> {
    if index >= count {
        return Err(Error::serialization(format!(
            "Failed to deserialize vector: more entries than the vector size {count}"
        )));
    }
    Ok(())
}

fn read_flat(deserializer: &mut dyn Deserializer, ty: &LogicalType, count: usize) -> Result<Vector> {
    // Vectors without a format predate GEOMETRY in the core: the spatial extension's format.
    let geometry_format = if ty.id() == LogicalTypeId::Geometry {
        Some(deserializer.read_property_with_explicit_default(
            99,
            "geometry_format",
            GeometryStorageType::Spatial,
        )?)
    } else {
        None
    };
    let has_validity_mask: bool = deserializer.read_property(100, "has_validity_mask")?;
    let validity = if has_validity_mask {
        let bytes = read_slots(deserializer, 101, "validity", count.div_ceil(64), 8)?;
        let words = bytes.as_chunks::<8>().0;
        ValidityMask::from_words(words.iter().map(|chunk| u64::from_le_bytes(*chunk)).collect())
    } else {
        ValidityMask::all_valid()
    };
    let mut vector = if is_constant_size(ty) {
        read_fixed_size(deserializer, ty, count, &validity)?
    } else {
        match ty.physical_type() {
            PhysicalType::Varchar => read_strings(deserializer, ty, count, &validity, geometry_format)?,
            PhysicalType::Struct => {
                let fields = ty.struct_children().unwrap_or_default();
                let mut children = Vec::with_capacity(fields.len());
                deserializer.read_list_property(103, "children", |d, index| {
                    check_list_index(index, fields.len())?;
                    d.on_object_begin()?;
                    children.push(read_child(d, &fields[index].1, count)?);
                    d.on_object_end()
                })?;
                check_list_count(children.len(), fields.len())?;
                Vector::flat_with_children(ty.clone(), children, count)
            }
            PhysicalType::List => read_lists(deserializer, ty, count, &validity)?,
            PhysicalType::Array => {
                let size = read_size(deserializer, 103, "array_size")?;
                let Some((child_type, _)) = ty
                    .array_child()
                    .filter(|&(_, expected)| expected as usize == size)
                else {
                    return Err(Error::serialization(format!(
                        "Failed to deserialize vector: array size {size} does not match type {ty}"
                    )));
                };
                let elements = size.checked_mul(count).ok_or_else(|| {
                    Error::serialization("Failed to deserialize vector: count out of range")
                })?;
                let child = deserializer
                    .read_object_property(104, "child", |d| read_child(d, child_type, elements))?;
                Vector::flat_with_children(ty.clone(), vec![child], count)
            }
            other => {
                return Err(Error::internal(format!(
                    "Unimplemented variable width type for Vector::Deserialize! ({other:?})"
                )));
            }
        }
    };
    vector.set_validity(validity);
    Ok(vector)
}

fn read_fixed_size(
    deserializer: &mut dyn Deserializer,
    ty: &LogicalType,
    count: usize,
    validity: &ValidityMask,
) -> Result<Vector> {
    let width = ty.physical_type().size();
    let mut vector;
    if count <= STANDARD_VECTOR_SIZE {
        vector = Vector::flat_for_overwrite(ty.clone(), count.max(1));
        deserializer.on_property_begin(102, "data")?;
        deserializer.read_data_into(&mut vector.data_bytes_mut()[..width * count])?;
        deserializer.on_property_end()?;
    } else {
        // Allocated only once the bytes are there.
        let bytes = read_slots(deserializer, 102, "data", count, width)?;
        vector = Vector::flat_for_overwrite(ty.clone(), count);
        vector.data_bytes_mut()[..bytes.len()].copy_from_slice(&bytes);
    }
    if ty.physical_type() == PhysicalType::Bool {
        // The slots of a BOOL hold 0 or 1; NULL rows come with another byte.
        for byte in vector.data_bytes_mut() {
            *byte = u8::from(*byte == 1);
        }
    }
    if let Some(names) = ty.enum_values() {
        if deserializer.is_from_peer() {
            for name in names {
                check_text(name)?;
            }
        }
        check_enum_positions(&vector, count, validity, names.len())?;
    }
    Ok(vector)
}

/// Every position of an ENUM has to name one of its values.
fn check_enum_positions(vector: &Vector, count: usize, validity: &ValidityMask, names: usize) -> Result<()> {
    let position = |row: usize| match vector.logical_type().physical_type() {
        PhysicalType::UInt8 => vector.values::<u8>()[row] as usize,
        PhysicalType::UInt16 => vector.values::<u16>()[row] as usize,
        _ => vector.values::<u32>()[row] as usize,
    };
    if let Some(row) = (0..count).find(|&row| validity.is_valid(row) && position(row) >= names) {
        return Err(Error::serialization(format!(
            "Failed to deserialize vector: ENUM position {} is out of range of its {names} values",
            position(row)
        )));
    }
    Ok(())
}

/// Text of a peer has to be UTF-8, which functions rely on.
fn check_text(bytes: &[u8]) -> Result<&str> {
    std::str::from_utf8(bytes).map_err(|_| invalid_text())
}

/// [`check_text`] of strings of the given lengths that stand one behind the other. To look at all
/// of them at once is faster: each is UTF-8 if the whole is, and none ends within a character.
fn check_texts(bytes: &[u8], lengths: impl Iterator<Item = usize>) -> Result<()> {
    if bytes.is_ascii() {
        return Ok(());
    }
    let text = check_text(bytes)?;
    let mut end = 0usize;
    for length in lengths {
        end = end.saturating_add(length);
        // That the lengths fit is not for this function to say.
        if end < bytes.len() && !text.is_char_boundary(end) {
            return Err(invalid_text());
        }
    }
    Ok(())
}

fn invalid_text() -> Error {
    Error::serialization("Failed to deserialize vector: a string is not valid UTF-8")
}

/// Whether the values of a type are text, and not bytes that are stored like it.
fn is_text(ty: &LogicalType) -> bool {
    matches!(
        ty.id(),
        LogicalTypeId::Varchar | LogicalTypeId::Char | LogicalTypeId::StringLiteral
    )
}

fn read_strings(
    deserializer: &mut dyn Deserializer,
    ty: &LogicalType,
    count: usize,
    validity: &ValidityMask,
    geometry_format: Option<GeometryStorageType>,
) -> Result<Vector> {
    let must_check_text = deserializer.is_from_peer() && is_text(ty);
    // `byte_data_length` (v2.0.0, `optional_idx`): the strings as a blob of lengths and a
    // blob of bytes, else a list. DuckDB writes geometries as a list always.
    let byte_data_length = if geometry_format.is_none() {
        deserializer
            .read_optional::<u64>(107, "byte_data_length")?
            .filter(|&length| length != u64::MAX)
    } else {
        None
    };
    if let Some(length) = byte_data_length {
        let length = usize::try_from(length)
            .map_err(|_| Error::serialization("Failed to deserialize vector: count out of range"))?;
        let lengths = read_u32s(deserializer, 108, "length_data", count)?;
        let bytes = read_slots(deserializer, 109, "byte_data", length, 1)?;
        if must_check_text {
            let valid = lengths
                .iter()
                .enumerate()
                .filter(|&(row, _)| validity.is_valid(row));
            check_texts(&bytes, valid.map(|(_, &size)| size as usize))?;
        }
        let mut vector = Vector::flat(ty.clone(), count.max(1));
        // The strings stay in the buffer they were read into.
        let heap = StringHeap::from_bytes(bytes);
        let slots = vector.values_mut::<StringT>();
        let mut offset = 0usize;
        // The lengths of NULL rows are not used.
        for (row, &size) in lengths
            .iter()
            .enumerate()
            .filter(|&(row, _)| validity.is_valid(row))
        {
            let size = size as usize;
            if size > length - offset {
                return Err(Error::serialization(
                    "Failed to deserialize vector: string lengths exceed the serialized string data",
                ));
            }
            slots[row] = heap.string_at(offset, size);
            offset += size;
        }
        vector.add_heap(heap);
        return Ok(vector);
    }
    let legacy = match geometry_format {
        None | Some(GeometryStorageType::Wkb) => false,
        Some(GeometryStorageType::Spatial) => true,
        Some(_) => {
            return Err(Error::serialization(
                "Unsupported geometry format in vector serialization",
            ));
        }
    };
    let mut strings = Vec::new();
    deserializer.read_list_property(102, "data", |d, index| {
        check_list_index(index, count)?;
        strings.push(d.read_string_bytes()?);
        Ok(())
    })?;
    check_list_count(strings.len(), count)?;
    let mut vector = Vector::flat(ty.clone(), count.max(1));
    for (row, bytes) in strings
        .iter()
        .enumerate()
        .filter(|&(row, _)| validity.is_valid(row))
    {
        if must_check_text {
            check_text(bytes)?;
        }
        let value = if legacy {
            vector.add_string(&geometry::from_spatial(bytes)?)
        } else {
            vector.add_string(bytes)
        };
        vector.values_mut::<StringT>()[row] = value;
    }
    Ok(vector)
}

fn read_lists(
    deserializer: &mut dyn Deserializer,
    ty: &LogicalType,
    count: usize,
    validity: &ValidityMask,
) -> Result<Vector> {
    let list_size = read_size(deserializer, 104, "list_size")?;
    let mut entries = Vec::new();
    deserializer.read_list_property(105, "entries", |d, row| {
        check_list_index(row, count)?;
        d.on_object_begin()?;
        let entry = ListEntry {
            offset: d.read_property(100, "offset")?,
            length: d.read_property(101, "length")?,
        };
        d.on_object_end()?;
        if !validity.is_valid(row) {
            entries.push(ListEntry::default());
            return Ok(());
        }
        if entry
            .offset
            .checked_add(entry.length)
            .is_none_or(|end| end > list_size as u64)
        {
            return Err(Error::serialization(format!(
                "Failed to deserialize vector: list entry is out of range of the child vector of size {list_size}"
            )));
        }
        entries.push(entry);
        Ok(())
    })?;
    check_list_count(entries.len(), count)?;
    let child_type = ty
        .child_type()
        .ok_or_else(|| Error::internal("list type without a child"))?;
    let child = deserializer.read_object_property(106, "child", |d| read_child(d, child_type, list_size))?;
    let mut vector = Vector::flat(ty.clone(), count.max(1));
    vector.values_mut::<ListEntry>()[..count].copy_from_slice(&entries);
    vector.set_list_child(child, list_size);
    Ok(vector)
}

/// `DataChunk::Serialize`.
pub fn serialize_chunk(
    serializer: &mut dyn Serializer,
    chunk: &DataChunk,
    compression: VectorCompression,
) -> Result<()> {
    let count = chunk.len();
    serializer.write_property(100, "rows", &(count as u32))?;
    let columns = chunk.columns();
    serializer.write_list_property(101, "types", columns.len(), |s, index| {
        s.write_object(columns[index].logical_type())
    })?;
    serializer.write_list_property(102, "columns", columns.len(), |s, index| {
        s.write_object_with(|s| serialize_vector(s, &columns[index], count, compression))
    })
}

/// `DataChunk::Deserialize`.
pub fn deserialize_chunk(deserializer: &mut dyn Deserializer) -> Result<DataChunk> {
    deserialize_chunk_of(deserializer, u32::MAX as usize)
}

/// [`deserialize_chunk`] of a chunk of at most `max_rows` rows.
pub fn deserialize_chunk_of(deserializer: &mut dyn Deserializer, max_rows: usize) -> Result<DataChunk> {
    let rows: u32 = deserializer.read_property(100, "rows")?;
    let count = rows as usize;
    if count > max_rows {
        return Err(Error::serialization(format!(
            "Failed to deserialize: a data chunk of {count} rows, expected at most {max_rows}"
        )));
    }
    let mut types: Vec<LogicalType> = Vec::new();
    deserializer.read_list_property(101, "types", |d, _| {
        types.push(d.read_object()?);
        Ok(())
    })?;
    let mut columns = Vec::with_capacity(types.len());
    deserializer.read_list_property(102, "columns", |d, index| {
        check_list_index(index, types.len())?;
        d.on_object_begin()?;
        columns.push(deserialize_vector(d, &types[index], count)?);
        d.on_object_end()
    })?;
    check_list_count(columns.len(), types.len())?;
    Ok(DataChunk::new(columns, count))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use roastedduck_serde::binary::{BinaryDeserializer, BinarySerializer};
    use roastedduck_serde::{SerializationOptions, StorageCompatibility};
    use roastedduck_types::{DictionaryInfo, Value};

    use super::*;

    fn write(chunk: &DataChunk) -> Vec<u8> {
        let mut serializer = BinarySerializer::new(SerializationOptions {
            compatibility: StorageCompatibility::latest(),
            ..SerializationOptions::default()
        });
        serializer.begin();
        serialize_chunk(&mut serializer, chunk, VectorCompression::Compressed).unwrap();
        serializer.end();
        serializer.into_bytes()
    }

    fn read(bytes: &[u8]) -> Result<DataChunk> {
        read_from(BinaryDeserializer::from_peer(bytes))
    }

    fn read_from(mut deserializer: BinaryDeserializer<'_>) -> Result<DataChunk> {
        deserializer.begin()?;
        let chunk = deserialize_chunk_of(&mut deserializer, STANDARD_VECTOR_SIZE)?;
        deserializer.end()?;
        Ok(chunk)
    }

    fn column(values: &[Value]) -> Vector {
        let mut vector = Vector::flat(values[0].logical_type().clone(), values.len());
        for (row, value) in values.iter().enumerate() {
            vector.set_value(row, value).unwrap();
        }
        vector
    }

    /// Every form of vector, 100 rows each.
    fn columns() -> Vec<Vector> {
        let strings: Vec<Value> = (0..4)
            .map(|i| match i {
                2 => Value::null(LogicalType::VARCHAR),
                _ => Value::varchar("a string longer than twelve bytes ".repeat(i)),
            })
            .collect();
        let dictionary = Arc::new(column(&strings));
        let selection = SelectionVector::new((0..100).map(|row| row % 3 + 1).collect::<Vec<u32>>());
        let lists: Vec<Value> = (0..100)
            .map(|i| match i % 7 {
                0 => Value::null(LogicalType::list(LogicalType::INTEGER)),
                n => Value::list(LogicalType::INTEGER, (0..n).map(Value::integer).collect()),
            })
            .collect();
        vec![
            Vector::constant(&Value::varchar("the same in every row")).unwrap(),
            Vector::constant(&lists[3]).unwrap(),
            Vector::constant_null(LogicalType::BOOLEAN),
            Vector::sequence_with_count(LogicalType::BIGINT, 5, -3, 100),
            Vector::storage_dictionary(dictionary, selection, Arc::new(DictionaryInfo::new(4))),
            column(&lists),
            column(
                &(0..100)
                    .map(|i| {
                        if i % 5 == 0 {
                            Value::null(LogicalType::BOOLEAN)
                        } else {
                            Value::boolean(i % 2 == 0)
                        }
                    })
                    .collect::<Vec<_>>(),
            ),
        ]
    }

    #[test]
    fn every_vector_form_survives_the_round_trip() {
        let columns = columns();
        let chunk = DataChunk::new(columns.clone(), 100);
        let result = read(&write(&chunk)).unwrap();
        assert_eq!(result.len(), 100);
        for (index, column) in columns.iter().enumerate() {
            let read = result.column(index);
            assert_eq!(read.kind(), column.kind(), "column {index}");
            for row in 0..100 {
                assert_eq!(
                    read.get_value(row),
                    column.get_value(row),
                    "column {index} row {row}"
                );
            }
        }
    }

    #[test]
    fn a_shredded_variant_survives_the_round_trip() {
        let pool = Vector::constant_null(roastedduck_types::variant::unshredded_type()).flattened(3);
        let tree = column(&[
            Value::integer(4),
            Value::null(LogicalType::INTEGER),
            Value::integer(6),
        ]);
        let variant = from_shredded_columns(pool, tree, 3).unwrap();
        let result = read(&write(&DataChunk::new(vec![variant.clone()], 3))).unwrap();
        assert_eq!(result.column(0).kind(), VectorKind::Shredded);
        for row in 0..3 {
            assert_eq!(result.column(0).get_value(row), variant.get_value(row));
        }
    }

    #[test]
    fn malformed_chunks_are_errors() {
        let bytes = write(&DataChunk::new(columns(), 100));
        for length in 0..bytes.len() {
            assert!(read(&bytes[..length]).is_err(), "truncated to {length} bytes");
        }
        // Any other byte may or may not be an error, but never a panic or a huge allocation.
        for position in 0..bytes.len() {
            for flip in [0x01, 0x80, 0xFF] {
                let mut bytes = bytes.clone();
                bytes[position] ^= flip;
                if let Ok(chunk) = read(&bytes) {
                    for column in chunk.columns() {
                        for row in 0..chunk.len() {
                            column.get_value(row);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn text_of_a_peer_is_utf8() {
        let texts = |texts: &[&[u8]]| {
            let mut vector = Vector::flat(LogicalType::VARCHAR, texts.len());
            for (row, text) in texts.iter().enumerate() {
                let text = vector.add_string(text);
                vector.values_mut::<StringT>()[row] = text;
            }
            write(&DataChunk::new(vec![vector], texts.len()))
        };
        assert!(read(&texts(&[b"plain", "\u{5d0}\u{1f986}".as_bytes(), b""])).is_ok());
        // The halves of a character are no text, though together they are.
        for bad in [&[b"a".as_slice(), b"\xff\xfe"], &[b"\xd7", b"\x90"]] {
            let bytes = texts(bad);
            assert!(
                read(&bytes)
                    .unwrap_err()
                    .raw_message()
                    .contains("not valid UTF-8")
            );
            // A database file was checked when it was written.
            assert!(read_from(BinaryDeserializer::new(&bytes)).is_ok());
        }
        let blob = column(&[Value::blob(b"\xff\xfe")]);
        assert!(read(&write(&DataChunk::new(vec![blob], 1))).is_ok());
        let names = LogicalType::enum_type_bytes(vec![b"\xff".as_slice().into()]);
        let name = Vector::constant_null(names).flattened(1);
        assert!(read(&write(&DataChunk::new(vec![name], 1))).is_err());
    }

    #[test]
    fn null_slots_do_not_leak_memory() {
        let mut vector = column(&[Value::integer(1), Value::integer(0x5EC2E7)]);
        vector.validity_mut().set_invalid(1, 2);
        let bytes = write(&DataChunk::new(vec![vector], 2));
        let secret = 0x5EC2E7_i32.to_le_bytes();
        assert!(!bytes.windows(4).any(|window| window == secret));
    }
}
