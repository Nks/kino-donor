pub mod fnmatch;
pub mod ids;
pub mod ignore;
pub mod index;
pub mod junk;
pub mod scan;
pub mod state;

fn decode_utf8_ignore(bytes: &[u8]) -> String {
    bytes.utf8_chunks().map(|chunk| chunk.valid()).collect()
}

fn is_python_whitespace(value: char) -> bool {
    value.is_whitespace() || matches!(value, '\u{001c}'..='\u{001f}')
}
