//! Real terminal wiring: raw mode, alternate screen, mouse capture and the
//! background input-reader thread.

use crate::{theme, TuiApp};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use porcupine_core::{PorcupineError, Result};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::style::Color;
use ratatui::{Terminal, TerminalOptions, Viewport};
use std::io::{self, BufWriter, Stdout, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

/// Buffered stdout capacity (64 KiB) so an entire 120 FPS frame flushes in a
/// single atomic `write()` syscall rather than per-cell syscalls.
const FRAME_BUF_CAPACITY: usize = 64 * 1024;

/// True when running inside macOS's built-in Terminal.app (`TERM_PROGRAM=Apple_Terminal`).
/// Terminal.app uses a CPU-bound CoreText renderer that lacks DEC 2026
/// synchronized output and OSC 8 hyperlinks, so flooding it at 120 Hz causes
/// frame queuing and scroll lag.
pub fn is_apple_terminal() -> bool {
    static APPLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *APPLE.get_or_init(|| {
        std::env::var("TERM_PROGRAM")
            .map(|v| v == "Apple_Terminal")
            .unwrap_or(false)
    })
}

/// Optimal frame budget for the detected terminal emulator:
/// - `Apple_Terminal`: 16 ms (~60 FPS) for smooth scrolling without flooding CoreText.
/// - GPU-accelerated terminals (Ghostty, iTerm2, Kitty, WezTerm, Alacritty): 8.33 ms (120 FPS).
pub fn recommended_frame_budget() -> std::time::Duration {
    if is_apple_terminal() {
        std::time::Duration::from_millis(16)
    } else {
        std::time::Duration::from_micros(8_333)
    }
}

/// DEC Mode 2026 — Synchronized Output begin/end sequences. Supported by
/// Ghostty, iTerm2, Kitty, WezTerm, Alacritty, Foot, and tmux >= 3.2; ignored
/// safely by older terminals. Prevents mid-frame tearing and cursor flicker.
const SYNC_UPDATE_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_UPDATE_END: &[u8] = b"\x1b[?2026l";

/// Height (in rows) of the pinned bottom dock in native inline scrollback mode
/// (live streaming tail + composer + footer).
const INLINE_DOCK_HEIGHT: u16 = 12;

/// Guard around the real terminal: raw mode + buffered synchronized output,
/// running in either full-screen alt-screen mode (GPU terminals / `--alt`) or
/// native main-screen inline scrollback mode (`Apple_Terminal` / `--inline`).
/// Dropping it restores everything best-effort.
pub struct TuiTerminal {
    terminal: Terminal<CrosstermBackend<BufWriter<Stdout>>>,
    inline: bool,
    alt_modal_active: bool,
    flushed_blocks: usize,
    inline_header_printed: bool,
    restored: bool,
    last_osc11: Option<(u8, u8, u8)>,
}

impl TuiTerminal {
    /// Enter using `--alt` / `--inline` flags. Defaults to the full-screen
    /// Cockpit HUD so the right-hand `◈ PLAN` + `◈ SUBAGENTS` sidebar is always
    /// visible (with adaptive 33 ms pacing on macOS Terminal.app). Pass
    /// `--inline` for native main-screen scrollback mode.
    pub fn enter_auto(force_alt: bool, force_inline: bool) -> Result<Self> {
        let use_inline = !force_alt && force_inline;
        if use_inline {
            Self::enter_inline()
        } else {
            Self::enter()
        }
    }

    /// Enter native main-screen inline scrollback mode (no alt-screen, no
    /// mouse capture hijack).
    pub fn enter_inline() -> Result<Self> {
        enable_raw_mode().map_err(io_err)?;
        let mut stdout = BufWriter::with_capacity(FRAME_BUF_CAPACITY, io::stdout());
        if let Err(e) = execute!(stdout, EnableBracketedPaste) {
            let _ = disable_raw_mode();
            return Err(io_err(e));
        }
        let _ = stdout.flush();
        let (_, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        let dock_h = INLINE_DOCK_HEIGHT.min(rows.saturating_sub(2).max(5));
        let backend = CrosstermBackend::new(stdout);
        let terminal = match Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Inline(dock_h),
            },
        ) {
            Ok(t) => t,
            Err(e) => {
                let mut out = io::stdout();
                let _ = execute!(out, DisableBracketedPaste);
                let _ = disable_raw_mode();
                return Err(io_err(e));
            }
        };
        Ok(Self {
            terminal,
            inline: true,
            alt_modal_active: false,
            flushed_blocks: 0,
            inline_header_printed: false,
            restored: false,
            last_osc11: None,
        })
    }

    /// Enter raw mode, the alternate screen and mouse capture.
    pub fn enter() -> Result<Self> {
        enable_raw_mode().map_err(io_err)?;
        let mut stdout = BufWriter::with_capacity(FRAME_BUF_CAPACITY, io::stdout());
        if let Err(e) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        ) {
            let _ = disable_raw_mode();
            return Err(io_err(e));
        }
        let _ = stdout.flush();
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(e) => {
                let mut out = io::stdout();
                let _ = execute!(
                    out,
                    DisableBracketedPaste,
                    DisableMouseCapture,
                    LeaveAlternateScreen
                );
                let _ = disable_raw_mode();
                return Err(io_err(e));
            }
        };
        if let Err(e) = terminal.clear() {
            let mut out = io::stdout();
            let _ = execute!(
                out,
                DisableBracketedPaste,
                DisableMouseCapture,
                LeaveAlternateScreen
            );
            let _ = disable_raw_mode();
            return Err(io_err(e));
        }
        Ok(Self {
            terminal,
            inline: false,
            alt_modal_active: false,
            flushed_blocks: 0,
            inline_header_printed: false,
            restored: false,
            last_osc11: None,
        })
    }

    /// Sync the terminal's outer margin/padding background via OSC 11 so the
    /// active theme fills 100% of the terminal window edge-to-edge.
    fn sync_osc11(&mut self) {
        if let Color::Rgb(r, g, b) = theme::current().bg {
            if self.last_osc11 != Some((r, g, b)) {
                let _ = write!(
                    self.terminal.backend_mut(),
                    "\x1b]11;#{r:02x}{g:02x}{b:02x}\x07"
                );
                self.last_osc11 = Some((r, g, b));
            }
        }
    }

    /// Draw one frame of `app` (in either alt-screen or native inline mode).
    pub fn draw(&mut self, app: &TuiApp) -> Result<()> {
        if self.inline {
            return self.draw_inline(app);
        }
        let sync = !is_apple_terminal();
        if sync {
            let _ = self.terminal.backend_mut().write_all(SYNC_UPDATE_BEGIN);
        }
        self.sync_osc11();
        let draw_res = self
            .terminal
            .draw(|frame| {
                app.render(frame);
                // Keep the hardware cursor on the composer caret inside the same
                // frame so we avoid a redundant second flush and cursor flash.
                if let Some((x, y)) = app.cursor_pos() {
                    frame.set_cursor_position((x, y));
                }
            })
            .map(|_| ())
            .map_err(io_err);
        let backend = self.terminal.backend_mut();
        if sync {
            let _ = backend.write_all(SYNC_UPDATE_END);
            let _ = Write::flush(backend);
        }
        draw_res
    }

    fn draw_inline(&mut self, app: &TuiApp) -> Result<()> {
        self.sync_osc11();
        // Temporarily switch to alt-screen only while a full-screen modal
        // (MarkdownViewer, /model, /theme, /settings, /tree, /login) is open.
        if app.modal_open() && !self.alt_modal_active {
            let mut out = BufWriter::with_capacity(FRAME_BUF_CAPACITY, io::stdout());
            let _ = execute!(out, EnterAlternateScreen);
            let _ = out.flush();
            let mut t = Terminal::new(CrosstermBackend::new(out)).map_err(io_err)?;
            let _ = t.clear();
            self.terminal = t;
            self.alt_modal_active = true;
        } else if !app.modal_open() && self.alt_modal_active {
            let mut out = BufWriter::with_capacity(FRAME_BUF_CAPACITY, io::stdout());
            let _ = execute!(out, LeaveAlternateScreen);
            let _ = out.flush();
            let (_, rows) = crossterm::terminal::size().unwrap_or((80, 24));
            let dock_h = INLINE_DOCK_HEIGHT.min(rows.saturating_sub(2).max(5));
            self.terminal = Terminal::with_options(
                CrosstermBackend::new(out),
                TerminalOptions {
                    viewport: Viewport::Inline(dock_h),
                },
            )
            .map_err(io_err)?;
            self.alt_modal_active = false;
        }

        if self.alt_modal_active {
            let draw_res = self
                .terminal
                .draw(|frame| app.render(frame))
                .map(|_| ())
                .map_err(io_err);
            let _ = Write::flush(self.terminal.backend_mut());
            return draw_res;
        }

        let (cols, _) = crossterm::terminal::size().unwrap_or((100, 30));
        let width = cols.max(16) as usize;

        if !self.inline_header_printed {
            self.inline_header_printed = true;
            let header = crate::draw::inline_header_lines(app, width);
            if !header.is_empty() {
                let h = header.len().min(u16::MAX as usize) as u16;
                let _ = self
                    .terminal
                    .insert_before(h, |buf| crate::draw::blit_line_refs(buf, &header));
            }
        }

        if app.blocks.len() < self.flushed_blocks {
            self.flushed_blocks = 0;
        }
        // Flush every newly finalized block straight into native scrollback.
        while self.flushed_blocks < app.blocks.len() && !app.blocks[self.flushed_blocks].live {
            let block = &app.blocks[self.flushed_blocks];
            let mut lines = crate::draw::render_block_lines(app, block, width);
            if matches!(
                block.style,
                crate::app::BlockStyle::User | crate::app::BlockStyle::Assistant
            ) && !lines.last().is_some_and(|l| l.text.is_empty())
            {
                lines.push(crate::draw::LineRef::new(String::new(), theme::base()));
            }
            if !lines.is_empty() {
                let h = lines.len().min(u16::MAX as usize) as u16;
                let _ = self
                    .terminal
                    .insert_before(h, |buf| crate::draw::blit_line_refs(buf, &lines));
            }
            self.flushed_blocks += 1;
        }

        let flushed = self.flushed_blocks;
        let draw_res = self
            .terminal
            .draw(|frame| crate::draw::render_inline_dock(app, frame.buffer_mut(), flushed))
            .map(|_| ())
            .map_err(io_err);
        if draw_res.is_ok() {
            if let Some((x, y)) = app.cursor_pos() {
                let _ = self.terminal.set_cursor_position((x, y));
            }
        }
        let _ = Write::flush(self.terminal.backend_mut());
        draw_res
    }

    /// Current terminal size as `(cols, rows)`.
    pub fn size(&self) -> Result<(u16, u16)> {
        let (w, h) = crossterm::terminal::size().map_err(io_err)?;
        Ok((w, h))
    }

    /// Leave raw mode, the alternate screen and mouse capture.
    pub fn restore(mut self) -> Result<()> {
        self.restore_inner()
    }

    fn restore_inner(&mut self) -> Result<()> {
        if self.restored {
            return Ok(());
        }
        self.restored = true;
        let mut first_err: Option<PorcupineError> = None;
        let mut record = |r: io::Result<()>| {
            if let Err(e) = r {
                if first_err.is_none() {
                    first_err = Some(io_err(e));
                }
            }
        };
        {
            let backend = self.terminal.backend_mut();
            let _ = backend.write_all(SYNC_UPDATE_END);
            if self.last_osc11.is_some() {
                let _ = write!(backend, "\x1b]111\x07");
            }
            record(execute!(backend, DisableBracketedPaste));
            if !self.inline {
                record(execute!(backend, DisableMouseCapture));
                record(execute!(backend, LeaveAlternateScreen));
            } else if self.alt_modal_active {
                record(execute!(backend, LeaveAlternateScreen));
            }
            record(backend.show_cursor());
            let _ = Write::flush(backend);
        }
        record(disable_raw_mode());
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

impl Drop for TuiTerminal {
    fn drop(&mut self) {
        let _ = self.restore_inner();
    }
}

fn io_err(e: io::Error) -> PorcupineError {
    PorcupineError::Io(format!("terminal: {e}"))
}

/// Spawn a std thread that reads terminal events and forwards them into an
/// unbounded tokio channel. The thread exits when the receiver is dropped.
///
/// The thread first waits for `poll(100ms)` so a dropped receiver is noticed
/// even when no input arrives.
pub fn spawn_input_reader() -> mpsc::UnboundedReceiver<Event> {
    let (tx, rx) = mpsc::unbounded_channel();
    let done = Arc::new(AtomicBool::new(false));
    let done_thread = Arc::clone(&done);
    let spawned = std::thread::Builder::new()
        .name("porcupine-input".to_string())
        .spawn(move || loop {
            if done_thread.load(Ordering::Relaxed) || tx.is_closed() {
                break;
            }
            match crossterm::event::poll(std::time::Duration::from_millis(4)) {
                Ok(true) => match crossterm::event::read() {
                    Ok(Event::Mouse(m))
                        if matches!(m.kind, crossterm::event::MouseEventKind::Moved) =>
                    {
                        // Drop hover-only motion noise before it wakes the async
                        // event loop (click, drag-select, release, and scroll stay intact).
                    }
                    Ok(event) => {
                        if tx.send(event).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::debug!("input reader error: {e}");
                        break;
                    }
                },
                Ok(false) => continue,
                Err(e) => {
                    tracing::debug!("input poll error: {e}");
                    break;
                }
            }
        });
    if let Err(e) = spawned {
        tracing::debug!("failed to spawn input reader: {e}");
        done.store(true, Ordering::Relaxed);
    }
    rx
}
