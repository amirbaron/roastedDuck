//! The database file format constants and headers (DuckDB's `storage_info.hpp/.cpp`).
//!
//! A database file starts with three 4 KiB header blocks: the main header (magic bytes,
//! version, flags) and two database headers, of which the one with the higher iteration
//! is active. Every header and every block starts with an 8-byte checksum. Blocks start
//! at [`BLOCK_START`].

use roastedduck_common::{Error, ErrorKind, Result};

/// Size of each of the three header blocks (`Storage::FILE_HEADER_SIZE`).
pub const FILE_HEADER_SIZE: usize = 4096;
/// File offset of block 0 (`Storage::BLOCK_START`).
pub const BLOCK_START: u64 = 3 * FILE_HEADER_SIZE as u64;
/// The checksum in front of every block (`Storage::DEFAULT_BLOCK_HEADER_SIZE`).
pub const DEFAULT_BLOCK_HEADER_SIZE: usize = 8;
/// `Storage::DEFAULT_BLOCK_ALLOC_SIZE`.
pub const DEFAULT_BLOCK_ALLOC_SIZE: usize = 262_144;
/// `Storage::MIN_BLOCK_ALLOC_SIZE` / `MAX_BLOCK_ALLOC_SIZE`.
pub const MIN_BLOCK_ALLOC_SIZE: usize = 16_384;
pub const MAX_BLOCK_ALLOC_SIZE: usize = 262_144;
/// The vector size recorded in database headers.
pub const STANDARD_VECTOR_SIZE: u64 = roastedduck_common::STANDARD_VECTOR_SIZE as u64;
/// "No block" in headers and pointers (`INVALID_BLOCK` as an `idx_t`).
pub const INVALID_BLOCK_INDEX: u64 = u64::MAX;

/// The version number of the newest format (`VERSION_NUMBER`: `StorageVersion::V2_0_0`).
pub const VERSION_NUMBER: u64 = 69;
/// The range of version numbers that can be read.
pub const VERSION_NUMBER_LOWER: u64 = 64;
pub const VERSION_NUMBER_UPPER: u64 = 69;
/// `MainHeader::DEPRECATED_VERSION_NUMBER`: files of storage version v2.0.0 and later
/// write it as their main header version and keep their version in the database header.
pub const DEPRECATED_VERSION_NUMBER: u64 = StorageVersion::DEPRECATED.raw();

/// The magic bytes at offset 8 (`MainHeader::MAGIC_BYTES`).
pub const MAGIC_BYTES: &[u8; 4] = b"DUCK";
pub const MAGIC_BYTE_OFFSET: usize = DEFAULT_BLOCK_HEADER_SIZE;
pub const MAX_VERSION_SIZE: usize = 32;
pub const FLAG_COUNT: usize = 4;
pub const ENCRYPTION_METADATA_LEN: usize = 8;
pub const DB_IDENTIFIER_LEN: usize = 16;
pub const CANARY_BYTE_SIZE: usize = 8;
pub const AES_NONCE_LEN: usize = 12;
pub const AES_TAG_LEN: usize = 16;
/// Flag bit 0: the file is encrypted (`MainHeader::ENCRYPTED_DATABASE_FLAG`).
pub const ENCRYPTED_DATABASE_FLAG: u64 = 1;
/// The known plaintext whose encryption the main header of an encrypted file holds, to
/// recognise a wrong key (`MainHeader::CANARY`, "DUCKKEY" with its NUL).
pub const CANARY: &[u8; CANARY_BYTE_SIZE] = b"DUCKKEY\0";

/// The library version and source id written into new files.
pub use roastedduck_common::{LIBRARY_VERSION, SOURCE_ID};
pub use roastedduck_serde::{StorageVersion, duckdb_versions};

/// The error for a file whose storage version cannot be read (`ShowUnsupportedStorageVersionError`).
pub fn unsupported_version_error(version_number: u64) -> Error {
    let versions = duckdb_versions(StorageVersion::from_raw(version_number));
    let version_text = if !versions.is_empty() {
        format!("DuckDB version {versions}")
    } else if version_number > VERSION_NUMBER_UPPER {
        "a newer version of DuckDB".to_owned()
    } else {
        "an older development version of DuckDB".to_owned()
    };
    Error::new(
        ErrorKind::Io,
        format!(
            "Trying to read a database file with storage version number {version_number}, but we can only read \
             storage versions between {VERSION_NUMBER_LOWER} and {VERSION_NUMBER_UPPER}.\nThe database file was \
             created with {version_text}.\n\nNewer DuckDB version might introduce backward incompatible changes \
             (possibly guarded by compatibility settings).\nSee the storage page for migration strategy and more \
             information: https://duckdb.org/internals/storage"
        ),
    )
}

/// A little-endian reader over a header block.
struct HeaderReader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> HeaderReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn read_bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        let end = self.position + N;
        let bytes = self
            .data
            .get(self.position..end)
            .ok_or_else(|| Error::new(ErrorKind::Io, "database header is truncated"))?;
        self.position = end;
        let mut result = [0; N];
        result.copy_from_slice(bytes);
        Ok(result)
    }

    fn read_u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.read_bytes::<8>()?))
    }
}

/// The main header (DuckDB's `MainHeader`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MainHeader {
    pub version_number: u64,
    pub flags: [u64; FLAG_COUNT],
    pub library_git_desc: [u8; MAX_VERSION_SIZE],
    pub library_git_hash: [u8; MAX_VERSION_SIZE],
    pub encryption_metadata: [u8; ENCRYPTION_METADATA_LEN],
    pub db_identifier: [u8; DB_IDENTIFIER_LEN],
    pub encrypted_canary: [u8; CANARY_BYTE_SIZE],
    pub canary_iv: [u8; AES_NONCE_LEN],
    pub canary_tag: [u8; AES_TAG_LEN],
}

/// A fixed-size, zero-padded version string.
fn version_bytes(version: &str) -> [u8; MAX_VERSION_SIZE] {
    let mut result = [0; MAX_VERSION_SIZE];
    let len = version.len().min(MAX_VERSION_SIZE);
    result[..len].copy_from_slice(&version.as_bytes()[..len]);
    result
}

impl MainHeader {
    /// The header of a new file (`ConstructMainHeader`).
    pub fn new(version_number: u64) -> Self {
        Self {
            version_number,
            flags: [0; FLAG_COUNT],
            library_git_desc: version_bytes(LIBRARY_VERSION),
            library_git_hash: version_bytes(SOURCE_ID),
            encryption_metadata: [0; ENCRYPTION_METADATA_LEN],
            db_identifier: [0; DB_IDENTIFIER_LEN],
            encrypted_canary: [0; CANARY_BYTE_SIZE],
            canary_iv: [0; AES_NONCE_LEN],
            canary_tag: [0; AES_TAG_LEN],
        }
    }

    /// Whether flag bit 0 (`MainHeader::ENCRYPTED_DATABASE_FLAG`) is set.
    pub fn is_encrypted(&self) -> bool {
        self.flags[0] & ENCRYPTED_DATABASE_FLAG != 0
    }

    /// `SetEncrypted`.
    pub fn set_encrypted(&mut self) {
        self.flags[0] |= ENCRYPTED_DATABASE_FLAG;
    }

    /// The cipher byte of the encryption metadata (`GetEncryptionCipher`).
    pub fn encryption_cipher(&self) -> u8 {
        self.encryption_metadata[2]
    }

    /// The encryption version byte of the encryption metadata (`GetEncryptionVersion`).
    pub fn encryption_version(&self) -> u8 {
        self.encryption_metadata[3]
    }

    /// `MainHeader::Write`: the bytes after the block header. From v2.0.0 on the version
    /// number is deprecated and written as 999.
    pub fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(MAGIC_BYTES);
        let version_number = if StorageVersion::from_raw(self.version_number) >= StorageVersion::V2_0_0 {
            DEPRECATED_VERSION_NUMBER
        } else {
            self.version_number
        };
        out.extend_from_slice(&version_number.to_le_bytes());
        for flag in self.flags {
            out.extend_from_slice(&flag.to_le_bytes());
        }
        out.extend_from_slice(&self.library_git_desc);
        out.extend_from_slice(&self.library_git_hash);
        out.extend_from_slice(&self.encryption_metadata);
        out.extend_from_slice(&self.db_identifier);
        out.extend_from_slice(&self.encrypted_canary);
        out.extend_from_slice(&self.canary_iv);
        out.extend_from_slice(&self.canary_tag);
    }

    /// `MainHeader::Read`, checking the magic bytes and the version.
    pub fn read(data: &[u8]) -> Result<Self> {
        let mut reader = HeaderReader::new(data);
        if &reader.read_bytes::<4>()? != MAGIC_BYTES {
            return Err(Error::new(
                ErrorKind::Io,
                "The file is not a valid DuckDB database file!",
            ));
        }
        let version_number = reader.read_u64()?;
        // A deprecated version number: the database header holds the version.
        if version_number != DEPRECATED_VERSION_NUMBER
            && !(VERSION_NUMBER_LOWER..=VERSION_NUMBER_UPPER).contains(&version_number)
        {
            return Err(unsupported_version_error(version_number));
        }
        let mut flags = [0; FLAG_COUNT];
        for flag in &mut flags {
            *flag = reader.read_u64()?;
        }
        Ok(Self {
            version_number,
            flags,
            library_git_desc: reader.read_bytes()?,
            library_git_hash: reader.read_bytes()?,
            encryption_metadata: reader.read_bytes()?,
            db_identifier: reader.read_bytes()?,
            encrypted_canary: reader.read_bytes()?,
            canary_iv: reader.read_bytes()?,
            canary_tag: reader.read_bytes()?,
        })
    }
}

/// One of the two database headers (DuckDB's `DatabaseHeader`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DatabaseHeader {
    /// Incremented by every checkpoint; the higher one is active.
    pub iteration: u64,
    /// The metadata pointer of the catalog, or [`INVALID_BLOCK_INDEX`].
    pub meta_block: u64,
    /// The metadata pointer of the free list, or [`INVALID_BLOCK_INDEX`].
    pub free_list: u64,
    /// The number of blocks in the file.
    pub block_count: u64,
    pub block_alloc_size: u64,
    pub vector_size: u64,
    /// The storage version the file is written for (`storage_compatibility`).
    pub storage_compatibility: StorageVersion,
}

impl DatabaseHeader {
    /// `DatabaseHeader::Write`: before v2.0.0 the version is recorded as its
    /// serialization version, from v2.0.0 on as the storage version itself.
    pub fn write(&self, out: &mut Vec<u8>) {
        let version = if self.storage_compatibility < StorageVersion::V2_0_0 {
            self.storage_compatibility
                .version_string()
                .map_or(roastedduck_serde::SERIALIZATION_VERSION_INVALID, |name| {
                    roastedduck_serde::serialization_version_deprecated(name)
                })
        } else {
            self.storage_compatibility.raw()
        };
        for value in [
            self.iteration,
            self.meta_block,
            self.free_list,
            self.block_count,
            self.block_alloc_size,
            self.vector_size,
            version,
        ] {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }

    /// `DatabaseHeader::Read`.
    pub fn read(main_header: &MainHeader, data: &[u8]) -> Result<Self> {
        let mut reader = HeaderReader::new(data);
        let iteration = reader.read_u64()?;
        let meta_block = reader.read_u64()?;
        let free_list = reader.read_u64()?;
        let block_count = reader.read_u64()?;
        let mut block_alloc_size = reader.read_u64()?;
        if block_alloc_size == 0 {
            block_alloc_size = DEFAULT_BLOCK_ALLOC_SIZE as u64;
        }
        let mut vector_size = reader.read_u64()?;
        if vector_size == 0 {
            vector_size = STANDARD_VECTOR_SIZE;
        }
        if vector_size != STANDARD_VECTOR_SIZE {
            return Err(Error::new(
                ErrorKind::Io,
                format!(
                    "Cannot read database file: DuckDB's compiled vector size is {STANDARD_VECTOR_SIZE} bytes, but \
                     the file has a vector size of {vector_size} bytes."
                ),
            ));
        }
        let read_version = reader.read_u64()?;
        let storage_compatibility =
            storage_version_in_database_header(main_header.version_number, read_version)?;
        Ok(Self {
            iteration,
            meta_block,
            free_list,
            block_count,
            block_alloc_size,
            vector_size,
            storage_compatibility,
        })
    }
}

/// The storage version a database header records (`SetStorageVersionInDatabaseHeader`):
/// from v2.0.0 on the storage version itself; before, the serialization version, or 0
/// (or, by mistake in some old releases, 64) in files of version 64.
fn storage_version_in_database_header(main_version: u64, read_version: u64) -> Result<StorageVersion> {
    if main_version == DEPRECATED_VERSION_NUMBER || read_version >= StorageVersion::V2_0_0.raw() {
        if read_version == StorageVersion::V2_0_0.raw() {
            return Ok(StorageVersion::V2_0_0);
        }
        if read_version > VERSION_NUMBER_UPPER {
            return Err(unsupported_version_error(read_version));
        }
        return Err(Error::invalid_input(format!(
            "Unsupported Storage Version '{read_version}' in the database header!"
        )));
    }
    // The `SerializationVersionDeprecated` numbers of the releases that changed the format.
    Ok(match read_version {
        0 | 1 | 2 | 3 | 64 => StorageVersion::V0_10_2,
        4 => StorageVersion::V1_2_0,
        5 => StorageVersion::V1_3_0,
        6 => StorageVersion::V1_4_0,
        7 => StorageVersion::V1_5_0,
        _ => {
            return Err(Error::invalid_input(format!(
                "Deprecated Serialization Version '{read_version}' is not found!"
            )));
        }
    })
}

/// DuckDB's block checksum (`Checksum(uint8_t *, size_t)`): 64-bit words are mixed with a
/// multiplication, the remainder with a murmur-style hash.
pub fn checksum(buffer: &[u8]) -> u64 {
    let mut result: u64 = 5381;
    let words = buffer.len() / 8;
    for i in 0..words {
        let mut word = [0u8; 8];
        word.copy_from_slice(&buffer[i * 8..i * 8 + 8]);
        result ^= u64::from_le_bytes(word).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    }
    if buffer.len() > words * 8 {
        result ^= checksum_remainder(&buffer[words * 8..]);
    }
    result
}

/// `ChecksumRemainder` (robin-hood-hashing's `hash_bytes`).
fn checksum_remainder(data: &[u8]) -> u64 {
    const M: u64 = 0xc6a4_a793_5bd1_e995;
    const SEED: u64 = 0xe17a_1465;
    const R: u32 = 47;
    let mut h = SEED ^ (data.len() as u64).wrapping_mul(M);
    let blocks = data.len() / 8;
    for i in 0..blocks {
        let mut word = [0u8; 8];
        word.copy_from_slice(&data[i * 8..i * 8 + 8]);
        let mut k = u64::from_le_bytes(word);
        k = k.wrapping_mul(M);
        k ^= k >> R;
        k = k.wrapping_mul(M);
        h ^= k;
        h = h.wrapping_mul(M);
    }
    let tail = &data[blocks * 8..];
    if !tail.is_empty() {
        for (i, &byte) in tail.iter().enumerate().rev() {
            h ^= u64::from(byte) << (8 * i);
        }
        h = h.wrapping_mul(M);
    }
    h ^= h >> R;
    h = h.wrapping_mul(M);
    h ^= h >> R;
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_error_names_the_releases() {
        assert_eq!(duckdb_versions(StorageVersion::from_raw(27)), "v0.3.1");
        assert_eq!(
            duckdb_versions(StorageVersion::from_raw(33)),
            "v0.3.3, v0.3.4, v0.3.5 or v0.4.0"
        );
        let message = unsupported_version_error(27).to_string();
        assert!(message.starts_with(
            "IO Error: Trying to read a database file with storage version number 27, but we can only read storage versions between 64 and 69.\nThe database file was created with DuckDB version v0.3.1."
        ));
        assert!(
            unsupported_version_error(70)
                .to_string()
                .contains("created with a newer version of DuckDB.")
        );
    }

    /// The checksums of the headers of an empty database: the main header as DuckDB 1.5.6
    /// wrote it with version 64, the database header as DuckDB 2.0.1 writes it (into a
    /// cleared buffer, with storage version 69).
    #[test]
    fn checksums_match_duckdb() {
        let mut main = MainHeader::new(64);
        main.library_git_desc = version_bytes("v0.0.1");
        main.library_git_hash = version_bytes("982c372");
        let mut main_bytes = Vec::new();
        main.write(&mut main_bytes);
        main_bytes.resize(FILE_HEADER_SIZE - DEFAULT_BLOCK_HEADER_SIZE, 0);
        assert_eq!(checksum(&main_bytes), 0x9254_a4fa_3371_55c4);
        let header = DatabaseHeader {
            iteration: 0,
            meta_block: INVALID_BLOCK_INDEX,
            free_list: INVALID_BLOCK_INDEX,
            block_count: 0,
            block_alloc_size: DEFAULT_BLOCK_ALLOC_SIZE as u64,
            vector_size: STANDARD_VECTOR_SIZE,
            storage_compatibility: StorageVersion::V2_0_0,
        };
        let mut header_bytes = Vec::new();
        header.write(&mut header_bytes);
        header_bytes.resize(FILE_HEADER_SIZE - DEFAULT_BLOCK_HEADER_SIZE, 0);
        assert_eq!(checksum(&header_bytes), 0x4d44_5b1c_7878_37d8);
        assert_eq!(checksum_remainder(&[1, 2, 3]), checksum(&[1, 2, 3]) ^ 0x1505);
    }

    #[test]
    fn database_headers_round_trip() {
        // From v2.0.0 on the main header version is deprecated.
        let main = MainHeader::new(VERSION_NUMBER);
        let mut bytes = Vec::new();
        main.write(&mut bytes);
        let read = MainHeader::read(&bytes).unwrap();
        assert_eq!(read.version_number, DEPRECATED_VERSION_NUMBER);
        for (version, written) in [
            (StorageVersion::V2_0_0, 69),
            (StorageVersion::V1_5_0, 7),
            (StorageVersion::V1_4_0, 6),
            (StorageVersion::V1_2_0, 4),
            (StorageVersion::V0_10_2, 1),
        ] {
            let header = DatabaseHeader {
                iteration: 3,
                meta_block: 7,
                free_list: INVALID_BLOCK_INDEX,
                block_count: 9,
                block_alloc_size: DEFAULT_BLOCK_ALLOC_SIZE as u64,
                vector_size: STANDARD_VECTOR_SIZE,
                storage_compatibility: version,
            };
            let mut bytes = Vec::new();
            header.write(&mut bytes);
            assert_eq!(bytes[48..56], u64::to_le_bytes(written));
            let main = if version >= StorageVersion::V2_0_0 {
                &read
            } else {
                &main
            };
            assert_eq!(DatabaseHeader::read(main, &bytes).unwrap(), header);
        }
    }

    #[test]
    fn database_header_versions_follow_storage_info() {
        assert_eq!(
            storage_version_in_database_header(64, 0).unwrap(),
            StorageVersion::V0_10_2
        );
        assert_eq!(
            storage_version_in_database_header(65, 64).unwrap(),
            StorageVersion::V0_10_2
        );
        assert_eq!(
            storage_version_in_database_header(65, 3).unwrap(),
            StorageVersion::V0_10_2
        );
        assert_eq!(
            storage_version_in_database_header(68, 7).unwrap(),
            StorageVersion::V1_5_0
        );
        assert_eq!(
            storage_version_in_database_header(999, 69).unwrap(),
            StorageVersion::V2_0_0
        );
        assert_eq!(
            storage_version_in_database_header(68, 8)
                .unwrap_err()
                .raw_message(),
            "Deprecated Serialization Version '8' is not found!"
        );
        assert_eq!(
            storage_version_in_database_header(999, 7)
                .unwrap_err()
                .raw_message(),
            "Unsupported Storage Version '7' in the database header!"
        );
        assert!(
            storage_version_in_database_header(999, 70)
                .unwrap_err()
                .raw_message()
                .starts_with("Trying to read a database file with storage version number 70")
        );
    }
}
