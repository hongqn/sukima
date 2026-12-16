//! Terminal cell and pixel size inspection via `TIOCGWINSZ`.
//!
//! This is the only module in the workspace that uses `unsafe`.

use sukima_core::kitty::CellMetrics;

/// Return `(cols, rows, cell_pixel_metrics)` for stdout, with safe fallbacks.
#[must_use]
pub fn terminal_geometry() -> (u16, u16, CellMetrics) {
    #[cfg(unix)]
    {
        let mut ws = libc::winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: `ws` is a valid, aligned `libc::winsize` buffer on the stack,
        // and `TIOCGWINSZ` only writes into that struct for `STDOUT_FILENO`.
        let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) };
        if rc == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
            let cell = if ws.ws_xpixel > 0 && ws.ws_ypixel > 0 {
                CellMetrics {
                    px_w: ws.ws_xpixel / ws.ws_col,
                    px_h: ws.ws_ypixel / ws.ws_row,
                }
            } else {
                CellMetrics::default()
            };
            return (ws.ws_col.max(30), ws.ws_row.max(8), cell);
        }
    }

    match crossterm::terminal::size() {
        Ok((c, r)) => (c.max(30), r.max(8), CellMetrics::default()),
        Err(_) => (100, 30, CellMetrics::default()),
    }
}
