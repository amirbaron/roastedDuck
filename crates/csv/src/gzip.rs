//! Streaming gzip members shared by CSV and JSON. Use a single-member
//! decoder so that optional fields on later headers are checked before
//! the decoder allocates space for them.

use std::io::{self, BufRead, BufReader, Chain, Cursor, Read};

use flate2::bufread::GzDecoder;
use roastedduck_common::{Error, ErrorKind};

const MAX_HEADER: usize = 1 << 15;
// DuckDB starts counting the next member at the previous eight-byte trailer.
const LIMIT: usize = MAX_HEADER - 8;

type Member<R> = GzDecoder<Chain<Cursor<Vec<u8>>, BufReader<R>>>;

#[derive(Debug)]
pub struct Members<R> {
    decoder: Option<Member<R>>,
}

impl<R: Read> Members<R> {
    pub fn new(reader: R) -> Self {
        // The first header follows the normal open-time validation path.
        let stream = Cursor::new(Vec::new()).chain(BufReader::new(reader));
        Self {
            decoder: Some(GzDecoder::new(stream)),
        }
    }
}

fn oversized(field: &str) -> io::Error {
    io::Error::other(Error::new(
        ErrorKind::DataCorruption,
        format!("{field} resulting in GZIP header larger than defined maximum ({MAX_HEADER})"),
    ))
}

fn next_header(input: &mut impl BufRead) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; 10];
    input.read_exact(&mut bytes)?;
    let flags = bytes[3];
    super::buffer::verify_gzip_header(&mut bytes.as_slice(), b"").map_err(io::Error::other)?;
    if flags & 4 != 0 {
        let mut length = [0; 2];
        input.read_exact(&mut length)?;
        bytes.extend_from_slice(&length);
        let start = bytes.len();
        let end = start + usize::from(u16::from_le_bytes(length));
        if end >= LIMIT {
            return Err(oversized("Extra field"));
        }
        bytes.resize(end, 0);
        input.read_exact(&mut bytes[start..])?;
    }
    if flags & 8 != 0 {
        let remaining = LIMIT - bytes.len();
        let read = input.take(remaining as u64).read_until(0, &mut bytes)?;
        if read >= remaining {
            return Err(oversized("Filename"));
        }
        if read == 0 || bytes.last() != Some(&0) {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(bytes)
}

impl<R: Read> Read for Members<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        while let Some(decoder) = &mut self.decoder {
            let count = decoder.read(output)?;
            if count != 0 {
                return Ok(count);
            }
            let Some(done) = self.decoder.take() else { break };
            let (_, mut input) = done.into_inner().into_inner();
            if input.fill_buf()?.is_empty() {
                break;
            }
            let header = next_header(&mut input)?;
            self.decoder = Some(GzDecoder::new(Cursor::new(header).chain(input)));
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn member(data: &[u8]) -> io::Result<Vec<u8>> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(data)?;
        encoder.finish()
    }

    #[test]
    fn concatenated_members_with_split_optional_fields() -> io::Result<()> {
        let mut bytes = member(b"i\n")?;
        bytes.extend(member(b"")?);
        let mut last = member(b"42\n")?;
        last[3] = 4 | 8;
        last.splice(10..10, [2, 0, 1, 2, b'a', 0]);
        bytes.extend(last);
        for split in 0..=bytes.len() {
            let (first, rest) = bytes.split_at(split);
            let mut output = Vec::new();
            Members::new(first.chain(rest)).read_to_end(&mut output)?;
            assert_eq!(output, b"i\n42\n");
        }
        Ok(())
    }

    #[test]
    fn size_limit_covers_trailer_extra_and_filename() -> io::Result<()> {
        let mut header = vec![31, 139, 8, 4, 0, 0, 0, 0, 0, 255];
        header.extend_from_slice(&u16::try_from(LIMIT - 13).unwrap_or_default().to_le_bytes());
        header.resize(LIMIT - 1, 0);
        assert_eq!(next_header(&mut header.as_slice())?.len(), LIMIT - 1);
        header[3] |= 8;
        header.push(0);
        assert!(next_header(&mut header.as_slice()).is_err());
        header[3] = 4;
        header[10..12].copy_from_slice(&u16::MAX.to_le_bytes());
        let Err(error) = next_header(&mut &header[..12]) else {
            panic!("accepted oversized extra")
        };
        assert_eq!(
            error
                .get_ref()
                .and_then(|e| e.downcast_ref::<Error>())
                .map(Error::kind),
            Some(ErrorKind::DataCorruption)
        );
        Ok(())
    }
}
