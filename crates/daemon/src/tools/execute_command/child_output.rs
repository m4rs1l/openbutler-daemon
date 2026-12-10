//! What a child process wrote, read back as text.
//!
//! Two ways a Windows child's output arrives wrong at a UTF-8 reader:
//! the locale encoding (Turkish Windows: cp1254, where the dotless i is
//! the single byte `0xFD` - invalid UTF-8) and a multibyte character split
//! across two pipe reads. The decoder answers both: UTF-8 first with
//! the incomplete tail carried to the next chunk, and a fallback to
//! the system ANSI code page the moment a sequence is invalid - the
//! same code page the child itself wrote with.

/// Incremental decoder for one output stream (one per pipe).
#[derive(Debug)]
pub struct ChildOutput {
    pending: Vec<u8>,
    ansi: bool,
    code_page: u16,
}

impl ChildOutput {
    /// The decoder a real child gets: the system's ANSI code page as
    /// the fallback (UTF-8 on unix, where that is no-op).
    pub fn new() -> Self {
        Self::with_code_page(system_code_page())
    }

    /// The decoder under test: an explicit fallback code page, so the
    /// pure core runs the same way on every platform.
    pub fn with_code_page(code_page: u16) -> Self {
        Self {
            pending: Vec::new(),
            ansi: false,
            code_page,
        }
    }

    /// Decodes one read; an incomplete UTF-8 tail waits for the next.
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        if self.ansi {
            return decode_ansi(std::mem::take(&mut self.pending), self.code_page);
        }
        // Own the outcome before any mutation of `pending`: the borrow
        // behind `from_utf8` would otherwise outlive the match.
        let outcome = std::str::from_utf8(&self.pending).map(str::to_owned);
        match outcome {
            Ok(text) => {
                self.pending.clear();
                text
            }
            Err(error) => match error.error_len() {
                // A real invalid sequence: the child wrote its locale
                // encoding, not UTF-8 - the rest of the stream follows it.
                Some(_) => {
                    self.ansi = true;
                    decode_ansi(std::mem::take(&mut self.pending), self.code_page)
                }
                // A valid prefix with a cut character at the end: emit
                // the prefix, carry the tail to the next read.
                None => {
                    let good = error.valid_up_to();
                    let text = String::from_utf8_lossy(&self.pending[..good]).into_owned();
                    self.pending.drain(..good);
                    text
                }
            },
        }
    }

    /// Flushes whatever the last read left behind.
    pub fn finish(&mut self) -> String {
        let pending = std::mem::take(&mut self.pending);
        if pending.is_empty() {
            return String::new();
        }
        if self.ansi {
            return decode_ansi(pending, self.code_page);
        }
        String::from_utf8_lossy(&pending).into_owned()
    }
}

/// One-shot decode for a buffer that arrived whole (the MXC path).
#[cfg(windows)]
pub fn decode_complete(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => decode_ansi(bytes.to_vec(), system_code_page()),
    }
}

/// Decodes bytes with an explicit code page (the pure core, tested on
/// every platform).
fn decode_ansi(bytes: Vec<u8>, code_page: u16) -> String {
    match codepage::to_encoding(code_page) {
        Some(encoding) => encoding.decode_without_bom_handling(&bytes).0.into_owned(),
        None => String::from_utf8_lossy(&bytes).into_owned(),
    }
}

/// The ANSI code page the child writes with (Windows, read from the
/// system's own NLS setting); UTF-8 where there is no such concept
/// (unix), so the fallback there is a no-op.
#[cfg(windows)]
fn system_code_page() -> u16 {
    use winreg::enums::HKEY_LOCAL_MACHINE;
    winreg::RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(r"SYSTEM\CurrentControlSet\Control\Nls\CodePage")
        .and_then(|key| key.get_value::<String, _>("ACP"))
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(65001)
}

#[cfg(not(windows))]
fn system_code_page() -> u16 {
    65001
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Turkish Windows child writes cp1254 on the pipe (the dotless i
    /// is the single byte `0xFD`, invalid UTF-8); the stream must read back
    /// as the text the child meant, never as replacement characters.
    #[test]
    fn a_child_that_wrote_its_ansi_code_page_decodes_back() {
        let mut decoder = ChildOutput::with_code_page(1254);
        let text = decoder.push(b"Girilen say\xFDlar: [2, 7]\r\n") + &decoder.finish();
        assert_eq!(text, "Girilen say\u{131}lar: [2, 7]\r\n");
    }

    /// Once the stream has shown itself ANSI, every later read follows
    /// the same code page.
    #[test]
    fn the_code_page_sticks_for_the_rest_of_the_stream() {
        let mut decoder = ChildOutput::with_code_page(1254);
        let first = decoder.push(b"asal say\xFD: ");
        let second = decoder.push(b"97\n");
        assert_eq!(first + &second + &decoder.finish(), "asal say\u{131}: 97\n");
    }

    /// A multibyte UTF-8 character split across two pipe reads must
    /// reassemble, not corrupt: the tail waits for the next chunk.
    #[test]
    fn a_character_split_across_reads_survives() {
        let mut decoder = ChildOutput::with_code_page(65001);
        let bytes = "a\u{11f}".as_bytes(); // a + the two bytes of U+011F
        let first = decoder.push(&bytes[..2]); // cuts that pair in half
        let second = decoder.push(&bytes[2..]);
        assert_eq!(first + &second + &decoder.finish(), "a\u{11f}");
    }

    /// Plain UTF-8 passes through untouched.
    #[test]
    fn utf8_streams_are_untouched() {
        let mut decoder = ChildOutput::with_code_page(65001);
        let text = decoder.push("Say\u{131}lar: [3]".as_bytes()) + &decoder.finish();
        assert_eq!(text, "Say\u{131}lar: [3]");
    }
}
