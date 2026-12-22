//! Reads must stop at the original file size even if the CSV grows after opening.

#[test]
fn original_size_boundary_retains_final_eof_read() {
    use roastedduck_csv::buffer::{CsvBufferManager, CsvFileHandle};
    use roastedduck_csv::options::CsvReaderOptions;
    use std::io::Write as _;

    let directory = std::env::temp_dir().join(format!("roastedduck-csv-boundary-{}", std::process::id()));
    std::fs::create_dir(&directory).expect("unique test directory");
    let path = directory.join("input.csv");
    std::fs::write(&path, b"a\n1\n").expect("initial CSV");
    let mut handle = CsvFileHandle::open(path.as_os_str().as_encoded_bytes(), &CsvReaderOptions::default())
        .expect("open original CSV");
    let snapshot = CsvFileHandle::open(path.as_os_str().as_encoded_bytes(), &CsvReaderOptions::default())
        .expect("open a second snapshot for the buffer manager");
    let mut writer = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("append handle");
    writer.write_all(b"2\n").expect("grow CSV after opening");
    drop(writer);

    let mut buffer = [0; 128];
    let count = handle.read(&mut buffer).expect("original rows");
    assert_eq!(&buffer[..count], b"a\n1\n");
    assert!(!handle.finished_reading());
    assert_eq!(handle.read(&mut buffer).expect("bounded EOF read"), 0);
    assert!(handle.finished_reading());
    drop(handle);

    let buffers = CsvBufferManager::with_handle(
        &CsvReaderOptions::default(),
        path.as_os_str().as_encoded_bytes(),
        snapshot,
    )
    .expect("read the original range");
    let first = buffers
        .get_buffer(0)
        .expect("first range")
        .expect("nonempty file");
    assert_eq!(first.data(), b"a\n1\n");
    assert!(first.is_last_buffer);
    assert!(buffers.get_buffer(1).expect("past end").is_none());
    drop(buffers);
    std::fs::remove_file(path).expect("remove own CSV");
    std::fs::remove_dir(directory).expect("remove own directory");
}

#[test]
fn buffers_at_known_places_are_read_in_any_order_and_again() {
    use roastedduck_csv::buffer::CsvBufferManager;
    use roastedduck_csv::options::CsvReaderOptions;

    let path = std::env::temp_dir().join(format!("roastedduck-csv-ranges-{}.csv", std::process::id()));
    std::fs::write(&path, b"abcdefghij").expect("own file");
    let mut options = CsvReaderOptions::default();
    options.buffer_size_option.set(4, true);
    let buffers = CsvBufferManager::new(&options, path.as_os_str().as_encoded_bytes()).expect("open");
    let read = |index| {
        let buffer = buffers.get_buffer(index).expect("read").expect("in the file");
        (buffer.data().to_vec(), buffer.is_last_buffer)
    };
    assert_eq!(buffers.buffer_count(), 3);
    assert_eq!(buffers.take_stored_bytes(), 4, "only the first buffer is read");
    assert_eq!(buffers.buffer_extent(2).expect("known"), Some((2, true)));
    assert_eq!(buffers.take_stored_bytes(), 0);
    assert_eq!(read(2), (b"ij".to_vec(), true));
    assert_eq!(read(1), (b"efgh".to_vec(), false));
    assert_eq!(buffers.take_stored_bytes(), 6);

    // A value can go on in the next buffer, so buffer 1 stays until buffer 0 is done.
    buffers.reset_buffer(1);
    read(1);
    assert_eq!(buffers.take_stored_bytes(), 0);
    buffers.reset_buffer(0);
    read(1);
    assert_eq!(buffers.take_stored_bytes(), 4);

    assert!(buffers.get_buffer(3).expect("past the end").is_none());
    assert_eq!(buffers.buffer_extent(3).expect("past the end"), None);
    std::fs::remove_file(path).expect("remove own file");
}
