//! Streaming byte-level terminal input parser.
//!
//! Handles UTF-8 characters, CSI navigation keys, and SGR 1006 mouse wheel
//! events with burst coalescing. Guaranteed panic-free, chunk-split invariant,
//! and bounded in memory even on adversarial/truncated escape streams.

/// Logical keyboard events consumed by the TUI state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEvent {
    Char(char),
    Enter,
    Esc,
    Backspace,
    Up,
    Down,
    Left,
    Right,
    Tab,
    Home,
    End,
    PgUp,
    PgDn,
    CtrlC,
    CtrlD,
    CtrlK,
    CtrlN,
    CtrlP,
    CtrlU,
    CtrlW,
}

/// Decoded terminal input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    Key(KeyEvent),
    WheelUp(u16),
    WheelDown(u16),
    Click { col: u16, row: u16 },
}

/// Hard upper bound on internal byte buffer to prevent unbounded growth on malformed streams.
pub const MAX_INPUT_BUF: usize = 4096;

/// Incremental, chunk-invariant byte parser with SGR 1006 scroll coalescing.
#[derive(Debug, Default)]
pub struct InputParser {
    buf: Vec<u8>,
}

impl InputParser {
    #[must_use]
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Current buffered byte count (always `<= MAX_INPUT_BUF`).
    #[must_use]
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// Feed raw bytes read from the terminal and decode all complete events.
    ///
    /// Consecutive mouse wheel events within the same batch are coalesced into
    /// a single net `WheelUp(n)` or `WheelDown(n)` event (or dropped if they cancel out).
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<InputEvent> {
        let mut raw_events = Vec::new();
        for chunk in bytes.chunks(MAX_INPUT_BUF) {
            if self.buf.len() + chunk.len() > MAX_INPUT_BUF {
                let overflow = self.buf.len() + chunk.len() - MAX_INPUT_BUF;
                let drain_n = overflow.min(self.buf.len());
                self.buf.drain(..drain_n);
            }
            self.buf.extend_from_slice(chunk);
            self.drain_complete(&mut raw_events);
        }
        coalesce_wheel_events(raw_events)
    }

    /// Flush a lone pending `0x1B` byte after the ESC disambiguation timeout expires.
    pub fn flush_pending_esc(&mut self) -> Option<InputEvent> {
        if self.buf.len() == 1 && self.buf[0] == 0x1b {
            self.buf.clear();
            Some(InputEvent::Key(KeyEvent::Esc))
        } else {
            None
        }
    }

    fn drain_complete(&mut self, out: &mut Vec<InputEvent>) {
        loop {
            match self.pop_one() {
                PopResult::Event(ev) => out.push(ev),
                PopResult::Ignored => {}
                PopResult::NeedMore => break,
            }
        }
    }

    fn pop_one(&mut self) -> PopResult {
        if self.buf.is_empty() {
            return PopResult::NeedMore;
        }
        let b0 = self.buf[0];

        match b0 {
            0x7f | 0x08 => {
                self.buf.remove(0);
                return PopResult::Event(InputEvent::Key(KeyEvent::Backspace));
            }
            0x09 => {
                self.buf.remove(0);
                return PopResult::Event(InputEvent::Key(KeyEvent::Tab));
            }
            0x0d | 0x0a => {
                self.buf.remove(0);
                return PopResult::Event(InputEvent::Key(KeyEvent::Enter));
            }
            0x03 => {
                self.buf.remove(0);
                return PopResult::Event(InputEvent::Key(KeyEvent::CtrlC));
            }
            0x04 => {
                self.buf.remove(0);
                return PopResult::Event(InputEvent::Key(KeyEvent::CtrlD));
            }
            0x0b => {
                self.buf.remove(0);
                return PopResult::Event(InputEvent::Key(KeyEvent::CtrlK));
            }
            0x0e => {
                self.buf.remove(0);
                return PopResult::Event(InputEvent::Key(KeyEvent::CtrlN));
            }
            0x10 => {
                self.buf.remove(0);
                return PopResult::Event(InputEvent::Key(KeyEvent::CtrlP));
            }
            0x15 => {
                self.buf.remove(0);
                return PopResult::Event(InputEvent::Key(KeyEvent::CtrlU));
            }
            0x17 => {
                self.buf.remove(0);
                return PopResult::Event(InputEvent::Key(KeyEvent::CtrlW));
            }
            0x1b => return self.pop_escape(),
            _ => {}
        }

        // Single-byte ASCII
        if b0 < 0x80 {
            self.buf.remove(0);
            return PopResult::Event(InputEvent::Key(KeyEvent::Char(char::from(b0))));
        }

        // Multi-byte UTF-8
        let need = utf8_width(b0);
        if need == 0 {
            // Invalid UTF-8 leading byte; discard.
            self.buf.remove(0);
            return PopResult::Ignored;
        }
        if self.buf.len() < need {
            return PopResult::NeedMore;
        }
        let slice = &self.buf[..need];
        let parsed = core::str::from_utf8(slice)
            .ok()
            .and_then(|s| s.chars().next());
        if let Some(ch) = parsed {
            self.buf.drain(..need);
            PopResult::Event(InputEvent::Key(KeyEvent::Char(ch)))
        } else {
            // Invalid continuation byte; drop only leading byte so following ASCII survives.
            self.buf.remove(0);
            PopResult::Ignored
        }
    }

    fn pop_escape(&mut self) -> PopResult {
        if self.buf.len() == 1 {
            return PopResult::NeedMore;
        }
        if self.buf[1] != b'[' {
            // Bare ESC followed by another key: emit ESC and keep the following byte.
            self.buf.remove(0);
            return PopResult::Event(InputEvent::Key(KeyEvent::Esc));
        }

        // CSI sequence: `\x1b[` ... final byte in 0x40..=0x7E
        if self.buf.len() == 2 {
            return PopResult::NeedMore;
        }

        // SGR 1006 mouse: `\x1b[<btn;x;yM` or `m`
        if self.buf[2] == b'<' {
            return self.pop_sgr_mouse();
        }

        // Scan for CSI final byte (cap at 32 bytes to prevent malformed sequences from stalling).
        let scan_lim = self.buf.len().min(32);
        for i in 2..scan_lim {
            let b = self.buf[i];
            if (0x40..=0x7e).contains(&b) {
                let seq = self.buf[2..=i].to_vec();
                self.buf.drain(..=i);
                return decode_csi(&seq);
            }
            if !b.is_ascii_digit() && b != b';' && b != b'?' {
                // Malformed CSI: discard ESC and keep scanning.
                self.buf.remove(0);
                return PopResult::Event(InputEvent::Key(KeyEvent::Esc));
            }
        }
        if self.buf.len() >= 32 {
            // Overlong CSI sequence; discard cleanly.
            self.buf.drain(..32);
            return PopResult::Ignored;
        }
        PopResult::NeedMore
    }

    fn pop_sgr_mouse(&mut self) -> PopResult {
        let scan_lim = self.buf.len().min(32);
        for i in 3..scan_lim {
            let b = self.buf[i];
            if b == b'M' || b == b'm' {
                let is_press = b == b'M';
                let body = self.buf[3..i].to_vec();
                self.buf.drain(..=i);
                if let Some((btn, col, row)) = parse_sgr_mouse(&body) {
                    return match btn {
                        0 if is_press => PopResult::Event(InputEvent::Click { col, row }),
                        64 => PopResult::Event(InputEvent::WheelUp(1)),
                        65 => PopResult::Event(InputEvent::WheelDown(1)),
                        _ => PopResult::Ignored,
                    };
                }
                return PopResult::Ignored;
            }
            if !b.is_ascii_digit() && b != b';' {
                // Malformed SGR mouse sequence; drop ESC.
                self.buf.remove(0);
                return PopResult::Ignored;
            }
        }
        if self.buf.len() >= 32 {
            self.buf.drain(..32);
            return PopResult::Ignored;
        }
        PopResult::NeedMore
    }
}

enum PopResult {
    Event(InputEvent),
    Ignored,
    NeedMore,
}

fn utf8_width(b0: u8) -> usize {
    if (0xc2..=0xdf).contains(&b0) {
        2
    } else if (0xe0..=0xef).contains(&b0) {
        3
    } else if (0xf0..=0xf4).contains(&b0) {
        4
    } else {
        0
    }
}

fn decode_csi(seq: &[u8]) -> PopResult {
    match seq {
        b"A" => PopResult::Event(InputEvent::Key(KeyEvent::Up)),
        b"B" => PopResult::Event(InputEvent::Key(KeyEvent::Down)),
        b"C" => PopResult::Event(InputEvent::Key(KeyEvent::Right)),
        b"D" => PopResult::Event(InputEvent::Key(KeyEvent::Left)),
        b"H" | b"1~" => PopResult::Event(InputEvent::Key(KeyEvent::Home)),
        b"F" | b"4~" => PopResult::Event(InputEvent::Key(KeyEvent::End)),
        b"5~" => PopResult::Event(InputEvent::Key(KeyEvent::PgUp)),
        b"6~" => PopResult::Event(InputEvent::Key(KeyEvent::PgDn)),
        _ => PopResult::Ignored,
    }
}

fn parse_sgr_mouse(body: &[u8]) -> Option<(u16, u16, u16)> {
    let s = core::str::from_utf8(body).ok()?;
    let mut parts = s.split(';');
    let btn = parts.next()?.parse::<u16>().ok()?;
    let col = parts.next()?.parse::<u16>().ok()?;
    let row = parts.next()?.parse::<u16>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((btn, col, row))
}

fn coalesce_wheel_events(events: Vec<InputEvent>) -> Vec<InputEvent> {
    let mut out: Vec<InputEvent> = Vec::with_capacity(events.len());
    let mut net_wheel: i32 = 0;

    let flush_wheel = |net: &mut i32, out: &mut Vec<InputEvent>| {
        if *net > 0 {
            out.push(InputEvent::WheelDown((*net).min(i32::from(u16::MAX)) as u16));
        } else if *net < 0 {
            out.push(InputEvent::WheelUp((-*net).min(i32::from(u16::MAX)) as u16));
        }
        *net = 0;
    };

    for ev in events {
        match ev {
            InputEvent::WheelDown(n) => net_wheel = net_wheel.saturating_add(i32::from(n)),
            InputEvent::WheelUp(n) => net_wheel = net_wheel.saturating_sub(i32::from(n)),
            other => {
                flush_wheel(&mut net_wheel, &mut out);
                out.push(other);
            }
        }
    }
    flush_wheel(&mut net_wheel, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_sgr_mouse_wheel_bursts() {
        let mut p = InputParser::new();
        let evs = p.feed(b"\x1b[<65;10;20M\x1b[<65;10;20M\x1b[<64;10;20M");
        assert_eq!(evs, vec![InputEvent::WheelDown(1)]);

        // Equal up and down cancel out cleanly.
        assert_eq!(p.feed(b"\x1b[<65;1;1M\x1b[<64;1;1M"), vec![]);
    }

    #[test]
    fn handles_split_csi_and_utf8_across_chunks() {
        let mut p = InputParser::new();
        let stream = "\x1b[A\x1b[5~\x1b[<64;12;34M隙".as_bytes();
        let mut got = Vec::new();
        for b in stream {
            got.extend(p.feed(&[*b]));
        }
        assert_eq!(
            got,
            vec![
                InputEvent::Key(KeyEvent::Up),
                InputEvent::Key(KeyEvent::PgUp),
                InputEvent::WheelUp(1),
                InputEvent::Key(KeyEvent::Char('隙')),
            ]
        );
    }

    #[test]
    fn flushes_standalone_esc_and_bounds_buffer() {
        let mut p = InputParser::new();
        assert_eq!(p.feed(b"\x1b"), vec![]);
        assert_eq!(p.flush_pending_esc(), Some(InputEvent::Key(KeyEvent::Esc)));
        assert_eq!(p.flush_pending_esc(), None);

        // Adversarial overlong CSI does not stall or grow buffer unboundedly.
        let junk = vec![b'1'; 5000];
        let _ = p.feed(b"\x1b[");
        let _ = p.feed(&junk);
        assert!(p.buffered_len() <= MAX_INPUT_BUF);
    }

    #[test]
    fn decodes_ctrl_k_and_ctrl_w() {
        let mut p = InputParser::new();
        assert_eq!(
            p.feed(&[0x0b, 0x17]),
            vec![
                InputEvent::Key(KeyEvent::CtrlK),
                InputEvent::Key(KeyEvent::CtrlW),
            ]
        );
    }

    #[test]
    fn decodes_left_right_tab_and_mouse_click() {
        let mut p = InputParser::new();
        assert_eq!(
            p.feed(b"\x1b[D\x1b[C\t\x1b[<0;12;8M\x1b[<0;12;8m"),
            vec![
                InputEvent::Key(KeyEvent::Left),
                InputEvent::Key(KeyEvent::Right),
                InputEvent::Key(KeyEvent::Tab),
                InputEvent::Click { col: 12, row: 8 },
            ]
        );
    }
}
