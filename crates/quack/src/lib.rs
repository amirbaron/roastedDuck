//! DuckDB's `quack` protocol, by which one DuckDB answers the queries of another.
//!
//! This crate is the part that knows nothing of a database: the [`message`]s and the
//! [`payload`]s of rows they carry, the [`uri`]s of servers, the [`http`] transport, the
//! [`keys`] and [`random`] secrets that protect it, and the [`stream_buffer`] between those
//! who make the batches of a stream and those who use them. The `quack` module of the
//! `roastedduck` crate connects it to the engine.

pub mod http;
pub mod keys;
pub mod message;
pub mod payload;
pub mod random;
pub mod stream_buffer;
pub mod uri;
