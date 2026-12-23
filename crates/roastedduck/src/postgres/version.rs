//! The version of a server and who made it (`postgres_version.hpp`), from what it says of
//! itself.
use roastedduck_function::FunctionClient;
use roastedduck_postgres::Session;
use std::sync::Arc;

const QUERY: &str = "SELECT version(), (SELECT COUNT(*) FROM pg_settings WHERE name LIKE 'rds%')";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Vendor {
    #[default]
    Unknown,
    Postgres,
    Aurora,
    Redshift,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Version {
    parts: [u64; 3],
    vendor: Vendor,
}

impl Version {
    /// A server that does not answer has the version 0.
    pub(super) fn read(session: &Session, client: &Arc<FunctionClient>) -> Self {
        let interrupted = client.interrupt_flag();
        let result = super::logging::query(client, QUERY, || session.query(QUERY, interrupted.as_deref()));
        let Ok(result) = result else {
            return Self::default();
        };
        let rds_settings = result.get(0, 1).and_then(|count| count.parse().ok());
        Self::parse(result.get(0, 0).unwrap_or_default(), rds_settings.unwrap_or(0))
    }

    fn parse(text: &str, rds_settings: i64) -> Self {
        let mut parts = [0_u64; 3];
        let start = text.find(|c: char| c.is_ascii_digit()).unwrap_or(text.len());
        for (part, digits) in parts.iter_mut().zip(text[start..].split('.')) {
            let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
            *part = digits[..end].parse().unwrap_or(0);
            if end < digits.len() {
                break;
            }
        }
        let vendor = if text.contains("Redshift") {
            Vendor::Redshift
        } else if rds_settings > 0 {
            Vendor::Aurora
        } else if text.contains("PostgreSQL") {
            Vendor::Postgres
        } else {
            Vendor::Unknown
        };
        Self { parts, vendor }
    }

    pub(super) fn major(self) -> u64 {
        self.parts[0]
    }
    pub(super) fn before(self, major: u64, minor: u64) -> bool {
        self.parts < [major, minor, 0]
    }
    pub(super) fn redshift(self) -> bool {
        self.vendor == Vendor::Redshift
    }
}

#[cfg(test)]
mod tests {
    use super::{Vendor, Version};

    #[test]
    fn versions_are_read_from_the_servers_text() {
        let version = Version::parse("PostgreSQL 17.12 (Homebrew) on aarch64-apple-darwin", 0);
        assert_eq!((version.parts, version.vendor), ([17, 12, 0], Vendor::Postgres));
        let version = Version::parse("PostgreSQL 8.0.2 on i686-pc-linux-gnu, Redshift 1.0.1234", 0);
        assert_eq!((version.parts, version.vendor), ([8, 0, 2], Vendor::Redshift));
        let version = Version::parse("PostgreSQL 16beta1", 3);
        assert_eq!((version.parts, version.vendor), ([16, 0, 0], Vendor::Aurora));
        assert_eq!(Version::parse("another server", 0).vendor, Vendor::Unknown);
    }
}
