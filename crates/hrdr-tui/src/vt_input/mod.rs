//! Windows input read as VT sequences, so a bracketed paste arrives as one
//! [`Event::Paste`] instead of a run of key presses whose newlines submit.
//!
//! crossterm's Windows backend reads console input records: it never enables
//! `ENABLE_VIRTUAL_TERMINAL_INPUT`, rejects `EnableBracketedPaste`, and never
//! yields `Event::Paste`. With VT input on, the console host forwards what the
//! terminal sent — keys, mouse reports, paste brackets — as characters, and
//! crossterm's own unix parser (vendored in [`parse`]) turns them into the same
//! events it produces elsewhere.
//!
//! Only a modern host delivers those sequences whole: the inbox `conhost.exe`
//! loses the prefixes of fragmented ones even with VT input on. So
//! [`modern_console_host`] gates this reader, and every other host keeps
//! crossterm's.

mod parse;

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::task::{
    Context,
    Poll,
};

use crossterm::event::{
    Event,
    KeyboardEnhancementFlags,
};
use windows_sys::Wdk::System::Threading::NtQueryInformationProcess;
use windows_sys::Win32::Foundation::{
    CloseHandle,
    HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::Console::{
    ENABLE_VIRTUAL_TERMINAL_INPUT,
    GetConsoleMode,
    GetNumberOfConsoleInputEvents,
    GetStdHandle,
    INPUT_RECORD,
    KEY_EVENT,
    ReadConsoleInputW,
    STD_INPUT_HANDLE,
    SetConsoleMode,
    WINDOW_BUFFER_SIZE_EVENT,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess,
    OpenProcess,
    PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};

/// What the vendored parser reports. hrdr asks the terminal for none of the
/// replies (cursor position, keyboard flags, device attributes), so only
/// [`InternalEvent::Event`] is ever acted on; the rest exist because the
/// parser recognises them.
#[derive(Debug, PartialEq, Eq)]
enum InternalEvent {
    Event(Event),
    CursorPosition(u16, u16),
    KeyboardEnhancementFlags(KeyboardEnhancementFlags),
    PrimaryDeviceAttributes,
}

/// Hard cap on an incomplete non-paste VT escape sequence (`\x1B[?...`,
/// `\x1B[<...`, `\x1B[0...`) before the parser discards it and resets. Keeps a
/// malformed or unterminated terminal sequence from growing `Parser::buffer`
/// without bound.
const MAX_SEQUENCE_BYTES: usize = 1024;

/// Hard cap on an unclosed bracketed paste (`\x1B[200~...` without `\x1B[201~`).
const MAX_PASTE_BYTES: usize = 16 * 1024 * 1024;

/// Feeds bytes to [`parse::parse_event`] one at a time, keeping a partial
/// sequence until it completes — crossterm 0.29.0's unix `Parser`
/// (`src/event/source/unix/mio.rs`), under the MIT notice in [`parse`].
#[derive(Default)]
struct Parser {
    buffer: Vec<u8>,
    events: VecDeque<InternalEvent>,
}

impl Parser {
    /// `more`: whether further input is already waiting, which decides
    /// whether a lone `ESC` is the Escape key or the start of a sequence.
    fn advance(&mut self, bytes: &[u8], more: bool) {
        for (idx, byte) in bytes.iter().enumerate() {
            let more = idx + 1 < bytes.len() || more;
            self.buffer.push(*byte);
            match parse::parse_event(&self.buffer, more) {
                Ok(Some(event)) => {
                    self.events.push_back(event);
                    self.buffer.clear();
                }
                // An incomplete sequence: keep it for the next bytes, up to the
                // applicable ceiling so an unterminated sequence cannot grow
                // `buffer` without bound.
                Ok(None) => {
                    let limit = if self.buffer.starts_with(b"\x1B[200~") {
                        MAX_PASTE_BYTES
                    } else {
                        MAX_SEQUENCE_BYTES
                    };
                    if self.buffer.len() > limit {
                        self.buffer.clear();
                    }
                }
                // Unparseable: drop it and start over at the next byte.
                Err(_) => self.buffer.clear(),
            }
        }
    }

    fn next_event(&mut self) -> Option<Event> {
        while let Some(event) = self.events.pop_front() {
            if let InternalEvent::Event(event) = event {
                return Some(event);
            }
        }
        None
    }
}

/// Whether this process's console is hosted by `OpenConsole.exe` — the
/// ConPTY host Windows Terminal ships, and the one a side-loaded `conpty.dll`
/// starts — rather than the inbox `conhost.exe`.
pub(crate) fn modern_console_host() -> bool {
    host_image_name().is_some_and(|name| name.eq_ignore_ascii_case("OpenConsole.exe"))
}

/// `ProcessConsoleHostProcess`: the `NtQueryInformationProcess` class that
/// reports the process hosting this console. Absent from the SDK headers but
/// stable since Windows 8 and what Process Explorer reads; the value's two low
/// bits are flags, not part of the pid.
const PROCESS_CONSOLE_HOST_PROCESS: i32 = 49;

/// The file name of the process hosting this console, if it can be found.
/// Under ConPTY the console window belongs to the client, not the host, so
/// the window's owner cannot answer this.
fn host_image_name() -> Option<String> {
    let mut host: usize = 0;
    // SAFETY: the pseudo handle for this process and a `usize` buffer of the
    // size passed, which is what this information class writes.
    let status = unsafe {
        NtQueryInformationProcess(
            GetCurrentProcess(),
            PROCESS_CONSOLE_HOST_PROCESS,
            (&raw mut host).cast(),
            std::mem::size_of::<usize>() as u32,
            std::ptr::null_mut(),
        )
    };
    let pid = u32::try_from(host & !0b11).ok()?;
    if status < 0 || pid == 0 {
        return None;
    }
    image_name(pid)
}

/// The file name of process `pid`'s executable.
fn image_name(pid: u32) -> Option<String> {
    // SAFETY: a query-only handle to `pid`; closed below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    let mut path = [0u16; 1024];
    let mut len = path.len() as u32;
    // SAFETY: `path` holds `len` u16s; `len` is updated to the written length.
    let ok = unsafe {
        QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut len)
    };
    // SAFETY: `process` came from `OpenProcess` above and is closed once.
    unsafe { CloseHandle(process) };
    if ok == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(&path[..len as usize]);
    std::path::Path::new(&path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

/// Console input as crossterm [`Event`]s parsed from VT sequences, read on a
/// thread of its own. Dropping it restores the console's input mode.
pub(crate) struct VtInput {
    events: tokio::sync::mpsc::UnboundedReceiver<io::Result<Event>>,
    _mode: InputMode,
}

impl VtInput {
    /// Switch the console to VT input and start reading it.
    pub(crate) fn start() -> io::Result<Self> {
        let mode = InputMode::enable_vt()?;
        let handle = mode.handle;
        let (tx, events) = tokio::sync::mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("hrdr-vt-input".into())
            .spawn(move || read_console(handle as HANDLE, &tx))?;
        Ok(Self {
            events,
            _mode: mode,
        })
    }
}

impl futures_util::Stream for VtInput {
    type Item = io::Result<Event>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.events.poll_recv(cx)
    }
}

/// The input mode set for [`VtInput`], put back as it was on drop. The handle
/// is kept as its address: a raw `HANDLE` is a pointer, which would keep the
/// stream from moving between threads, and the process-wide standard input
/// handle is valid on any of them.
struct InputMode {
    handle: isize,
    original: u32,
}

impl InputMode {
    fn enable_vt() -> io::Result<Self> {
        // SAFETY: no arguments; the standard input handle is not owned here.
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut original = 0u32;
        // SAFETY: `handle` is the console input handle; `original` is writable.
        if unsafe { GetConsoleMode(handle, &mut original) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: as above; only the VT-input bit is added.
        if unsafe { SetConsoleMode(handle, original | ENABLE_VIRTUAL_TERMINAL_INPUT) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            handle: handle as isize,
            original,
        })
    }
}

impl Drop for InputMode {
    fn drop(&mut self) {
        // SAFETY: restores the mode read from this same handle.
        unsafe { SetConsoleMode(self.handle as HANDLE, self.original) };
    }
}

/// Key characters arrive as UTF-16 units, and a read can end between the two
/// halves of a surrogate pair; the high half waits for the next read.
#[derive(Default)]
struct Utf16Decoder {
    pending_high: Option<u16>,
}

impl Utf16Decoder {
    fn decode(&mut self, units: Vec<u16>) -> String {
        let mut units: Vec<u16> = self.pending_high.take().into_iter().chain(units).collect();
        if units
            .last()
            .is_some_and(|&unit| (0xD800..0xDC00).contains(&unit))
        {
            self.pending_high = units.pop();
        }
        char::decode_utf16(units)
            .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    }
}

/// How many input records one read takes.
const RECORDS_PER_READ: usize = 128;

/// Read console input records until the receiver is gone, forwarding the
/// characters of key presses through the parser and window resizes as
/// [`Event::Resize`]. Other records (mouse, focus, menu) are not read here:
/// with VT input on, the terminal reports mouse and focus as sequences.
fn read_console(handle: HANDLE, tx: &tokio::sync::mpsc::UnboundedSender<io::Result<Event>>) {
    let mut parser = Parser::default();
    let mut decoder = Utf16Decoder::default();
    // SAFETY: `INPUT_RECORD` is plain data; zeroed is a valid empty record.
    let mut records: [INPUT_RECORD; RECORDS_PER_READ] = unsafe { std::mem::zeroed() };
    loop {
        let mut read = 0u32;
        // SAFETY: `records` holds `RECORDS_PER_READ` records; `read` is writable.
        let ok = unsafe {
            ReadConsoleInputW(
                handle,
                records.as_mut_ptr(),
                RECORDS_PER_READ as u32,
                &mut read,
            )
        };
        if ok == 0 {
            let _ = tx.send(Err(io::Error::last_os_error()));
            return;
        }
        let mut units: Vec<u16> = Vec::new();
        let mut resized = false;
        for record in &records[..read as usize] {
            match u32::from(record.EventType) {
                KEY_EVENT => {
                    // SAFETY: `EventType` says this union holds a key event.
                    let key = unsafe { record.Event.KeyEvent };
                    // SAFETY: the character field of a key event.
                    let unit = unsafe { key.uChar.UnicodeChar };
                    if key.bKeyDown != 0 && unit != 0 {
                        units.push(unit);
                    }
                }
                WINDOW_BUFFER_SIZE_EVENT => resized = true,
                _ => {}
            }
        }
        let text = decoder.decode(units);
        let mut waiting = 0u32;
        // SAFETY: `waiting` is writable; on failure it stays 0, read as "none".
        unsafe { GetNumberOfConsoleInputEvents(handle, &mut waiting) };
        parser.advance(text.as_bytes(), waiting > 0);
        while let Some(event) = parser.next_event() {
            if tx.send(Ok(event)).is_err() {
                return;
            }
        }
        if resized
            && let Ok((cols, rows)) = crossterm::terminal::size()
            && tx.send(Ok(Event::Resize(cols, rows))).is_err()
        {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_PASTE_BYTES,
        MAX_SEQUENCE_BYTES,
        Parser,
        Utf16Decoder,
    };
    use crossterm::event::{
        Event,
        KeyCode,
    };

    fn events(parser: &mut Parser) -> Vec<Event> {
        std::iter::from_fn(|| parser.next_event()).collect()
    }

    /// A paste whose frame arrives over several reads still comes out as one
    /// paste, newlines and all, and no key event leaks from inside it.
    #[test]
    fn a_paste_split_across_reads_is_one_paste() {
        let mut parser = Parser::default();
        for chunk in ["\x1b[20", "0~line one\r\nline", " two\x1b[2", "01~"] {
            parser.advance(chunk.as_bytes(), false);
        }
        assert_eq!(
            events(&mut parser),
            vec![Event::Paste("line one\r\nline two".into())]
        );
    }

    /// A lone ESC is the Escape key unless more input is already waiting, in
    /// which case it may open a sequence.
    #[test]
    fn a_lone_escape_waits_only_while_more_input_is_pending() {
        let mut parser = Parser::default();
        parser.advance(b"\x1b", true);
        assert!(events(&mut parser).is_empty());
        parser.advance(b"[A", false);
        assert_eq!(events(&mut parser), vec![Event::Key(KeyCode::Up.into())]);

        parser.advance(b"\x1b", false);
        assert_eq!(events(&mut parser), vec![Event::Key(KeyCode::Esc.into())]);
    }

    /// A surrogate pair split between two reads decodes to its character.
    #[test]
    fn a_surrogate_pair_split_across_reads_decodes_whole() {
        let crab: Vec<u16> = "🦀".encode_utf16().collect();
        let mut decoder = Utf16Decoder::default();
        assert_eq!(decoder.decode(vec![u16::from(b'a'), crab[0]]), "a");
        assert_eq!(decoder.decode(vec![crab[1], u16::from(b'b')]), "🦀b");
    }

    // ── deterministic property / fuzz-style stress tests ──────────────────────

    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn gen_range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }

        fn next_byte(&mut self) -> u8 {
            (self.next_u64() >> 56) as u8
        }
    }

    #[test]
    fn prop_vt_input_parser_fuzz() {
        // 1) Regression coverage for zero-coordinate CSI / mouse sequences that
        //    previously panicked with `u16` subtraction underflow.
        for bad in [
            b"\x1B[0;0R".as_slice(),
            b"\x1B[1;0R".as_slice(),
            b"\x1B[0;1R".as_slice(),
            b"\x1B[32;0;0M".as_slice(),
            b"\x1B[32;1;0M".as_slice(),
            b"\x1B[M   ".as_slice(),
            b"\x1B[M0\x00\x00".as_slice(),
            b"\x1B[<0;0;0M".as_slice(),
            b"\x1B[<0;0;0m".as_slice(),
        ] {
            let mut parser = Parser::default();
            parser.advance(bad, false);
            assert!(
                events(&mut parser).is_empty(),
                "zero-coord sequence should be rejected: {bad:?}"
            );
            assert!(parser.buffer.is_empty());
        }

        // 2) Non-paste unterminated sequences stay bounded by MAX_SEQUENCE_BYTES
        //    and recover cleanly for subsequent input.
        for (prefix, filler) in [
            (b"\x1B[?".as_slice(), b'1'),
            (b"\x1B[<".as_slice(), b'0'),
            (b"\x1B[0".as_slice(), b';'),
        ] {
            let mut parser = Parser::default();
            parser.advance(prefix, true);
            let payload = vec![filler; MAX_SEQUENCE_BYTES + 64];
            for chunk in payload.chunks(37) {
                parser.advance(chunk, true);
                assert!(
                    parser.buffer.len() <= MAX_SEQUENCE_BYTES,
                    "buffer exceeded MAX_SEQUENCE_BYTES for {prefix:?}"
                );
            }
            // After overflowing MAX_SEQUENCE_BYTES, the remaining ASCII filler
            // bytes parsed individually and left `buffer` empty. Drain those
            // filler key events and verify a fresh sequence parses cleanly.
            assert!(parser.buffer.is_empty());
            let _ = events(&mut parser);
            parser.advance(b"\x1B[A", false);
            assert_eq!(events(&mut parser), vec![Event::Key(KeyCode::Up.into())]);
        }

        // 3) Bracketed pastes larger than MAX_SEQUENCE_BYTES still succeed under
        //    the higher MAX_PASTE_BYTES ceiling.
        {
            let body = "p".repeat(MAX_SEQUENCE_BYTES + 512);
            let frame = format!("\x1B[200~{body}\x1B[201~");
            let mut parser = Parser::default();
            for chunk in frame.as_bytes().chunks(64) {
                parser.advance(chunk, false);
                assert!(parser.buffer.len() <= MAX_PASTE_BYTES);
            }
            assert_eq!(events(&mut parser), vec![Event::Paste(body)]);
        }

        // 4) Arbitrary and mutated VT byte streams fed in 1-byte and random chunks.
        const SEEDS: &[&[u8]] = &[
            b"\x1B",
            b"\x1B[A",
            b"\x1B[1;5D",
            b"\x1B[3;2~",
            b"\x1B[97;5:1u",
            b"\x1B[57:40;4u",
            b"\x1B[20;10R",
            b"\x1B[0;0R",
            b"\x1B[?1u",
            b"\x1B[?64;1c",
            b"\x1B[<0;20;10M",
            b"\x1B[<0;0;0m",
            b"\x1B[32;30;40M",
            b"\x1B[32;0;0M",
            b"\x1B[M0\x60\x70",
            b"\x1B[M   ",
            b"\x1B[200~hello\r\nworld\x1B[201~",
            b"\x1B[200~unclosed",
            b"\x1BOP",
            b"\x1BOH",
            b"\x1B[[A",
            b"\x1B\x1B",
            b"\x1Bc",
            b"\x00\x01\x1A\x1C\x7F\r\n\t",
            "€🦀日本語".as_bytes(),
        ];

        let mut rng = Rng(0x0714_9077_0000_000E);
        for _ in 0..300 {
            let mut stream = Vec::new();
            let count = 1 + rng.gen_range(12);
            for _ in 0..count {
                if rng.gen_range(4) == 0 {
                    let rlen = 1 + rng.gen_range(16);
                    for _ in 0..rlen {
                        stream.push(rng.next_byte());
                    }
                } else {
                    stream.extend_from_slice(SEEDS[rng.gen_range(SEEDS.len())]);
                }
            }
            // Mutate a few bytes to create truncated/interleaved sequences.
            let flips = rng.gen_range(5);
            for _ in 0..flips {
                if !stream.is_empty() {
                    let idx = rng.gen_range(stream.len());
                    stream[idx] = rng.next_byte();
                }
            }

            // 1-byte chunks.
            let mut p1 = Parser::default();
            for (i, b) in stream.iter().enumerate() {
                p1.advance(std::slice::from_ref(b), i + 1 < stream.len());
                let cap = if p1.buffer.starts_with(b"\x1B[200~") {
                    MAX_PASTE_BYTES
                } else {
                    MAX_SEQUENCE_BYTES
                };
                assert!(p1.buffer.len() <= cap);
            }
            let _ = events(&mut p1);

            // Random chunk splits.
            let mut p2 = Parser::default();
            let mut pos = 0;
            while pos < stream.len() {
                let step = 1 + rng.gen_range(13);
                let end = (pos + step).min(stream.len());
                p2.advance(
                    &stream[pos..end],
                    end < stream.len() && rng.gen_range(2) == 0,
                );
                let cap = if p2.buffer.starts_with(b"\x1B[200~") {
                    MAX_PASTE_BYTES
                } else {
                    MAX_SEQUENCE_BYTES
                };
                assert!(p2.buffer.len() <= cap);
                pos = end;
            }
            let _ = events(&mut p2);
        }

        // 5) Utf16Decoder under arbitrary/malformed surrogate streams.
        let mut dec = Utf16Decoder::default();
        for _ in 0..200 {
            let len = rng.gen_range(16);
            let mut units = Vec::with_capacity(len);
            for _ in 0..len {
                let u = match rng.gen_range(5) {
                    0 => 0xD800 + (rng.gen_range(0x400) as u16), // high surrogate
                    1 => 0xDC00 + (rng.gen_range(0x400) as u16), // low surrogate
                    2 => 0x001B,                                 // ESC
                    3 => 0x0000,                                 // NUL
                    _ => rng.next_u64() as u16,
                };
                units.push(u);
            }
            let _ = dec.decode(units);
        }
    }
}
