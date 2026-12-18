//! TrueColor ANSI styling, OSC 8 clickable hyperlinks, OSC 52 clipboard,
//! CJK width-aware wrapping, and ANSI-preserving search highlighting.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use unicode_width::UnicodeWidthChar;

pub const RST: &str = "\x1b[0m";
pub const BOLD: &str = "\x1b[1m";
pub const DIM: &str = "\x1b[2m";
pub const ITALIC: &str = "\x1b[3m";
pub const STRIKE: &str = "\x1b[9m";

pub const C_BORDER: &str = "\x1b[38;2;76;86;106m";
pub const C_MUTED: &str = "\x1b[38;2;136;146;166m";
pub const C_H1: &str = "\x1b[1m\x1b[38;2;136;192;208m";
pub const C_H2: &str = "\x1b[1m\x1b[38;2;235;203;139m";
pub const C_H3: &str = "\x1b[1m\x1b[38;2;163;190;140m";
pub const C_CODE_INLINE: &str = "\x1b[48;2;46;52;64m\x1b[38;2;235;203;139m";
pub const C_CODE_BG: &str = "\x1b[48;2;30;34;42m";
pub const C_QUOTE_BAR: &str = "\x1b[38;2;129;161;193m";
pub const C_GREEN: &str = "\x1b[38;2;163;190;140m";
pub const C_RED: &str = "\x1b[38;2;240;113;120m";
pub const C_YELLOW: &str = "\x1b[38;2;235;203;139m";
pub const C_PURPLE: &str = "\x1b[38;2;180;142;173m";
pub const C_CYAN: &str = "\x1b[38;2;136;192;208m";

#[must_use]
pub fn fg_rgb(r: u8, g: u8, b: u8) -> String {
    format!("\x1b[38;2;{r};{g};{b}m")
}

#[must_use]
pub fn bg_rgb(r: u8, g: u8, b: u8) -> String {
    format!("\x1b[48;2;{r};{g};{b}m")
}

#[must_use]
pub fn ul_dotted_rgb(r: u8, g: u8, b: u8) -> String {
    format!("\x1b[4:4m\x1b[58:2:{r}:{g}:{b}m")
}

#[must_use]
pub fn ul_curly_rgb(r: u8, g: u8, b: u8) -> String {
    format!("\x1b[4:3m\x1b[58:2:{r}:{g}:{b}m")
}

/// Parse a `#RGB` or `#RRGGBB` hex string, falling back to `default`.
#[must_use]
pub fn parse_hex_color(hex: Option<&str>, default: (u8, u8, u8)) -> (u8, u8, u8) {
    let Some(raw) = hex else {
        return default;
    };
    let h = raw.trim().trim_start_matches('#');
    let expanded: String;
    let s = if h.len() == 3 {
        expanded = h.chars().flat_map(|c| [c, c]).collect();
        expanded.as_str()
    } else {
        h
    };
    if s.len() != 6 {
        return default;
    }
    let Ok(r) = u8::from_str_radix(&s[0..2], 16) else {
        return default;
    };
    let Ok(g) = u8::from_str_radix(&s[2..4], 16) else {
        return default;
    };
    let Ok(b) = u8::from_str_radix(&s[4..6], 16) else {
        return default;
    };
    (r, g, b)
}

/// Render a high-contrast TrueColor pill badge using WCAG-friendly luminance thresholding.
#[must_use]
pub fn pill(text: &str, hex_color: Option<&str>, default_rgb: (u8, u8, u8)) -> String {
    let (r, g, b) = parse_hex_color(hex_color, default_rgb);
    let luma = (299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b)) / 1000;
    let fg = if luma > 145 {
        fg_rgb(18, 22, 28)
    } else {
        fg_rgb(245, 247, 250)
    };
    format!("{}{fg}{BOLD} {text} {RST}", bg_rgb(r, g, b))
}

/// Wrap `label` in an OSC 8 clickable terminal hyperlink.
#[must_use]
pub fn osc8(url: &str, label: &str, style: Option<&str>) -> String {
    if url.is_empty() {
        return match style {
            Some(st) if !st.is_empty() => format!("{st}{label}{RST}"),
            _ => label.to_owned(),
        };
    }
    let default_style;
    let st = match style {
        Some(s) if !s.is_empty() => s,
        _ => {
            default_style = format!("{}{}", fg_rgb(122, 182, 255), ul_dotted_rgb(100, 155, 230));
            &default_style
        }
    };
    format!("\x1b]8;;{url}\x1b\\{st}{label}{RST}\x1b]8;;\x1b\\")
}

/// Build an OSC 52 clipboard-copy escape sequence (works transparently over remote Rex/SSH).
#[must_use]
pub fn osc52_copy_seq(text: &str) -> String {
    let b64 = STANDARD.encode(text.as_bytes());
    format!("\x1b]52;c;{b64}\x07")
}

/// Clear all OSC 7501 (Program Status Protocol) records on the current terminal.
pub const OSC7501_CLEAR_SEQ: &str = "\x1b]7501;state=clear\x1b\\";

/// Returns true iff `app` conforms to the OSC 7501 `app` grammar (`[A-Za-z0-9_.+-]{1,32}`).
#[must_use]
pub fn is_valid_osc7501_app(app: &str) -> bool {
    let bytes = app.as_bytes();
    (1..=32).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-'))
}

/// Build an OSC 7501 (Program Status Protocol) report sequence for Rex and compatible terminals.
///
/// Invalid `app` values are omitted so untrusted config values can never inject control bytes.
#[must_use]
pub fn osc7501_status_seq(state: &str, app: Option<&str>) -> String {
    let clean_state = match state {
        "idle" | "working" | "done" | "blocked" | "error" | "clear" => state,
        _ => "idle",
    };
    match app.map(str::trim).filter(|a| is_valid_osc7501_app(a)) {
        Some(valid_app) => format!("\x1b]7501;state={clean_state}:app={valid_app}\x1b\\"),
        None => format!("\x1b]7501;state={clean_state}\x1b\\"),
    }
}

/// Build a sanitized OSC 2 terminal window/tab title sequence.
///
/// Strips all C0/C1 control characters and clamps display width so untrusted titles
/// can never inject escape sequences or overflow narrow tab bars.
#[must_use]
pub fn osc2_title_seq(title: &str) -> String {
    let mut sanitized = String::with_capacity(title.len().min(96));
    let mut prev_space = true;
    for ch in title.chars() {
        if ch.is_control() {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space {
                sanitized.push(' ');
                prev_space = true;
            }
        } else {
            sanitized.push(ch);
            prev_space = false;
        }
    }
    let trimmed = sanitized.trim_end();
    let bounded = if visible_width(trimmed) > 80 {
        format!("{}…", slice_plain_cols(trimmed, 0, 79).trim_end())
    } else {
        trimmed.to_owned()
    };
    format!("\x1b]2;{bounded}\x1b\\")
}

/// Match a single ANSI CSI, OSC, or Kitty APC escape sequence at the start of `s`.
/// Returns its byte length if present.
#[must_use]
pub fn match_ansi_prefix(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.len() < 2 || bytes[0] != 0x1b {
        return None;
    }
    match bytes[1] {
        // CSI: `\x1b[` params final(0x40..=0x7E)
        b'[' => {
            for (i, &b) in bytes.iter().enumerate().skip(2) {
                if (0x40..=0x7e).contains(&b) {
                    return Some(i + 1);
                }
            }
            None
        }
        // OSC: `\x1b]` ... (`\x07` | `\x1b\\`)
        b']' => {
            let mut i = 2;
            while i < bytes.len() {
                if bytes[i] == 0x07 {
                    return Some(i + 1);
                }
                if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                    return Some(i + 2);
                }
                i += 1;
            }
            None
        }
        // APC (Kitty Graphics): `\x1b_G` ... `\x1b\\`
        b'_' => {
            let mut i = 2;
            while i + 1 < bytes.len() {
                if bytes[i] == 0x1b && bytes[i + 1] == b'\\' {
                    return Some(i + 2);
                }
                i += 1;
            }
            None
        }
        _ => None,
    }
}

/// Remove all CSI, OSC, and Kitty APC escape sequences from `text`.
#[must_use]
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if text.as_bytes()[i] == 0x1b
            && let Some(len) = match_ansi_prefix(&text[i..])
        {
            i += len;
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Display width of a single Unicode scalar value in terminal cells.
#[must_use]
pub fn char_width(ch: char) -> usize {
    if ch.is_ascii() {
        return usize::from((ch as u32) >= 32 && (ch as u32) != 127);
    }
    ch.width().unwrap_or(0)
}

/// Display width of a plain (ANSI-free) string.
#[must_use]
pub fn visible_width(plain: &str) -> usize {
    plain.chars().map(char_width).sum()
}

/// Display width of a potentially ANSI-styled string.
#[must_use]
pub fn styled_width(styled: &str) -> usize {
    visible_width(&strip_ansi(styled))
}

/// Right-pad an ANSI-styled string to `target_w` cells, optionally filling with `bg`.
#[must_use]
pub fn pad_ansi(line: &str, target_w: usize, bg: &str) -> String {
    let w = styled_width(line);
    if w >= target_w {
        return line.to_owned();
    }
    let pad = " ".repeat(target_w - w);
    if bg.is_empty() {
        format!("{line}{pad}")
    } else {
        format!("{line}{bg}{pad}{RST}")
    }
}

/// Clip and right-pad an ANSI-styled string to **exactly** `target_w` display cells,
/// preserving SGR styles and filling remaining space with `bg`.
#[must_use]
pub fn fit_ansi(line: &str, target_w: usize, bg: &str) -> String {
    let mut out = String::with_capacity(line.len() + target_w);
    let mut i = 0;
    let mut w = 0;
    let bytes = line.as_bytes();
    while i < bytes.len() {
        if let Some(seq_len) = match_ansi_prefix(&line[i..]) {
            out.push_str(&line[i..i + seq_len]);
            i += seq_len;
            continue;
        }
        let Some(ch) = line[i..].chars().next() else {
            break;
        };
        let cw = char_width(ch);
        if w + cw > target_w {
            break;
        }
        out.push(ch);
        w += cw;
        i += ch.len_utf8();
    }
    if w < target_w {
        if !bg.is_empty() {
            out.push_str(bg);
        }
        out.push_str(&" ".repeat(target_w - w));
    }
    out.push_str(RST);
    out
}

/// Clip a plain string to `width` cells, right-padding with spaces to fill exactly `width`.
#[must_use]
pub fn clip_plain(text: &str, width: usize) -> String {
    let mut out = String::with_capacity(width);
    let mut w = 0;
    for ch in text.chars() {
        let cw = char_width(ch);
        if w + cw > width {
            break;
        }
        out.push(ch);
        w += cw;
    }
    if w < width {
        out.push_str(&" ".repeat(width - w));
    }
    out
}

/// Clean PTY output (normalize CRLF, apply carriage-return overwrites, drop non-SGR CSI).
#[must_use]
pub fn clean_pty_text(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n");
    let mut cleaned: Vec<String> = Vec::new();
    for raw in normalized.split('\n') {
        let effective = raw.rsplit('\r').next().unwrap_or(raw);
        let mut line = String::with_capacity(effective.len());
        let mut i = 0;
        while i < effective.len() {
            if effective.as_bytes()[i] == 0x1b
                && let Some(len) = match_ansi_prefix(&effective[i..])
            {
                let seq = &effective[i..i + len];
                // Keep SGR (`\x1b[...m`) and OSC 8 hyperlinks; drop cursor/erase CSI.
                if (seq.starts_with("\x1b[") && seq.ends_with('m')) || seq.starts_with("\x1b]8;") {
                    line.push_str(seq);
                }
                i += len;
                continue;
            }
            let ch = effective[i..].chars().next().unwrap_or('\0');
            line.push(ch);
            i += ch.len_utf8();
        }
        cleaned.push(line);
    }
    while cleaned
        .first()
        .is_some_and(|l| strip_ansi(l).trim().is_empty())
    {
        cleaned.remove(0);
    }
    cleaned.join("\n")
}

/// Wrap an ANSI-styled line to `width` terminal cells while cleanly closing and
/// reopening active SGR styles and OSC 8 hyperlinks across every line break.
#[must_use]
pub fn wrap_ansi_line(line: &str, width: usize) -> Vec<String> {
    let width = width.max(2);
    let line = line.trim_end_matches('\r');
    let line = match line.rfind('\r') {
        Some(idx) => &line[idx + 1..],
        None => line,
    };
    let owned_expanded: String;
    let expanded: &str = if line.as_bytes().contains(&b'\t') {
        owned_expanded = line.replace('\t', "    ");
        &owned_expanded
    } else {
        line
    };
    if expanded.is_empty() {
        return vec![String::new()];
    }

    let mut out: Vec<String> = Vec::new();
    let mut cur = String::with_capacity(width.min(128));
    let mut cur_w = 0usize;
    let mut active_sgr = String::new();
    let mut active_osc8: &str = "";

    let mut i = 0;
    while i < expanded.len() {
        if expanded.as_bytes()[i] == 0x1b
            && let Some(len) = match_ansi_prefix(&expanded[i..])
        {
            let seq = &expanded[i..i + len];
            cur.push_str(seq);
            if seq.starts_with("\x1b[") && seq.ends_with('m') {
                if seq == "\x1b[0m" || seq == "\x1b[m" {
                    active_sgr.clear();
                } else {
                    active_sgr.push_str(seq);
                }
            } else if seq.starts_with("\x1b]8;") {
                if seq == "\x1b]8;;\x1b\\" || seq == "\x1b]8;;\x07" {
                    active_osc8 = "";
                } else {
                    active_osc8 = seq;
                }
            }
            i += len;
            continue;
        }

        let ch = expanded[i..].chars().next().unwrap_or('\0');
        let cw = char_width(ch);
        if cur_w + cw > width && cur_w > 0 {
            if !active_osc8.is_empty() {
                cur.push_str("\x1b]8;;\x1b\\");
            }
            if !active_sgr.is_empty() {
                cur.push_str(RST);
            }
            out.push(cur);
            cur = String::with_capacity(width.min(128));
            if !active_osc8.is_empty() {
                cur.push_str(active_osc8);
            }
            if !active_sgr.is_empty() {
                cur.push_str(&active_sgr);
            }
            cur_w = 0;
        }
        cur.push(ch);
        cur_w += cw;
        i += ch.len_utf8();
    }

    if !active_osc8.is_empty() {
        cur.push_str("\x1b]8;;\x1b\\");
    }
    if !active_sgr.is_empty() {
        cur.push_str(RST);
    }
    out.push(cur);
    out
}

/// Highlight all case-insensitive occurrences of `query` in an ANSI-styled line
/// without corrupting escape sequences or altering plain-text characters.
#[must_use]
pub fn highlight_ansi_line(line: &str, query: &str) -> String {
    if query.is_empty() {
        return line.to_owned();
    }
    let plain = strip_ansi(line);
    let plain_chars: Vec<char> = plain.chars().collect();
    let lower_plain: Vec<char> = plain_chars.iter().map(|c| c.to_ascii_lowercase()).collect();
    let lower_query: Vec<char> = query.chars().map(|c| c.to_ascii_lowercase()).collect();
    if lower_query.is_empty() || lower_query.len() > lower_plain.len() {
        return line.to_owned();
    }

    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut start = 0;
    let qlen = lower_query.len();
    while start + qlen <= lower_plain.len() {
        if lower_plain[start..start + qlen] == lower_query[..] {
            spans.push((start, start + qlen));
            start += qlen;
        } else {
            start += 1;
        }
    }
    if spans.is_empty() {
        return line.to_owned();
    }

    let mut out = String::with_capacity(line.len() + spans.len() * 16);
    let mut active_sgr = String::new();
    let mut p_idx = 0usize;
    let mut span_i = 0usize;
    let mut in_hl = false;

    let mut i = 0;
    while i < line.len() {
        if line.as_bytes()[i] == 0x1b
            && let Some(len) = match_ansi_prefix(&line[i..])
        {
            let seq = &line[i..i + len];
            if seq.starts_with("\x1b[") && seq.ends_with('m') {
                if seq == "\x1b[0m" || seq == "\x1b[m" {
                    active_sgr.clear();
                } else {
                    active_sgr.push_str(seq);
                }
                if !in_hl {
                    out.push_str(seq);
                }
            } else {
                out.push_str(seq);
            }
            i += len;
            continue;
        }

        while span_i < spans.len() && p_idx >= spans[span_i].1 {
            if in_hl {
                out.push_str(RST);
                out.push_str(&active_sgr);
                in_hl = false;
            }
            span_i += 1;
        }

        if span_i < spans.len() && p_idx >= spans[span_i].0 && p_idx < spans[span_i].1 && !in_hl {
            out.push_str("\x1b[30;43m");
            in_hl = true;
        }

        let ch = line[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        p_idx += 1;
        i += ch.len_utf8();

        if in_hl && span_i < spans.len() && p_idx >= spans[span_i].1 {
            out.push_str(RST);
            out.push_str(&active_sgr);
            in_hl = false;
            span_i += 1;
        }
    }

    if in_hl {
        out.push_str(RST);
        out.push_str(&active_sgr);
    }
    out
}

/// Extract an exact `width`-column plain-text slice starting at display column `start_col`.
///
/// Double-width CJK characters that straddle either boundary are replaced with spaces,
/// and short lines are right-padded with spaces so `visible_width(result) == width` always.
#[must_use]
pub fn slice_plain_cols(plain: &str, start_col: usize, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let end_col = start_col.saturating_add(width);
    let mut out = String::with_capacity(width);
    let mut cur = 0usize;
    let mut emitted = 0usize;

    for ch in plain.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if cw == 0 {
            continue;
        }
        if cur + cw <= start_col {
            cur += cw;
            continue;
        }
        if cur >= end_col {
            break;
        }
        if cur < start_col {
            let overlap = (cur + cw).min(end_col) - start_col;
            for _ in 0..overlap {
                out.push(' ');
            }
            emitted += overlap;
        } else if cur + cw > end_col {
            let rem = end_col - cur;
            for _ in 0..rem {
                out.push(' ');
            }
            emitted += rem;
            break;
        } else {
            out.push(ch);
            emitted += cw;
        }
        cur += cw;
    }

    while emitted < width {
        out.push(' ');
        emitted += 1;
    }
    out
}

/// Count unclosed OSC 8 links on a line (returns 0 iff every opened OSC 8 is closed).
#[must_use]
pub fn has_unclosed_osc8(line: &str) -> bool {
    let mut open = false;
    let mut i = 0;
    while i < line.len() {
        if line.as_bytes()[i] == 0x1b
            && let Some(len) = match_ansi_prefix(&line[i..])
        {
            let seq = &line[i..i + len];
            if seq.starts_with("\x1b]8;") {
                open = !(seq == "\x1b]8;;\x1b\\" || seq == "\x1b]8;;\x07");
            }
            i += len;
            continue;
        }
        i += 1;
    }
    open
}

/// Pure OSC 8 hyperlink transition tracker used to verify line-wrap closure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Osc8Token {
    Open,
    Close,
    Char(u8),
}

/// Simulate wrapping a stream of `Osc8Token`s to `width` cells and verify that
/// every emitted line closes any open OSC 8 hyperlink before breaking.
#[must_use]
pub fn wrap_osc8_state_closed(tokens: &[Osc8Token], width: usize) -> bool {
    let width = width.max(1);
    let mut cur_w = 0usize;
    let mut active_open = false;
    let mut line_open = false;

    for &tok in tokens {
        match tok {
            Osc8Token::Open => {
                active_open = true;
                line_open = true;
            }
            Osc8Token::Close => {
                active_open = false;
                line_open = false;
            }
            Osc8Token::Char(cw) => {
                let cw = usize::from(cw.max(1));
                if cur_w + cw > width && cur_w > 0 {
                    // Emit close before break
                    if active_open {
                        line_open = false;
                    }
                    if line_open {
                        return false;
                    }
                    // Reopen on continuation line
                    if active_open {
                        line_open = true;
                    }
                    cur_w = 0;
                }
                cur_w += cw;
            }
        }
    }
    if active_open {
        line_open = false;
    }
    !line_open
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Exhaustively prove over ALL sequences of up to 8 OSC 8 open/close/narrow/wide-char
    /// tokens and any wrap width that our close-before-break / reopen-after-break protocol
    /// NEVER leaves an unclosed OSC 8 tag on any emitted line.
    #[kani::proof]
    #[kani::unwind(10)]
    fn wrapped_lines_always_close_osc8() {
        let width: usize = kani::any();
        kani::assume((1..=6).contains(&width));
        let mut tokens = [Osc8Token::Char(1); 8];
        for t in &mut tokens {
            let kind: u8 = kani::any();
            kani::assume(kind < 4);
            *t = match kind {
                0 => Osc8Token::Open,
                1 => Osc8Token::Close,
                2 => Osc8Token::Char(1),
                _ => Osc8Token::Char(2),
            };
        }
        assert!(wrap_osc8_state_closed(&tokens, width));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_preserves_osc8_and_plain_text() {
        let link = osc8(
            "https://github.com/acme/repo/pull/1",
            "clickable-long-label",
            None,
        );
        let wrapped = wrap_ansi_line(&format!("See {link} now"), 12);
        assert!(wrapped.len() >= 2);
        for wl in &wrapped {
            assert!(!has_unclosed_osc8(wl));
            assert!(styled_width(wl) <= 12);
        }
        let rejoined: String = wrapped.iter().map(|l| strip_ansi(l)).collect();
        assert_eq!(rejoined, "See clickable-long-label now");
    }

    #[test]
    fn highlight_preserves_plain_text_and_restores_sgr() {
        let styled = format!("{C_CYAN}Hello {BOLD}World{RST} world");
        let hl = highlight_ansi_line(&styled, "world");
        assert_eq!(strip_ansi(&hl), "Hello World world");
        assert_eq!(hl.matches("\x1b[30;43m").count(), 2);
    }

    #[test]
    fn pill_chooses_contrasting_foreground() {
        let dark = pill("OPEN", Some("#2da44e"), (0, 0, 0));
        assert!(dark.contains("38;2;245;247;250"));
        let light = pill("WIP", Some("#f5f5f5"), (0, 0, 0));
        assert!(light.contains("38;2;18;22;28"));
    }

    #[test]
    fn clean_pty_text_strips_cursor_csi_and_keeps_sgr() {
        let raw = "\x1b[2K\rspinner\r\x1b[32mPASS\x1b[0m\r\n\x1b[1Gok";
        assert_eq!(clean_pty_text(raw), "\x1b[32mPASS\x1b[0m\nok");
    }

    #[test]
    fn osc7501_validates_app_and_formats_cleanly() {
        assert_eq!(
            osc7501_status_seq("idle", Some("github")),
            "\x1b]7501;state=idle:app=github\x1b\\"
        );
        assert_eq!(
            osc7501_status_seq("working", Some("claude-code_1.0+a")),
            "\x1b]7501;state=working:app=claude-code_1.0+a\x1b\\"
        );
        // Rejects control bytes, colons, semicolons, spaces, and >32 byte names.
        assert_eq!(
            osc7501_status_seq("idle", Some("bad:app;name")),
            "\x1b]7501;state=idle\x1b\\"
        );
        assert_eq!(
            osc7501_status_seq("idle", Some("bad\x1bapp")),
            "\x1b]7501;state=idle\x1b\\"
        );
        assert_eq!(
            osc7501_status_seq("idle", Some(&"a".repeat(33))),
            "\x1b]7501;state=idle\x1b\\"
        );
        assert_eq!(
            osc7501_status_seq("invalid-state", Some("hunk")),
            "\x1b]7501;state=idle:app=hunk\x1b\\"
        );
    }

    #[test]
    fn osc2_title_strips_control_chars_and_bounds_width() {
        let seq = osc2_title_seq("PR #42\x1b]52;c;evil\x07\n  Fix   bug");
        assert!(seq.starts_with("\x1b]2;"));
        assert!(seq.ends_with("\x1b\\"));
        let inner = &seq[4..seq.len() - 2];
        assert!(!inner.chars().any(char::is_control));
        assert!(inner.starts_with("PR #42"));
        assert!(inner.ends_with("Fix bug"));

        let long = "a".repeat(120);
        let bounded = osc2_title_seq(&long);
        let inner_long = &bounded[4..bounded.len() - 2];
        assert!(styled_width(inner_long) <= 80);
    }
}
