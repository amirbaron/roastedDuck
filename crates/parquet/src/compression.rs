//! Page compression codecs (`ColumnReader::DecompressInternal` and the writer's
//! `ColumnWriter::CompressPage`), all in pure Rust: snappy (our own decoder, `snap` to compress), gzip (`miniz_oxide`
//! through `flate2`), zstd (`roastedduck-zstd`), LZ4 raw blocks (`lz4_flex`) and brotli (`brotli`).

use std::io::Write as _;

use roastedduck_common::{Error, ErrorKind, Result};

use crate::thrift::CompressionCodec;

/// The fixed part of a gzip member header (`GZIP_HEADER_MINSIZE`).
const GZIP_HEADER_MINSIZE: usize = 10;
/// The CRC32 and size trailer of a gzip member (`GZIP_FOOTER_SIZE`).
const GZIP_FOOTER_SIZE: usize = 8;
/// Header flags miniz does not handle (`GZIP_FLAG_UNSUPPORTED`): FHCRC, FEXTRA, FNAME,
/// FCOMMENT and the reserved bits.
const GZIP_FLAG_UNSUPPORTED: u8 = 0x1 | 0x2 | 0x4 | 0x10 | 0xe0;

/// A `std::runtime_error` of the C++ code, reported as an `Invalid Error`.
fn runtime_error(message: impl Into<roastedduck_common::ByteString>) -> Error {
    Error::new_bytes(ErrorKind::Invalid, message.into())
}

fn read_failure(file_name: &[u8], what: impl AsRef<[u8]>) -> Error {
    let what = what.as_ref();
    Error::invalid_input(roastedduck_common::byte_format!(
        "Failed to read file \"{file_name}\": {what}"
    ))
}

fn data_corruption(file_name: &[u8], what: impl AsRef<[u8]>) -> Error {
    let what = what.as_ref();
    Error::new_bytes(
        ErrorKind::DataCorruption,
        roastedduck_common::byte_format!("Failed to read file \"{file_name}\": {what}"),
    )
}

/// `TryDecompressLZ4Hadoop`: Hadoop framing stores a big-endian uncompressed block size,
/// followed by one or more chunks, each prefixed by its big-endian compressed size.
fn try_decompress_lz4_hadoop(mut src: &[u8], mut dst: &mut [u8]) -> bool {
    fn take_u32(src: &mut &[u8]) -> Option<u32> {
        let (head, rest) = src.split_first_chunk::<4>()?;
        *src = rest;
        Some(u32::from_be_bytes(*head))
    }
    while !src.is_empty() {
        let Some(block_size) = take_u32(&mut src) else {
            return false;
        };
        let block_size = block_size as usize;
        if block_size > dst.len() {
            return false;
        }
        if block_size == 0 {
            // Hadoop uses a zero-sized block to terminate an empty stream.
            return src.is_empty() && dst.is_empty();
        }
        let mut remaining = block_size;
        while remaining > 0 {
            let Some(compressed_size) = take_u32(&mut src) else {
                return false;
            };
            let compressed_size = compressed_size as usize;
            if compressed_size == 0 || compressed_size > src.len() {
                return false;
            }
            let decompressed = match lz4_flex::block::decompress_into(&src[..compressed_size], &mut dst[..remaining]) {
                Ok(written) if written > 0 => written,
                _ => return false,
            };
            src = &src[compressed_size..];
            dst = &mut std::mem::take(&mut dst)[decompressed..];
            remaining -= decompressed;
        }
    }
    dst.is_empty()
}

/// Decompresses `src` into `dst`, which has exactly the page's uncompressed size.
pub fn decompress(codec: CompressionCodec, src: &[u8], dst: &mut [u8], file_name: &[u8]) -> Result<()> {
    match codec {
        CompressionCodec::UNCOMPRESSED => Err(Error::internal("Parquet data unexpectedly uncompressed")),
        CompressionCodec::GZIP => {
            let remaining = gzip_decompress(src, dst)?;
            if remaining != 0 {
                return Err(data_corruption(
                    file_name,
                    format!(
                        "GZIP uncompressed data size mismatch (expected {}, actual: {})",
                        dst.len(),
                        dst.len() - remaining
                    ),
                ));
            }
            Ok(())
        }
        CompressionCodec::LZ4 | CompressionCodec::LZ4_RAW => {
            if codec == CompressionCodec::LZ4 && try_decompress_lz4_hadoop(src, dst) {
                return Ok(());
            }
            // Early parquet-cpp writers used raw LZ4 under the legacy codec identifier.
            let written = lz4_flex::block::decompress_into(src, dst)
                .map_err(|_| read_failure(file_name, "LZ4 decompression failure"))?;
            if written != dst.len() {
                return Err(read_failure(file_name, "LZ4 decompression failure"));
            }
            Ok(())
        }
        CompressionCodec::SNAPPY => crate::snappy::decompress(src, dst).map_err(|error| match error {
            crate::snappy::SnappyError::LengthMismatch => read_failure(
                file_name,
                "Snappy decompression failure: Uncompressed data size mismatch",
            ),
            crate::snappy::SnappyError::Corrupt => read_failure(file_name, "Snappy decompression failure"),
        }),
        CompressionCodec::ZSTD => {
            let failure = || read_failure(file_name, "ZSTD Decompression failure");
            let written = roastedduck_zstd::decompress(dst, src).map_err(|_| failure())?;
            if written != dst.len() {
                return Err(failure());
            }
            Ok(())
        }
        CompressionCodec::BROTLI => {
            // `BrotliDecoderDecompressStream` over the whole page at once.
            let alloc = brotli::enc::StandardAlloc::default;
            let mut state = brotli::BrotliState::new(alloc(), alloc(), alloc());
            let (mut available_in, mut input_offset) = (src.len(), 0);
            let (mut available_out, mut output_offset, mut total_out) = (dst.len(), 0, 0);
            let result = brotli::BrotliDecompressStream(
                &mut available_in,
                &mut input_offset,
                src,
                &mut available_out,
                &mut output_offset,
                dst,
                &mut total_out,
                &mut state,
            );
            if !matches!(result, brotli::BrotliResult::ResultSuccess) {
                return Err(read_failure(file_name, "Brotli Decompression failure"));
            }
            if total_out != dst.len() {
                return Err(data_corruption(
                    file_name,
                    format!(
                        "Brotli uncompressed data size mismatch (expected {}, actual: {total_out})",
                        dst.len()
                    ),
                ));
            }
            Ok(())
        }
        _ => {
            let name = codec.name().map_or_else(|| codec.0.to_string(), str::to_owned);
            Err(read_failure(
                file_name,
                &roastedduck_common::byte_format!(
                    "Unsupported compression codec \"{name}\". Supported options are uncompressed, brotli, gzip, lz4, lz4_raw, snappy or zstd"
                ),
            ))
        }
    }
}

/// `MiniZStream::Decompress`: a sequence of gzip members, each inflated into the output;
/// returns how many bytes of `dst` no member produced.
fn gzip_decompress(mut src: &[u8], dst: &mut [u8]) -> Result<usize> {
    let mut out_position = 0;
    while !src.is_empty() {
        if src.len() < GZIP_HEADER_MINSIZE {
            return Err(runtime_error(
                "Failed to decompress GZIP block: compressed size is less than gzip header size",
            ));
        }
        if src[0] != 0x1f || src[1] != 0x8b || src[2] != 8 || src[3] & GZIP_FLAG_UNSUPPORTED != 0 {
            return Err(runtime_error("Input is invalid/unsupported GZIP stream"));
        }
        src = &src[GZIP_HEADER_MINSIZE..];
        let mut inflater = flate2::Decompress::new(false);
        let status = inflater
            .decompress(src, &mut dst[out_position..], flate2::FlushDecompress::Finish)
            .map_err(|_| runtime_error("Failed to decompress GZIP block"))?;
        if !matches!(status, flate2::Status::Ok | flate2::Status::StreamEnd) {
            return Err(runtime_error("Failed to decompress GZIP block"));
        }
        let consumed = usize::try_from(inflater.total_in()).unwrap_or(usize::MAX);
        let produced = usize::try_from(inflater.total_out()).unwrap_or(usize::MAX);
        if consumed > src.len() || src.len() - consumed < GZIP_FOOTER_SIZE {
            return Err(runtime_error(
                "Failed to decompress GZIP block: incomplete GZIP member footer",
            ));
        }
        src = &src[consumed + GZIP_FOOTER_SIZE..];
        out_position = (out_position + produced).min(dst.len());
    }
    Ok(dst.len() - out_position)
}

/// Compresses a page with `codec` (`level` applies to zstd), appending to `out`.
pub fn compress(codec: CompressionCodec, src: &[u8], level: i64, out: &mut Vec<u8>) -> Result<()> {
    match codec {
        CompressionCodec::UNCOMPRESSED => out.extend_from_slice(src),
        CompressionCodec::SNAPPY => crate::snappy::compress(src, out),
        CompressionCodec::GZIP => {
            // `MiniZStream::Compress`: a minimal gzip member at miniz's default level.
            let mut encoder = flate2::write::GzEncoder::new(std::mem::take(out), flate2::Compression::new(6));
            encoder.write_all(src).map_err(|error| {
                Error::internal(roastedduck_common::byte_format!(
                    "gzip compression failed: {error}"
                ))
            })?;
            *out = encoder.finish().map_err(|error| {
                Error::internal(roastedduck_common::byte_format!(
                    "gzip compression failed: {error}"
                ))
            })?;
        }
        CompressionCodec::ZSTD => {
            // `ZSTD_compress` at the writer's level.
            let level = level.clamp(
                i64::from(roastedduck_zstd::MIN_LEVEL),
                i64::from(roastedduck_zstd::MAX_LEVEL),
            ) as i32;
            roastedduck_zstd::Compressor::new(level).compress_into(out, src);
        }
        CompressionCodec::LZ4_RAW => crate::lz4::compress(src, out),
        CompressionCodec::BROTLI => brotli_compress(src, out)?,
        _ => {
            return Err(Error::internal(roastedduck_common::byte_format!(
                "Unsupported codec for Parquet Writer: {}",
                codec.0
            )));
        }
    }
    Ok(())
}

/// `BrotliEncoderCompress(BROTLI_DEFAULT_QUALITY, BROTLI_DEFAULT_WINDOW,
/// BROTLI_DEFAULT_MODE, ...)`: one-shot compression with the input size as hint, which
/// shapes the output like DuckDB's.
fn brotli_compress(src: &[u8], out: &mut Vec<u8>) -> Result<()> {
    use brotli::enc::encode::{
        BrotliEncoderDestroyInstance, BrotliEncoderMaxCompressedSize, BrotliEncoderOperation,
        BrotliEncoderParameter, BrotliEncoderStateStruct,
    };
    let failure = || Error::internal("brotli compression failed");
    let mut state = BrotliEncoderStateStruct::new(brotli::enc::StandardAlloc::default());
    state.set_parameter(BrotliEncoderParameter::BROTLI_PARAM_QUALITY, 11);
    state.set_parameter(BrotliEncoderParameter::BROTLI_PARAM_LGWIN, 22);
    state.set_parameter(BrotliEncoderParameter::BROTLI_PARAM_MODE, 0);
    state.set_parameter(
        BrotliEncoderParameter::BROTLI_PARAM_SIZE_HINT,
        u32::try_from(src.len()).unwrap_or(u32::MAX),
    );
    let start = out.len();
    let capacity = BrotliEncoderMaxCompressedSize(src.len()).max(src.len() + 1024);
    out.resize(start + capacity, 0);
    let mut available_in = src.len();
    let mut in_offset = 0;
    let mut available_out = capacity;
    let mut out_offset = 0;
    let mut total_out = Some(0);
    let ok = state.compress_stream(
        BrotliEncoderOperation::BROTLI_OPERATION_FINISH,
        &mut available_in,
        src,
        &mut in_offset,
        &mut available_out,
        &mut out[start..],
        &mut out_offset,
        &mut total_out,
        &mut |_, _, _, _| (),
    );
    let finished = state.is_finished();
    BrotliEncoderDestroyInstance(&mut state);
    if !ok || !finished {
        return Err(failure());
    }
    out.truncate(start + out_offset);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codecs_round_trip() {
        let data: Vec<u8> = (0..10_000u32).flat_map(|i| (i % 97).to_le_bytes()).collect();
        for codec in [
            CompressionCodec::SNAPPY,
            CompressionCodec::GZIP,
            CompressionCodec::ZSTD,
            CompressionCodec::LZ4_RAW,
            CompressionCodec::BROTLI,
        ] {
            let mut compressed = Vec::new();
            compress(codec, &data, 3, &mut compressed).unwrap();
            let mut output = vec![0; data.len()];
            decompress(codec, &compressed, &mut output, b"f").unwrap();
            assert_eq!(output, data, "{codec:?}");
        }
    }

    #[test]
    fn concatenated_gzip_members() {
        let mut compressed = Vec::new();
        compress(CompressionCodec::GZIP, b"hello ", 0, &mut compressed).unwrap();
        let mut second = Vec::new();
        compress(CompressionCodec::GZIP, b"world", 0, &mut second).unwrap();
        compressed.extend(second);
        let mut output = vec![0; 11];
        decompress(CompressionCodec::GZIP, &compressed, &mut output, b"f").unwrap();
        assert_eq!(&output, b"hello world");
    }
}
