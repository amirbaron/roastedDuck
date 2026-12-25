//! The Avro extension: `read_avro`, `read_single_avro_file`, `avro_metadata`, and `COPY ... TO`
//! Avro files.

mod codec;
mod copy_options;
mod decode;
mod encode;
mod file;
mod layout;
mod metadata;
mod read;
mod schema;
mod write;

pub(crate) fn register(catalog: &roastedduck_catalog::Catalog) -> roastedduck_common::Result<()> {
    for set in read::functions() {
        catalog.register_table_functions(set)?;
    }
    catalog.register_table_functions(metadata::functions())?;
    catalog.register_copy_function(write::copy_function())
}
