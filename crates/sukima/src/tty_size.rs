//! Terminal cell and pixel size inspection via `TIOCGWINSZ` plus `SIGWINCH` tracking.
//!
//! This is the only module in the workspace that uses `unsafe`.

#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use sukima_core::kitty::CellMetrics;

#[cfg(unix)]
static SIGWINCH_PENDING: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_sigwinch(_sig: libc::c_int) {
    SIGWINCH_PENDING.store(true, Ordering::Relaxed);
}

/// Register a lightweight async-signal-safe `SIGWINCH` handler so terminal resizes
/// trigger an immediate full-screen reflow even if dimensions settle mid-drag.
pub fn install_sigwinch_handler() {
    #[cfg(unix)]
    {
        // SAFETY: `on_sigwinch` only performs an atomic store (`Relaxed`), which is async-signal-safe.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_sigwinch as *const () as usize;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut sa.sa_mask);
            let _ = libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut());
        }
    }
}

/// Consume and return whether `SIGWINCH` fired since the last check.
#[must_use]
pub fn take_sigwinch() -> bool {
    #[cfg(unix)]
    {
        SIGWINCH_PENDING.swap(false, Ordering::Relaxed)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Return `(cols, rows, cell_pixel_metrics)` for the controlling TTY, with safe fallbacks.
#[must_use]
pub fn terminal_geometry() -> (u16, u16, CellMetrics) {
    #[cfg(unix)]
    {
        for fd in [libc::STDOUT_FILENO, libc::STDIN_FILENO, libc::STDERR_FILENO] {
            let mut ws = libc::winsize {
                ws_row: 0,
                ws_col: 0,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: `ws` is a valid, aligned `libc::winsize` buffer on the stack,
            // and `TIOCGWINSZ` only writes into that struct for `fd`.
            let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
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
    }

    match crossterm::terminal::size() {
        Ok((c, r)) => (c.max(30), r.max(8), CellMetrics::default()),
        Err(_) => (100, 30, CellMetrics::default()),
    }
}
