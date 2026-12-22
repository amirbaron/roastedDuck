//! The CRC-64/NVME checksum, the one S3 clients send by default.

use aws_smithy_types::base64;

/// The reversed polynomial.
const POLYNOMIAL: u64 = 0x9A6C_9329_AC4B_C9B5;

const TABLE: [u64; 256] = {
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut value = byte as u64;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 == 1 {
                (value >> 1) ^ POLYNOMIAL
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[byte] = value;
        byte += 1;
    }
    table
};

/// The checksum as its header has it: base64 of the big-endian bytes.
pub(super) fn crc64nvme(data: &[u8]) -> String {
    let mut crc = u64::MAX;
    for &byte in data {
        let [low, ..] = crc.to_le_bytes();
        crc = TABLE[usize::from(low ^ byte)] ^ (crc >> 8);
    }
    base64::encode((!crc).to_be_bytes())
}

#[cfg(test)]
mod tests {
    #[test]
    fn matches_the_checksums_of_the_sdk() {
        // From a request of DuckDB's extension.
        let body = "<?xml version=\"1.0\"?>\n<VersioningConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\n    <Status>Enabled</Status>\n</VersioningConfiguration>\n";
        assert_eq!(super::crc64nvme(body.as_bytes()), "SVaga+qrV94=");
        // The check value of the CRC catalogue.
        assert_eq!(
            super::crc64nvme(b"123456789"),
            aws_smithy_types::base64::encode(0xAE8B_1486_0A79_9888_u64.to_be_bytes())
        );
    }
}
