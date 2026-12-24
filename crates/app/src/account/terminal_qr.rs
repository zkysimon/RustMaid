//! Two vertical QR modules per character. Never crop a module or wrap a row.
use std::{
    fs::{File, OpenOptions},
    io::{IsTerminal, Write},
};

use anyhow::{ensure, Context, Result};
use qrcode::{
    render::{unicode::Dense1x2, Renderer},
    EcLevel, QrCode,
};

use super::Account;

type Size = (usize, usize);

#[cfg(unix)]
fn dimensions(tty: &File) -> Option<Size> {
    let size = rustix::termios::tcgetwinsize(tty).ok()?;
    Some((size.ws_col.into(), size.ws_row.into()))
}

#[cfg(windows)]
fn dimensions(tty: &File) -> Option<Size> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Console::{
        GetConsoleScreenBufferInfo, CONSOLE_SCREEN_BUFFER_INFO,
    };
    let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
    // SAFETY: tty owns the live console handle and info points to a writable buffer.
    if unsafe { GetConsoleScreenBufferInfo(tty.as_raw_handle(), &mut info) } == 0 {
        return None;
    }
    let r = info.srWindow;
    Some((
        (r.Right - r.Left + 1) as usize,
        (r.Bottom - r.Top + 1) as usize,
    ))
}

#[cfg(not(any(unix, windows)))]
fn dimensions(_: &File) -> Option<Size> {
    None
}

fn render(code: &QrCode, available: Option<Size>) -> std::result::Result<String, Size> {
    let width = code.width();
    // Leave a column for terminals that auto-wrap and a row for the cursor.
    let needed = |border: usize| {
        let side = width + 2 * border;
        (side + 1, side.div_ceil(2) + 1)
    };
    let fits = |(cols, rows)| match available {
        None | Some((0, _) | (_, 0)) => true,
        Some((w, h)) => cols <= w && rows <= h,
    };
    let border = if fits(needed(4)) {
        4
    } else if fits(needed(2)) {
        2
    } else {
        return Err(needed(2));
    };
    Ok(Renderer::<Dense1x2>::new(&code.to_colors(), width, border).build())
}

impl Account {
    /// A size hint means nothing was drawn. The user can resize or switch to phone login.
    pub(super) fn show_terminal_qr(&self, url: &str) -> Result<Option<Size>> {
        let required = self.login_text(
            "account_login_qr_terminal_required",
            "QR sign-in requires an interactive terminal or Web login",
        );
        let mut tty = OpenOptions::new()
            .read(cfg!(windows))
            .write(true)
            .open(if cfg!(windows) { "CONOUT$" } else { "/dev/tty" })
            .with_context(|| required.to_owned())?;
        ensure!(tty.is_terminal(), "{required}");
        let code = QrCode::with_error_correction_level(url.as_bytes(), EcLevel::L)
            .context("render Telegram QR sign-in code")?;
        let image = match render(&code, dimensions(&tty)) {
            Ok(image) => image,
            Err(size) => return Ok(Some(size)),
        };
        writeln!(
            tty,
            "{}",
            self.login_text(
                "account_login_qr_open",
                "Scan this Telegram QR sign-in code:"
            )
        )?;
        // Keep the light modules white on dark terminals too.
        for line in image.lines() {
            writeln!(tty, "\x1b[30;47m{line}\x1b[0m")?;
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_qr_fits_without_losing_any_modules_or_printing_the_url() {
        let url = format!("tg://login?token={}", "x".repeat(43));
        let code = QrCode::with_error_correction_level(url.as_bytes(), EcLevel::L).unwrap();
        let width = code.width();
        for (size, border) in [(None, 4), (Some((80, 24)), 4), (Some((38, 20)), 2)] {
            let image = render(&code, size).unwrap();
            let side = width + 2 * border;
            assert_eq!(image.lines().count(), side.div_ceil(2));
            assert!(image.lines().all(|line| line.chars().count() == side));
            assert!(!image.contains("tg://"));
            for (row, line) in image.lines().enumerate() {
                for (x, ch) in line.chars().enumerate() {
                    for (y, dark) in [
                        (row * 2, matches!(ch, '▀' | '█')),
                        (row * 2 + 1, matches!(ch, '▄' | '█')),
                    ] {
                        let in_code = |n| (border..border + width).contains(&n);
                        assert_eq!(
                            dark,
                            in_code(x)
                                && in_code(y)
                                && code[(x - border, y - border)] == qrcode::Color::Dark
                        );
                    }
                }
            }
        }
        assert_eq!(render(&code, Some((37, 24))), Err((38, 20)));
        assert_eq!(render(&code, Some((80, 19))), Err((38, 20)));
    }
}
