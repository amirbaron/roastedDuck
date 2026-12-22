//! The compression of the data blocks of an Avro file.

use std::borrow::Cow;
use std::io::{Read, Write};

use roastedduck_common::{Error, Result};

/// The most bytes one block may decompress to.
const MAX_BLOCK: u64 = 1 << 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Codec {
    Null,
    Deflate,
    Snappy,
    Lzma,
    Zstandard,
    Bzip2,
}

fn failed(message: &str) -> Error {
    Error::invalid_input(message.to_owned())
}

impl Codec {
    pub(super) fn parse(name: &[u8]) -> Option<Self> {
        Some(match name {
            b"null" => Self::Null,
            b"deflate" => Self::Deflate,
            b"snappy" => Self::Snappy,
            b"lzma" => Self::Lzma,
            b"zstandard" => Self::Zstandard,
            b"bzip2" => Self::Bzip2,
            _ => return None,
        })
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Deflate => "deflate",
            Self::Snappy => "snappy",
            Self::Lzma => "lzma",
            Self::Zstandard => "zstandard",
            Self::Bzip2 => "bzip2",
        }
    }

    /// `avro_codec_decode`.
    pub(super) fn decompress(self, block: &[u8]) -> Result<Cow<'_, [u8]>> {
        if self == Self::Null || block.is_empty() {
            return Ok(Cow::Borrowed(block));
        }
        let read = |reader: &mut dyn Read, message: &str| {
            let mut out = Vec::with_capacity(block.len().saturating_mul(4));
            match reader.take(MAX_BLOCK + 1).read_to_end(&mut out) {
                Ok(_) if out.len() as u64 <= MAX_BLOCK => Ok(out),
                Ok(_) => Err(failed("The decompressed Avro block is too large")),
                Err(_) => Err(failed(message)),
            }
        };
        Ok(Cow::Owned(match self {
            Self::Null => block.to_vec(),
            Self::Deflate => read(
                &mut flate2::read::DeflateDecoder::new(block),
                "Error decompressing block with deflate, possible data error",
            )?,
            Self::Snappy => snappy(block)?,
            // The stream has no header; the library uses the default dictionary of 8 MiB.
            Self::Lzma => read(
                &mut lzma_rust2::Lzma2Reader::new(block, LZMA_DICTIONARY, None),
                "Error in lzma decoder",
            )?,
            Self::Zstandard => read(
                &mut roastedduck_zstd::StreamDecoder::new(block),
                "Error uncompressing block with zstandard",
            )?,
            Self::Bzip2 => read(
                &mut bzip2::read::BzDecoder::new(block),
                "Error uncompressing block with bzip2",
            )?,
        }))
    }

    /// `avro_codec_encode`.
    pub(super) fn compress(self, data: &[u8]) -> Result<Cow<'_, [u8]>> {
        let finish = |result: std::io::Result<Vec<u8>>| {
            result.map_err(|error| failed(&format!("Error compressing block with {}: {error}", self.name())))
        };
        Ok(Cow::Owned(match self {
            Self::Null => return Ok(Cow::Borrowed(data)),
            Self::Deflate => {
                let out = Vec::with_capacity(data.len() / 2);
                let mut encoder = flate2::write::DeflateEncoder::new(out, flate2::Compression::best());
                finish(encoder.write_all(data).and_then(|()| encoder.finish()))?
            }
            Self::Snappy => {
                let mut out = snap::raw::Encoder::new()
                    .compress_vec(data)
                    .map_err(|_| failed("Error compressing block with Snappy"))?;
                out.extend_from_slice(&crc32fast::hash(data).to_be_bytes());
                out
            }
            Self::Lzma => {
                let mut options = lzma_rust2::Lzma2Options::with_preset(6);
                // Nothing in the block is further back than its start.
                options.lzma_options.dict_size = u32::try_from(data.len()).map_or(LZMA_DICTIONARY, |size| {
                    size.clamp(LZMA_SMALLEST_DICTIONARY, LZMA_DICTIONARY)
                });
                let mut encoder = lzma_rust2::Lzma2Writer::new(Vec::new(), options);
                finish(encoder.write_all(data).and_then(|()| encoder.finish()))?
            }
            Self::Zstandard => roastedduck_zstd::compress(data, roastedduck_zstd::DEFAULT_LEVEL),
            Self::Bzip2 => {
                let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
                finish(encoder.write_all(data).and_then(|()| encoder.finish()))?
            }
        }))
    }
}

const LZMA_DICTIONARY: u32 = 8 << 20;
const LZMA_SMALLEST_DICTIONARY: u32 = 4096;

/// Raw Snappy data followed by the big-endian CRC-32 of the uncompressed data.
fn snappy(block: &[u8]) -> Result<Vec<u8>> {
    let corrupt = |_| failed("Error uncompressing block with Snappy");
    let (data, checksum) = block
        .split_last_chunk::<4>()
        .ok_or_else(|| failed("Uncompressed length error in snappy"))?;
    let size = snap::raw::decompress_len(data).map_err(|_| failed("Uncompressed length error in snappy"))?;
    // Snappy copies at most 64 bytes per 3 bytes of input.
    if size / 32 > data.len() {
        return Err(failed("Uncompressed length error in snappy"));
    }
    let out = snap::raw::Decoder::new().decompress_vec(data).map_err(corrupt)?;
    if crc32fast::hash(&out).to_be_bytes() != *checksum {
        return Err(failed("CRC32 check failure uncompressing block with Snappy"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::Codec;

    const CODECS: [Codec; 6] = [
        Codec::Null,
        Codec::Deflate,
        Codec::Snappy,
        Codec::Lzma,
        Codec::Zstandard,
        Codec::Bzip2,
    ];

    #[test]
    fn restores_blocks() {
        let mut noise = 1u32;
        let random: Vec<u8> = (0..100_000)
            .map(|_| {
                noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (noise >> 24) as u8
            })
            .collect();
        for codec in CODECS {
            assert_eq!(Codec::parse(codec.name().as_bytes()), Some(codec));
            for data in [&b""[..], b"a", &[7; 300_000], &random] {
                let block = codec.compress(data).unwrap();
                assert_eq!(codec.decompress(&block).unwrap(), data, "{codec:?}");
            }
        }
    }

    #[test]
    fn rejects_damaged_blocks() {
        let data = b"some text, some more text, and some text again".repeat(50);
        for codec in &CODECS[1..] {
            let block = codec.compress(&data).unwrap();
            let truncated = codec.decompress(&block[..block.len() / 2]);
            assert!(
                truncated.is_err() || truncated.is_ok_and(|out| out != data),
                "{codec:?}"
            );
            for position in 0..block.len() {
                let mut damaged = block.to_vec();
                damaged[position] ^= 0x55;
                let _ = codec.decompress(&damaged);
            }
        }
    }
}
