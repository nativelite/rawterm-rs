//! The Windows edge: our own `extern "system"` declarations against
//! kernel32, no `windows`/`winapi` crates. Raw input is achieved with
//! `ENABLE_VIRTUAL_TERMINAL_INPUT` (keys arrive as VT escape sequences,
//! which the shared [`Decoder`](crate::Decoder) understands) and output
//! gains `ENABLE_VIRTUAL_TERMINAL_PROCESSING` so ANSI bytes render.
//!
//! Mouse input is enabled too (`ENABLE_MOUSE_INPUT`, quick-edit cleared) and
//! the console's binary `MOUSE_EVENT` records are translated to SGR mouse
//! escape sequences ([`encode_mouse`]) so they ride the same byte stream as
//! keys, so a passthrough multiplexer forwards clicks exactly like keystrokes.

use std::ffi::c_void;
use std::io;
use std::time::Duration;

#[path = "mouse.rs"]
mod mouse;
use mouse::{encode_mouse, MouseRecord};

type Handle = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct Coord {
    x: i16,
    y: i16,
}

#[repr(C)]
struct SmallRect {
    left: i16,
    top: i16,
    right: i16,
    bottom: i16,
}

#[repr(C)]
struct ScreenBufferInfo {
    size: Coord,
    cursor: Coord,
    attributes: u16,
    window: SmallRect,
    max_window: Coord,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetStdHandle(which: u32) -> Handle;
    fn GetConsoleMode(handle: Handle, mode: *mut u32) -> i32;
    fn SetConsoleMode(handle: Handle, mode: u32) -> i32;
    fn GetConsoleScreenBufferInfo(handle: Handle, info: *mut ScreenBufferInfo) -> i32;
    fn WaitForSingleObject(handle: Handle, millis: u32) -> u32;
    fn GetNumberOfConsoleInputEvents(handle: Handle, count: *mut u32) -> i32;
    fn ReadConsoleInputW(
        handle: Handle,
        buffer: *mut InputRecord,
        length: u32,
        read: *mut u32,
    ) -> i32;
}

/// The `KEY_EVENT_RECORD` body (everything after the `event_type` + pad
/// header). 16 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct KeyRecord {
    key_down: i32,
    repeat_count: u16,
    virtual_key_code: u16,
    virtual_scan_code: u16,
    unicode_char: u16,
    control_key_state: u32,
}

/// The `INPUT_RECORD.Event` union, restricted to the two variants we read.
/// Both bodies fit the same 16 bytes that follow the record header; the
/// active variant is chosen by `InputRecord::event_type`.
#[repr(C)]
#[derive(Clone, Copy)]
union EventBody {
    key: KeyRecord,
    mouse: MouseRecord,
}

/// `INPUT_RECORD`: a 4-byte header (`EventType` + alignment pad) followed by
/// the tagged [`EventBody`] union. We read only `KEY_EVENT` and `MOUSE_EVENT`
/// variants; other records are ignored via `event_type`.
#[repr(C)]
#[derive(Clone, Copy)]
struct InputRecord {
    event_type: u16,
    _pad: u16,
    event: EventBody,
}

const KEY_EVENT: u16 = 0x0001;
const MOUSE_EVENT: u16 = 0x0002;

// The union overlay is only sound if both bodies match the real Win32
// `INPUT_RECORD.Event` size (16 bytes). Pin it at compile time so a stray
// field edit can never silently misread the console buffer.
const _: () = assert!(std::mem::size_of::<KeyRecord>() == 16);
const _: () = assert!(std::mem::size_of::<MouseRecord>() == 16);
const _: () = assert!(std::mem::size_of::<InputRecord>() == 20);

const STD_INPUT_HANDLE: u32 = -10i32 as u32;
const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
const INVALID_HANDLE: Handle = -1isize as Handle;

const ENABLE_PROCESSED_INPUT: u32 = 0x0001;
const ENABLE_LINE_INPUT: u32 = 0x0002;
const ENABLE_ECHO_INPUT: u32 = 0x0004;
const ENABLE_MOUSE_INPUT: u32 = 0x0010;
const ENABLE_QUICK_EDIT_MODE: u32 = 0x0040;
const ENABLE_EXTENDED_FLAGS: u32 = 0x0080;
const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;

const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
/// A bare line feed moves down only, not also to column 0 (learn.microsoft.com,
/// SetConsoleMode).
const DISABLE_NEWLINE_AUTO_RETURN: u32 = 0x0008;

const WAIT_OBJECT_0: u32 = 0;

pub struct Sys {
    stdin: Handle,
    stdout: Handle,
    saved_in: u32,
    saved_out: u32,
    /// This terminal's own input reader (`read_timeout`).
    input: Input,
}

impl Sys {
    pub fn enter() -> io::Result<Sys> {
        let stdin = std_handle(STD_INPUT_HANDLE)?;
        let stdout = std_handle(STD_OUTPUT_HANDLE)?;
        let saved_in = console_mode(stdin)?;
        let saved_out = console_mode(stdout)?;
        // Default to **selection-friendly**: keep quick-edit ON so the user can
        // drag-select and copy text, and do NOT enable mouse input (which would
        // steal clicks and disable quick-edit). Mouse capture is opt-in via
        // [`Sys::set_mouse`]: a host turns it on only when it actually consumes
        // clicks (e.g. atrium's click-to-focus), where the trade-off is worth it.
        let raw_in = input_mode(saved_in, false);
        set_mode(stdin, raw_in)?;
        // A console that refuses the line-feed flag (older hosts) still gets
        // the rest.
        let set_out = set_mode(stdout, output_mode(saved_out, true))
            .or_else(|_| set_mode(stdout, output_mode(saved_out, false)));
        if let Err(e) = set_out {
            let _ = set_mode(stdin, saved_in); // never leave it half-configured
            return Err(e);
        }
        Ok(Sys {
            stdin,
            stdout,
            saved_in,
            saved_out,
            input: Input {
                stdin,
                pending_surrogate: None,
                prev_buttons: 0,
            },
        })
    }

    pub fn restore(&mut self) {
        unsafe {
            SetConsoleMode(self.stdin, self.saved_in);
            SetConsoleMode(self.stdout, self.saved_out);
        }
    }

    /// Toggle mouse capture at runtime. `true` clears quick-edit and enables
    /// mouse input (clicks arrive as SGR sequences via [`read_bytes`], but the
    /// user loses drag-to-select); `false` restores quick-edit selection and
    /// stops mouse capture. Lets a host offer a "mouse mode" the user turns on
    /// only when they want click navigation.
    pub fn set_mouse(&mut self, on: bool) -> io::Result<()> {
        set_mode(self.stdin, input_mode(self.saved_in, on))
    }

    pub fn size(&self) -> io::Result<(u16, u16)> {
        size_of(self.stdout)
    }

    /// Read whatever input is available within `timeout`, as bytes. Key
    /// records become their UTF-8 characters and mouse records become SGR
    /// mouse escape sequences ([`encode_mouse`]), interleaved in stream
    /// order. Empty result means the wait timed out (or only events we do
    /// not surface (focus, buffer-size, plain mouse motion) arrived; they
    /// are consumed so they can never wedge the wait loop).
    pub fn read_timeout(&mut self, timeout: Duration) -> io::Result<Vec<u8>> {
        self.input.read_timeout(timeout)
    }

    /// A second input reader over the same console, for a thread of its own.
    pub fn input(&self) -> Input {
        Input {
            stdin: self.stdin,
            pending_surrogate: None,
            prev_buttons: 0,
        }
    }
}

/// Console input decoding state: the raw read, shared by [`Sys`] and a
/// standalone [`Input`] on another thread.
pub struct Input {
    stdin: Handle,
    /// A high surrogate held until its low half arrives in the next read.
    pending_surrogate: Option<u16>,
    /// Previous console mouse-button bitmask, so a press vs. release can be
    /// derived from the state transition between consecutive mouse records.
    prev_buttons: u32,
}

// The console input handle is process-wide and never closed by `Input`; the
// decoding state is owned.
unsafe impl Send for Input {}

impl Input {
    /// See [`Sys::read_timeout`].
    pub fn read_timeout(&mut self, timeout: Duration) -> io::Result<Vec<u8>> {
        let millis = timeout.as_millis().min(u32::MAX as u128) as u32;
        if unsafe { WaitForSingleObject(self.stdin, millis) } != WAIT_OBJECT_0 {
            return Ok(Vec::new());
        }
        // The wait signals for ANY input record. Blocking `ReadConsoleW`
        // here would hang on a focus/mouse event (ConPTY emits focus
        // records at startup), so read the records themselves and keep
        // only key-down characters; VT input sequences arrive as those.
        let mut pending: u32 = 0;
        if unsafe { GetNumberOfConsoleInputEvents(self.stdin, &mut pending) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if pending == 0 {
            return Ok(Vec::new());
        }
        let mut records = [unsafe { std::mem::zeroed::<InputRecord>() }; 128];
        let want = records.len().min(pending as usize) as u32;
        let mut read: u32 = 0;
        if unsafe { ReadConsoleInputW(self.stdin, records.as_mut_ptr(), want, &mut read) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut out: Vec<u8> = Vec::new();
        // UTF-16 units from key records, buffered so surrogate pairs stay
        // whole across records; flushed to `out` (as UTF-8) in stream order
        // whenever a mouse record has to be emitted between keystrokes.
        // A high surrogate held from the previous read is re-attached by the
        // first `flush_units` (it drains `self.pending_surrogate`).
        let mut units: Vec<u16> = Vec::new();
        for rec in &records[..read as usize] {
            match rec.event_type {
                // SAFETY: event_type == KEY_EVENT, so the union's `key` body
                // is the active variant per the Win32 INPUT_RECORD contract.
                KEY_EVENT => {
                    let key = unsafe { rec.event.key };
                    if key.key_down != 0 && key.unicode_char != 0 {
                        for _ in 0..key.repeat_count.max(1) {
                            units.push(key.unicode_char);
                        }
                    }
                }
                // SAFETY: event_type == MOUSE_EVENT, so the union's `mouse`
                // body is the active variant per the Win32 INPUT_RECORD
                // contract.
                MOUSE_EVENT => {
                    let mouse = unsafe { rec.event.mouse };
                    if let Some(seq) = encode_mouse(&mouse, &mut self.prev_buttons) {
                        flush_units(&mut units, &mut out, &mut self.pending_surrogate);
                        out.extend_from_slice(&seq);
                    }
                }
                _ => {}
            }
        }
        flush_units(&mut units, &mut out, &mut self.pending_surrogate);
        Ok(out)
    }
}

/// Convert buffered UTF-16 `units` to UTF-8, appending to `out`. A trailing
/// lone high surrogate is not emitted; it is stashed in `pending` to be
/// prepended to the next batch (a surrogate pair can span two key records,
/// or, if a mouse record forced a flush between the halves, two flushes).
fn flush_units(units: &mut Vec<u16>, out: &mut Vec<u8>, pending: &mut Option<u16>) {
    // Re-attach a surrogate held from a prior flush so its low half (if it
    // arrives now) still pairs correctly.
    if let Some(hi) = pending.take() {
        units.insert(0, hi);
    }
    if let Some(&last) = units.last() {
        if (0xD800..0xDC00).contains(&last) {
            *pending = Some(last);
            units.pop();
        }
    }
    out.reserve(units.len() * 3);
    for ch in char::decode_utf16(units.drain(..)) {
        let ch = ch.unwrap_or('\u{FFFD}');
        let mut b = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut b).as_bytes());
    }
}

/// The size of this process's console, without raw mode or a [`Sys`].
pub fn stdout_size() -> io::Result<(u16, u16)> {
    size_of(std_handle(STD_OUTPUT_HANDLE)?)
}

/// The visible window of the console screen buffer behind `stdout`.
fn size_of(stdout: Handle) -> io::Result<(u16, u16)> {
    let mut info = ScreenBufferInfo {
        size: Coord { x: 0, y: 0 },
        cursor: Coord { x: 0, y: 0 },
        attributes: 0,
        window: SmallRect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        max_window: Coord { x: 0, y: 0 },
    };
    if unsafe { GetConsoleScreenBufferInfo(stdout, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let rows = (info.window.bottom - info.window.top + 1).max(0) as u16;
    let cols = (info.window.right - info.window.left + 1).max(0) as u16;
    Ok((rows, cols))
}

fn std_handle(which: u32) -> io::Result<Handle> {
    let h = unsafe { GetStdHandle(which) };
    if h.is_null() || h == INVALID_HANDLE {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no console handle (not a terminal?)",
        ));
    }
    Ok(h)
}

fn console_mode(h: Handle) -> io::Result<u32> {
    let mut mode = 0u32;
    if unsafe { GetConsoleMode(h, &mut mode) } == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "handle is not a console (redirected?)",
        ));
    }
    Ok(mode)
}

fn set_mode(h: Handle, mode: u32) -> io::Result<()> {
    if unsafe { SetConsoleMode(h, mode) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The raw output mode from the console's own: VT sequences processed, and
/// (with `bare_lf`) a bare line feed kept a line feed, as clearing `OPOST`
/// does on Unix. Without it the console turns every LF into CR LF, so a
/// program that moves down a row with LF (the console host drawing a pane
/// under ConPTY does) lands in column 0, and cells it then skips as
/// unchanged keep stale text.
fn output_mode(saved: u32, bare_lf: bool) -> u32 {
    let mode = saved | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
    if bare_lf {
        mode | DISABLE_NEWLINE_AUTO_RETURN
    } else {
        mode
    }
}

/// The raw input console mode derived from the `saved` mode, with mouse capture
/// on or off. Common to `enter` and [`Sys::set_mouse`] so the two can never
/// drift. `ENABLE_EXTENDED_FLAGS` must accompany any quick-edit change for the
/// console to honor it.
fn input_mode(saved: u32, mouse: bool) -> u32 {
    let base = (saved
        & !(ENABLE_ECHO_INPUT
            | ENABLE_LINE_INPUT
            | ENABLE_PROCESSED_INPUT
            | ENABLE_QUICK_EDIT_MODE))
        | ENABLE_VIRTUAL_TERMINAL_INPUT
        | ENABLE_EXTENDED_FLAGS;
    if mouse {
        base | ENABLE_MOUSE_INPUT
    } else {
        base | ENABLE_QUICK_EDIT_MODE
    }
}

#[cfg(test)]
mod mode_tests {
    use super::*;

    #[test]
    fn raw_output_keeps_a_bare_line_feed_a_line_feed() {
        let saved = 0x0001 | 0x0002; // processed, wrap at end of line
        let m = output_mode(saved, true);
        assert_eq!(m & DISABLE_NEWLINE_AUTO_RETURN, DISABLE_NEWLINE_AUTO_RETURN);
        assert_eq!(
            m & ENABLE_VIRTUAL_TERMINAL_PROCESSING,
            ENABLE_VIRTUAL_TERMINAL_PROCESSING
        );
        assert_eq!(m & 0x0002, 0x0002, "the console's own bits kept");
        assert_eq!(
            output_mode(saved, false) & DISABLE_NEWLINE_AUTO_RETURN,
            0,
            "the fallback for a console that refuses it"
        );
    }
}
