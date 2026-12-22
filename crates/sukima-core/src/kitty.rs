//! Kitty Graphics Protocol framing, pixel-aware cell sizing, and DEC 2026 frame assembly.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

/// Maximum base64 payload size per Kitty graphics escape chunk.
pub const KITTY_CHUNK_SIZE: usize = 4096;

/// Image dimensions in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageDims {
    pub width: u32,
    pub height: u32,
}

/// Single terminal cell size in pixels (0 means unknown; falls back to 1:2 aspect ratio).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellMetrics {
    pub px_w: u16,
    pub px_h: u16,
}

/// Planned inline Kitty image placement inside a rendered document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImagePlacement {
    pub url: String,
    pub start_line: usize,
    pub cols: u16,
    pub rows: u16,
    /// 1-based terminal column offset.
    pub col_offset: u16,
    /// Native pixel dimensions of the transmitted image (used for vertical viewport cropping).
    pub img_dims: ImageDims,
}

/// Compute terminal `(cols, rows)` box for an inline image.
///
/// Uses real cell pixel dimensions when available (from `TIOCGWINSZ`), otherwise
/// defaults to a standard 1:2 cell aspect ratio. Guaranteed overflow-free and
/// strictly bounded by `(max_cols, max_rows)`.
#[must_use]
pub fn calc_cell_box(
    dims: ImageDims,
    cell: CellMetrics,
    max_cols: u16,
    max_rows: u16,
) -> (u16, u16) {
    calc_cell_box_inner(dims, cell, max_cols, max_rows, false)
}

/// Compute terminal `(cols, rows)` box for a dense diagram (e.g. Mermaid).
///
/// Uses the full available `max_cols` width (without the 85% thumbnail shrink)
/// so diagram text stays as large and legible as possible within the pane.
#[must_use]
pub fn calc_diagram_cell_box(
    dims: ImageDims,
    cell: CellMetrics,
    max_cols: u16,
    max_rows: u16,
) -> (u16, u16) {
    calc_cell_box_inner(dims, cell, max_cols, max_rows, true)
}

fn calc_cell_box_inner(
    dims: ImageDims,
    cell: CellMetrics,
    max_cols: u16,
    max_rows: u16,
    full_width: bool,
) -> (u16, u16) {
    let cap_cols = max_cols.max(1);
    let cap_rows = max_rows.max(1);
    if dims.width == 0 || dims.height == 0 {
        return (cap_cols.min(40), cap_rows.min(10));
    }

    // Cell height/width ratio numerator/denominator (default 2/1).
    let (cell_h, cell_w): (u64, u64) = if cell.px_w > 0 && cell.px_h > 0 {
        (u64::from(cell.px_h), u64::from(cell.px_w))
    } else {
        (2, 1)
    };

    let target_cols = if full_width {
        if dims.height > dims.width {
            // Portrait diagrams (e.g. tall sequence diagrams): use ~85% width (min 60 cols)
            // so text matches terminal body readability without becoming overly tall.
            ((u64::from(cap_cols) * 85) / 100)
                .max(60)
                .min(u64::from(cap_cols))
        } else {
            u64::from(cap_cols)
        }
    } else {
        u64::from(cap_cols.saturating_sub(4).max(1)).min(
            (u64::from(cap_cols) * 85 / 100)
                .max(20)
                .min(u64::from(cap_cols)),
        )
    };
    let pw = u64::from(dims.width);
    let ph = u64::from(dims.height);

    // rows = round((ph / pw) * target_cols * (cell_w / cell_h))
    let num_r = ph.saturating_mul(target_cols).saturating_mul(cell_w);
    let den_r = pw.saturating_mul(cell_h).max(1);
    let est_rows = ((num_r.saturating_add(den_r / 2)) / den_r)
        .clamp(1, u64::from(cap_rows))
        .max(u64::from(cap_rows.min(4)));

    // cols = round((pw / ph) * est_rows * (cell_h / cell_w))
    let num_c = pw.saturating_mul(est_rows).saturating_mul(cell_h);
    let den_c = ph.saturating_mul(cell_w).max(1);
    let est_cols = ((num_c.saturating_add(den_c / 2)) / den_c)
        .clamp(1, target_cols)
        .min(u64::from(cap_cols));

    (est_cols as u16, est_rows as u16)
}

/// Encode raw PNG bytes as Kitty Graphics Protocol transmit escape sequences (`a=t,f=100`).
#[must_use]
pub fn encode_transmit_png(img_id: u32, png_bytes: &[u8]) -> String {
    if png_bytes.is_empty() {
        return String::new();
    }
    let b64 = STANDARD.encode(png_bytes);
    encode_transmit_chunks(img_id, &b64, KITTY_CHUNK_SIZE)
}

/// Compute exact `(start, end, more)` chunk spans for Kitty Graphics Protocol transmission.
#[must_use]
pub fn kitty_chunk_spans(total_len: usize, chunk_size: usize) -> Vec<(usize, usize, bool)> {
    if total_len == 0 {
        return Vec::new();
    }
    let step = chunk_size.max(1);
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < total_len {
        let end = start.saturating_add(step).min(total_len);
        let more = end < total_len;
        out.push((start, end, more));
        start = end;
    }
    out
}

/// Split an already-base64-encoded PNG payload into Kitty Graphics Protocol chunks.
#[must_use]
pub fn encode_transmit_chunks(img_id: u32, b64: &str, chunk_size: usize) -> String {
    let spans = kitty_chunk_spans(b64.len(), chunk_size);
    if spans.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(b64.len() + spans.len() * 36);
    for (idx, (start, end, more)) in spans.into_iter().enumerate() {
        let m_ch = if more { '1' } else { '0' };
        let chunk_str = &b64[start..end];
        if idx == 0 {
            out.push_str("\x1b_Ga=t,f=100,i=");
            push_u32(&mut out, img_id);
            out.push_str(",t=d,q=2,m=");
            out.push(m_ch);
            out.push(';');
            out.push_str(chunk_str);
            out.push_str("\x1b\\");
        } else {
            out.push_str("\x1b_Gm=");
            out.push(m_ch);
            out.push(';');
            out.push_str(chunk_str);
            out.push_str("\x1b\\");
        }
    }
    out
}

fn push_u32(out: &mut String, mut v: u32) {
    if v == 0 {
        out.push('0');
        return;
    }
    let mut buf = [0u8; 10];
    let mut len = 0usize;
    while v > 0 {
        buf[len] = b'0' + (v % 10) as u8;
        v /= 10;
        len += 1;
    }
    while len > 0 {
        len -= 1;
        out.push(char::from(buf[len]));
    }
}

/// Placement filtered and projected into 1-based terminal screen coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenPlacement<'a> {
    pub url: &'a str,
    /// 1-based screen row (row 1 is header, body starts at row 2).
    pub screen_row: u16,
    /// 1-based screen col.
    pub screen_col: u16,
    pub cols: u16,
    pub rows: u16,
    /// Optional Kitty source rectangle `(x, y, w, h)` in pixels when partially scrolled.
    pub crop: Option<(u32, u32, u32, u32)>,
}

/// Return placements intersecting `[top, top + body_rows)`, cropping vertically via
/// Kitty source rectangles (`x, y, w, h`) when an image is taller than the viewport
/// or partially scrolled off the top/bottom edge.
#[must_use]
pub fn visible_placements<'a>(
    placements: &'a [ImagePlacement],
    top: usize,
    body_rows: u16,
    cols: u16,
) -> Vec<ScreenPlacement<'a>> {
    let body = usize::from(body_rows);
    if body == 0 {
        return Vec::new();
    }
    let Some(view_end) = top.checked_add(body) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for p in placements {
        if p.rows == 0 || p.cols == 0 {
            continue;
        }
        let im_top = p.start_line;
        let Some(im_end) = im_top.checked_add(usize::from(p.rows)) else {
            continue;
        };
        if im_end <= top || im_top >= view_end {
            continue;
        }

        let vis_start = im_top.max(top);
        let vis_end = im_end.min(view_end);
        let vis_rows = (vis_end - vis_start) as u16;
        if vis_rows == 0 {
            continue;
        }

        let rel_row = vis_start - top;
        let screen_row = (rel_row as u16).saturating_add(2);
        let screen_col = p.col_offset.clamp(1, cols.max(1));
        let fit_cols = p.cols.min(cols.saturating_sub(screen_col - 1).max(1));

        let crop = if vis_start == im_top && vis_end == im_end {
            None
        } else if p.img_dims.width > 0 && p.img_dims.height > 0 {
            let total_rows = u64::from(p.rows);
            let img_h = u64::from(p.img_dims.height);
            let top_skip = (vis_start - im_top) as u64;
            let bot_end = (vis_end - im_top) as u64;
            let src_y =
                ((top_skip.saturating_mul(img_h)) / total_rows).min(img_h.saturating_sub(1)) as u32;
            let src_end_y = ((bot_end.saturating_mul(img_h)) / total_rows).min(img_h) as u32;
            let src_h = src_end_y
                .saturating_sub(src_y)
                .max(1)
                .min(p.img_dims.height.saturating_sub(src_y).max(1));
            Some((0, src_y, p.img_dims.width, src_h))
        } else {
            // Cannot crop an image without known pixel dimensions; skip partial view.
            continue;
        };

        out.push(ScreenPlacement {
            url: &p.url,
            screen_row,
            screen_col,
            cols: fit_cols,
            rows: vis_rows,
            crop,
        });
    }
    out
}

/// Emit Kitty placement escape sequence (`a=p`) at explicit cursor coordinates.
#[must_use]
pub fn placement_seq(img_id: u32, p: &ScreenPlacement<'_>) -> String {
    match p.crop {
        Some((x, y, w, h)) => format!(
            "\x1b[{};{}H\x1b_Ga=p,i={img_id},x={x},y={y},w={w},h={h},c={},r={},C=1,q=2\x1b\\",
            p.screen_row, p.screen_col, p.cols, p.rows
        ),
        None => format!(
            "\x1b[{};{}H\x1b_Ga=p,i={img_id},c={},r={},C=1,q=2\x1b\\",
            p.screen_row, p.screen_col, p.cols, p.rows
        ),
    }
}

/// Delete current Kitty placements (`d=a`) while keeping uploaded textures in GPU cache.
pub const CLEAR_PLACEMENTS_SEQ: &str = "\x1b_Ga=d,d=a,q=2\x1b\\";
/// Delete all Kitty placements AND free GPU textures (`d=A`) on exit.
pub const CLEAR_ALL_IMAGES_SEQ: &str = "\x1b_Ga=d,d=A,q=2\x1b\\";
/// DEC Mode 2026 Synchronized Output begin/end markers.
pub const SYNC_BEGIN: &str = "\x1b[?2026h";
pub const SYNC_END: &str = "\x1b[?2026l";

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(4)]
    fn cell_box_never_overflows_or_exceeds_bounds() {
        let w: u16 = kani::any();
        let h: u16 = kani::any();
        let dims = ImageDims {
            width: u32::from(w),
            height: u32::from(h),
        };
        let px_w: u8 = kani::any();
        let px_h: u8 = kani::any();
        let cell = CellMetrics {
            px_w: u16::from(px_w),
            px_h: u16::from(px_h),
        };
        let max_cols: u8 = kani::any();
        let max_rows: u8 = kani::any();
        let max_cols = u16::from(max_cols);
        let max_rows = u16::from(max_rows);

        let (c, r) = calc_cell_box(dims, cell, max_cols, max_rows);
        assert!(c >= 1 && c <= max_cols.max(1));
        assert!(r >= 1 && r <= max_rows.max(1));

        let (dc, dr) = calc_diagram_cell_box(dims, cell, max_cols, max_rows);
        assert!(dc >= 1 && dc <= max_cols.max(1));
        assert!(dr >= 1 && dr <= max_rows.max(1));
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn kitty_chunks_roundtrip_and_terminate() {
        let total_len: u8 = kani::any();
        kani::assume((1..=12).contains(&total_len));
        let chunk_size: u8 = kani::any();
        kani::assume((3..=6).contains(&chunk_size));

        let t = usize::from(total_len);
        let c = usize::from(chunk_size);
        let spans = kitty_chunk_spans(t, c);
        assert!(!spans.is_empty());
        assert!(spans.len() * c >= t && (spans.len() - 1) * c < t);

        let mut cursor = 0usize;
        let last_idx = spans.len() - 1;
        for (i, &(start, end, more)) in spans.iter().enumerate() {
            assert_eq!(start, cursor, "chunks must be contiguous with no gaps");
            assert!(end > start && end - start <= c);
            assert_eq!(more, i < last_idx, "only final chunk may set m=0");
            cursor = end;
        }
        assert_eq!(cursor, t, "chunks must cover exact payload");
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn visible_placements_always_within_viewport() {
        let start_line: u16 = kani::any();
        let top: u16 = kani::any();
        let body_rows: u16 = kani::any();
        let cols: u16 = kani::any();
        let p_rows: u16 = kani::any();
        let p_cols: u16 = kani::any();
        let col_offset: u16 = kani::any();
        kani::assume(body_rows <= 200 && cols >= 1 && cols <= 200);

        let p = ImagePlacement {
            url: String::new(),
            start_line: usize::from(start_line),
            cols: p_cols,
            rows: p_rows,
            col_offset,
            img_dims: ImageDims {
                width: 800,
                height: 600,
            },
        };
        let arr = [p];
        let vis = visible_placements(&arr, usize::from(top), body_rows, cols);
        for sp in vis {
            assert!(sp.screen_row >= 2);
            assert!(u32::from(sp.screen_row) + u32::from(sp.rows) - 1 <= u32::from(body_rows) + 1);
            assert!(sp.screen_col >= 1 && sp.screen_col <= cols);
            assert!(
                sp.cols >= 1
                    && u32::from(sp.screen_col) + u32::from(sp.cols) - 1 <= u32::from(cols)
            );
            if let Some((x, y, w, h)) = sp.crop {
                assert_eq!(x, 0);
                assert_eq!(w, 800);
                assert!(h >= 1 && y + h <= 600);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calc_cell_box_respects_aspect_ratio_and_caps() {
        let (c, r) = calc_cell_box(
            ImageDims {
                width: 1600,
                height: 800,
            },
            CellMetrics { px_w: 10, px_h: 20 },
            100,
            16,
        );
        assert!(c <= 100 && r <= 16);
        assert_eq!(r, 16);

        let (dc, dr) = calc_diagram_cell_box(
            ImageDims {
                width: 1200,
                height: 900,
            },
            CellMetrics { px_w: 10, px_h: 20 },
            100,
            40,
        );
        assert_eq!(dc, 100);
        assert_eq!(dr, 38);
        assert_eq!(c, 64);

        let (c0, r0) = calc_cell_box(
            ImageDims {
                width: 0,
                height: 0,
            },
            CellMetrics::default(),
            80,
            16,
        );
        assert_eq!((c0, r0), (40, 10));
    }

    #[test]
    fn encode_transmit_png_splits_chunks() {
        assert_eq!(encode_transmit_png(1, b""), "");
        let seq = encode_transmit_chunks(3, "ABCDEFGHIJ", 4);
        assert!(seq.contains("a=t,f=100,i=3,t=d,q=2,m=1;ABCD\x1b\\"));
        assert!(seq.contains("\x1b_Gm=1;EFGH\x1b\\"));
        assert!(seq.ends_with("\x1b_Gm=0;IJ\x1b\\"));
    }

    #[test]
    fn visible_placements_crops_partially_scrolled_images() {
        let p = ImagePlacement {
            url: "https://example.com/a.png".into(),
            start_line: 5,
            cols: 30,
            rows: 6,
            col_offset: 3,
            img_dims: ImageDims {
                width: 600,
                height: 600,
            },
        };
        // Fully visible: no crop needed.
        let full = visible_placements(std::slice::from_ref(&p), 5, 10, 80);
        assert_eq!(full.len(), 1);
        assert_eq!(full[0].rows, 6);
        assert_eq!(full[0].crop, None);

        // Top 1 row scrolled off: renders bottom 5 rows with y=100, h=500.
        let clipped_top = visible_placements(std::slice::from_ref(&p), 6, 10, 80);
        assert_eq!(clipped_top.len(), 1);
        assert_eq!(clipped_top[0].screen_row, 2);
        assert_eq!(clipped_top[0].rows, 5);
        assert_eq!(clipped_top[0].crop, Some((0, 100, 600, 500)));

        // Bottom 2 rows clipped: renders top 4 rows with y=0, h=400.
        let clipped_bot = visible_placements(std::slice::from_ref(&p), 0, 9, 80);
        assert_eq!(clipped_bot.len(), 1);
        assert_eq!(clipped_bot[0].screen_row, 7);
        assert_eq!(clipped_bot[0].rows, 4);
        assert_eq!(clipped_bot[0].crop, Some((0, 0, 600, 400)));

        // Completely off-screen: omitted.
        assert!(visible_placements(std::slice::from_ref(&p), 11, 10, 80).is_empty());
    }
}
