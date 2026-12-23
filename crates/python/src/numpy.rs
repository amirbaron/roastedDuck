//! NumPy arrays: their memory and types, and results written into them.

pub mod array;
mod column;
pub mod dtype;
pub mod result;

pub use column::Arrays;
