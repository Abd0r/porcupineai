//! Inline terminal images.
//!
//! The cockpit renders `ContentBlock::Image` transcript blocks the way the TS
//! reference (`packages/tui/src/terminal-image.ts`) does, but without a single
//! third-party dependency: a tiny base64 encoder, the Kitty graphics protocol
//! (APC `\x1b_G…\x1b\\`, chunked at 4096 base64 chars) and the iTerm2 inline
//! image protocol (OSC 1337 `\x1b]1337;File=…\x07`).
//!
//! Terminals that advertise neither protocol (`[`ImageProtocol::None`]`, which
//! is also the test / CI default) get a plain, escape-free placeholder line:
//! `[image: <mime> · <width>x<height> · <bytes> bytes]`.
//!
//! Detection is a pure function over the environment ([`detect_protocol_from`])
//! plus a thread-safe override used by the tests ([`set_protocol_override`]).

use std::sync::RwLock;

/// Inline-image protocol supported by the attached terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageProtocol {
    /// Kitty graphics protocol (Kitty, WezTerm, Ghostty, Warp, foot…).
    Kitty,
    /// iTerm2 inline images (OSC 1337;File=…).
    Iterm2,
    /// No inline-image support: render the escape-free text placeholder.
    None,
}

/// Maximum number of base64 characters carried by one Kitty APC chunk.
///
/// The Kitty protocol specifies a 4096-byte payload limit per escape sequence;
/// base64 is ASCII so 4096 characters == 4096 bytes.
pub const KITTY_CHUNK_SIZE: usize = 4096;

/// Byte length of `data` once it is base64-encoded (`ceil(n/3)*4`).
pub fn base64_len(bytes: usize) -> usize {
    bytes.div_ceil(3) * 4
}

/// Byte length that a base64 string carries once decoded. Invalid characters
/// and `=` padding are ignored; the result is the decoded byte count.
pub fn decoded_len(base64: &str) -> usize {
    let payload = base64
        .bytes()
        .filter(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/')
        .count();
    payload / 4 * 3
        + match payload % 4 {
            2 => 1,
            3 => 2,
            _ => 0,
        }
}

/// Encode `data` as standard base64 with `=` padding.
pub fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(base64_len(data.len()));
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Decode standard base64, ignoring whitespace and stopping at `=` padding.
/// Returns `None` when the payload contains a character outside the alphabet.
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    for ch in text.chars() {
        let v = match ch {
            'A'..='Z' => (ch as u32) - ('A' as u32),
            'a'..='z' => (ch as u32) - ('a' as u32) + 26,
            '0'..='9' => (ch as u32) - ('0' as u32) + 52,
            '+' => 62,
            '/' => 63,
            '=' => break,
            '\r' | '\n' | ' ' | '\t' => continue,
            _ => return None,
        };
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

/// Environment keys that positively identify a Kitty-graphics terminal.
const KITTY_ENV_KEYS: &[&str] = &[
    "KITTY_WINDOW_ID",
    "WEZTERM_EXECUTABLE",
    "WEZTERM_PANE",
    "GHOSTTY_RESOURCES_DIR",
    "WARP_SESSION_ID",
    "WARP_TERMINAL_SESSION_UUID",
];

/// Pure protocol detection over an injected environment lookup.
///
/// Order matters: Kitty-capable terminals win over iTerm2, and anything else
/// (or a tmux/screen wrapper, whose image passthrough is not guaranteed) falls
/// back to [`ImageProtocol::None`] so the caller renders the text placeholder
/// instead of leaking escapes into an unknown terminal.
pub fn detect_protocol_from(get: &dyn Fn(&str) -> Option<String>) -> ImageProtocol {
    let val = |key: &str| -> String {
        get(key)
            .map(|v| v.trim().to_ascii_lowercase())
            .unwrap_or_default()
    };
    let term = val("TERM");
    let term_program = val("TERM_PROGRAM");

    // tmux / screen multiplexers do not forward the graphics protocol
    // reliably, so be conservative and fall back to the placeholder.
    if !val("TMUX").is_empty() || term.starts_with("tmux") || term.starts_with("screen") {
        return ImageProtocol::None;
    }

    if KITTY_ENV_KEYS.iter().any(|k| !val(k).is_empty())
        || term.contains("kitty")
        || term_program == "kitty"
        // Ghostty speaks the Kitty graphics protocol natively.
        || term_program == "ghostty"
        || term.contains("ghostty")
        || term_program == "wezterm"
    {
        return ImageProtocol::Kitty;
    }

    if term_program == "iterm.app"
        || val("LC_TERMINAL") == "iterm2"
        || !val("ITERM_SESSION_ID").is_empty()
    {
        return ImageProtocol::Iterm2;
    }

    ImageProtocol::None
}

/// Protocol override used by tests (and by hosts that want to force a mode).
/// `None` restores environment detection.
static PROTOCOL_OVERRIDE: RwLock<Option<ImageProtocol>> = RwLock::new(None);

/// Force the protocol returned by [`detect_protocol`]; `None` restores env
/// detection. Thread-safe and process-wide — tests that use it should reset it.
pub fn set_protocol_override(protocol: Option<ImageProtocol>) {
    if let Ok(mut guard) = PROTOCOL_OVERRIDE.write() {
        *guard = protocol;
    }
}

/// Detect the inline-image protocol for the attached terminal.
///
/// Consults the test override first ([`set_protocol_override`]), then the
/// process environment through [`detect_protocol_from`].
pub fn detect_protocol() -> ImageProtocol {
    if let Ok(guard) = PROTOCOL_OVERRIDE.read() {
        if let Some(p) = *guard {
            return p;
        }
    }
    detect_protocol_from(&|key: &str| std::env::var(key).ok())
}

/// Kitty graphics protocol escape sequence for `data` (raw bytes).
///
/// The payload is base64-encoded and split into chunks of at most
/// [`KITTY_CHUNK_SIZE`] characters (`m=1` for every non-final chunk, `m=0` for
/// the final one). The first chunk carries the full control block
/// (`a=T,f=100,c=<cols>,r=<rows>`), continuation chunks carry only the
/// more-fragments flag, exactly like the reference encoder.
pub fn kitty_apc(data: &[u8], cols: u16, rows: u16) -> String {
    kitty_apc_base64(&base64_encode(data), cols, rows)
}

/// Kitty APC for an **already base64-encoded** payload.
///
/// Used when the transcript block carries base64 text (`ContentBlock::Image`
/// stores base64), so the payload is not encoded twice.
pub fn kitty_apc_base64(payload: &str, cols: u16, rows: u16) -> String {
    let clean: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
    let mut params = String::from("a=T,f=100");
    if cols > 0 {
        params.push_str(&format!(",c={cols}"));
    }
    if rows > 0 {
        params.push_str(&format!(",r={rows}"));
    }
    if clean.len() <= KITTY_CHUNK_SIZE {
        return format!("\x1b_G{params},m=0;{clean}\x1b\\");
    }
    let mut out = String::new();
    let mut first = true;
    let mut offset = 0usize;
    while offset < clean.len() {
        // Chunk on a char boundary (base64 is ASCII, so byte slicing is safe).
        let end = (offset + KITTY_CHUNK_SIZE).min(clean.len());
        let chunk = &clean[offset..end];
        let last = end >= clean.len();
        let more = if last { "m=0" } else { "m=1" };
        if first {
            out.push_str(&format!("\x1b_G{params},{more};{chunk}\x1b\\"));
            first = false;
        } else {
            out.push_str(&format!("\x1b_G{more};{chunk}\x1b\\"));
        }
        offset = end;
    }
    out
}

/// iTerm2 inline image OSC sequence for raw `data`.
///
/// `\x1b]1337;File=name=<b64 name>;width=<cols>;height=<rows>;` +
/// `preserveAspectRatio=1;inline=1:<base64 data>\x07`.
pub fn iterm2_osc(data: &[u8], cols: u16, rows: u16, name: Option<&str>) -> String {
    iterm2_osc_base64(&base64_encode(data), cols, rows, name)
}

/// iTerm2 OSC for an **already base64-encoded** payload.
pub fn iterm2_osc_base64(payload: &str, cols: u16, rows: u16, name: Option<&str>) -> String {
    let clean: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
    let name_field = match name {
        Some(n) if !n.is_empty() => format!("name={};", base64_encode(n.as_bytes())),
        _ => String::new(),
    };
    let mut params = String::new();
    params.push_str(&name_field);
    if cols > 0 {
        params.push_str(&format!("width={cols};"));
    }
    if rows > 0 {
        params.push_str(&format!("height={rows};"));
    }
    params.push_str("preserveAspectRatio=1;inline=1");
    format!("\x1b]1337;File={params}:{clean}\x07")
}

/// The escape-free fallback / caption line:
/// `[image: <mime> · <width>x<height> · <bytes> bytes]`.
pub fn placeholder(mime: &str, width: u32, height: u32, bytes: usize) -> String {
    format!("[image: {} · {}x{} · {} bytes]", mime, width, height, bytes)
}

/// Placeholder when the pixel dimensions could not be determined.
pub fn placeholder_dims_unknown(mime: &str, bytes: usize) -> String {
    format!("[image: {mime} · ?x? · {bytes} bytes]")
}

/// The largest number of dataframe chunks emitted inline; a huge payload is
/// still transmitted (the terminal scales it) but the transcript row stays one
/// deterministic logical line.
///
/// The returned `Vec<String>` is the transcript representation of one image:
///
/// * [`ImageProtocol::Kitty`] — one logical line carrying the (possibly
///   chunked) APC sequence.
/// * [`ImageProtocol::Iterm2`] — one logical line carrying the OSC sequence.
/// * [`ImageProtocol::None`] — one escape-free placeholder line.
///
/// `mime` / `width` / `height` describe the payload; `cols` / `rows` are the
/// cell box the terminal should place the image in. When `payload` is already
/// base64 (as `ContentBlock::Image::data` is) call the `*_base64` variants.
pub fn render_image(
    protocol: ImageProtocol,
    mime: &str,
    payload: &str,
    width: u32,
    height: u32,
    cols: u16,
    rows: u16,
) -> Vec<String> {
    let bytes = decoded_len(payload);
    match protocol {
        ImageProtocol::Kitty => vec![kitty_apc_base64(payload, cols, rows)],
        ImageProtocol::Iterm2 => vec![iterm2_osc_base64(
            payload,
            cols,
            rows,
            Some(&image_name(mime, width, height)),
        )],
        ImageProtocol::None => {
            if width > 0 && height > 0 {
                vec![placeholder(mime, width, height, bytes)]
            } else {
                vec![placeholder_dims_unknown(mime, bytes)]
            }
        }
    }
}

/// The same as [`render_image`] but for **raw image bytes**: the payload is
/// base64-encoded here.
pub fn render_image_bytes(
    protocol: ImageProtocol,
    mime: &str,
    data: &[u8],
    width: u32,
    height: u32,
    cols: u16,
    rows: u16,
) -> Vec<String> {
    render_image(
        protocol,
        mime,
        &base64_encode(data),
        width,
        height,
        cols,
        rows,
    )
}

/// A deterministic display name for an inline image (used by the iTerm2
/// `name=` field and by the placeholder caption in other renderers).
fn image_name(mime: &str, width: u32, height: u32) -> String {
    let ext = match mime {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "img",
    };
    if width > 0 && height > 0 {
        format!("porcupine-{width}x{height}.{ext}")
    } else {
        format!("porcupine.{ext}")
    }
}

/// Portrait (pixel) aspect ratio applied to a `cols`-wide box to derive the
/// row count for a Kitty/iTerm2 placement. Terminals cells are roughly twice
/// as tall as they are wide, so `rows = cols * h / w * 0.5`.
pub fn rows_for(cols: u16, width: u32, height: u32) -> u16 {
    if cols == 0 || width == 0 || height == 0 {
        return 0;
    }
    let cols_f = cols as f64;
    let pixel_ratio = height as f64 / width as f64;
    let rows = (cols_f * pixel_ratio * 0.5).round();
    rows.clamp(1.0, 40.0) as u16
}

/// `true` when `line` is an inline-image escape sequence emitted by this
/// module (Kitty APC or iTerm2 OSC). Used by the transcript renderer to keep
/// such rows verbatim instead of re-wrapping / truncating them.
pub fn is_image_line(line: &str) -> bool {
    line.starts_with("\x1b_G") || line.starts_with("\x1b]1337;File=")
}

/// Write an inline-image escape sequence into a ratatui buffer at
/// `(x, row)`, bypassing the cell grid.
///
/// ratatui's cell grid is one grapheme per cell, so a multi-hundred-byte APC
/// cannot be expressed as symbols. Instead the escape string is stashed in the
/// first cell of the row and the **remaining cells of the row are marked
/// `skip`** — the crossterm backend still prints the stashed string verbatim
/// (`queue!(Print(symbol))`), while the skipped cells are never diffed out, so
/// the sequence is neither repeated nor clipped.
///
/// Returns the number of cells consumed by the sequence (capped at the row).
pub fn write_verbatim(buf: &mut ratatui::buffer::Buffer, x: u16, row: u16, seq: &str) -> u16 {
    let area = buf.area;
    if row >= area.bottom() || x >= area.right() {
        return 0;
    }
    let avail = (area.right() - x) as usize;
    let Some(cell) = buf.cell_mut((x, row)) else {
        return 0;
    };
    cell.set_symbol(seq);
    cell.set_skip(false);
    // The escape sequence renders the whole row: blank and skip the rest of
    // the line so the cells behind the graphic never leak through.
    for offset in 1..avail {
        let Some(rest) = buf.cell_mut((x + offset as u16, row)) else {
            break;
        };
        rest.set_symbol(" ");
        rest.set_skip(true);
    }
    avail as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key: &str| map.get(key).cloned()
    }

    #[test]
    fn detects_kitty_from_kitty_window_id() {
        let get = env(&[("KITTY_WINDOW_ID", "1"), ("TERM", "xterm-kitty")]);
        assert_eq!(detect_protocol_from(&get), ImageProtocol::Kitty);
    }

    #[test]
    fn detects_kitty_from_wezterm() {
        let get = env(&[("TERM_PROGRAM", "WezTerm")]);
        assert_eq!(detect_protocol_from(&get), ImageProtocol::Kitty);
        let get = env(&[("WEZTERM_EXECUTABLE", "/usr/bin/wezterm")]);
        assert_eq!(detect_protocol_from(&get), ImageProtocol::Kitty);
    }

    #[test]
    fn detects_kitty_from_term_string() {
        let get = env(&[("TERM", "xterm-kitty")]);
        assert_eq!(detect_protocol_from(&get), ImageProtocol::Kitty);
    }

    #[test]
    fn detects_iterm2() {
        let get = env(&[("TERM_PROGRAM", "iTerm.app")]);
        assert_eq!(detect_protocol_from(&get), ImageProtocol::Iterm2);
        let get = env(&[("LC_TERMINAL", "iTerm2")]);
        assert_eq!(detect_protocol_from(&get), ImageProtocol::Iterm2);
    }

    #[test]
    fn unknown_terminal_and_tmux_fall_back_to_none() {
        let get = env(&[("TERM", "xterm-256color")]);
        assert_eq!(detect_protocol_from(&get), ImageProtocol::None);
        // tmux does not forward the graphics protocol reliably.
        let get = env(&[("KITTY_WINDOW_ID", "1"), ("TMUX", "/tmp/tmux-1/default")]);
        assert_eq!(detect_protocol_from(&get), ImageProtocol::None);
        let get = env(&[("TERM_PROGRAM", "Apple_Terminal")]);
        assert_eq!(detect_protocol_from(&get), ImageProtocol::None);
    }

    #[test]
    fn base64_round_trips() {
        for payload in [
            &b""[..],
            &b"f"[..],
            &b"fo"[..],
            &b"foo"[..],
            &b"foob"[..],
            &b"hello world, this is an image payload \x00\x01\xff"[..],
        ] {
            let encoded = base64_encode(payload);
            assert_eq!(encoded.len(), base64_len(payload.len()));
            assert_eq!(base64_decode(&encoded).as_deref(), Some(payload));
            assert_eq!(decoded_len(&encoded), payload.len());
        }
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert!(base64_decode("!!!").is_none());
    }

    #[test]
    fn kitty_apc_has_the_expected_envelope() {
        let data = b"porcupine";
        let seq = kitty_apc(data, 40, 12);
        assert!(seq.starts_with("\x1b_G"), "{seq:?}");
        assert!(seq.ends_with("\x1b\\"), "{seq:?}");
        let start = "\x1b_G".len();
        let end = seq.find(';').expect("control separator");
        let control = &seq[start..end];
        assert!(control.contains("a=T"), "{control}");
        assert!(control.contains("f=100"), "{control}");
        assert!(control.contains("c=40"), "{control}");
        assert!(control.contains("r=12"), "{control}");
        assert!(control.ends_with("m=0"), "{control}");
        let payload = &seq[end + 1..seq.len() - 2];
        assert_eq!(base64_decode(payload).as_deref(), Some(&data[..]));
    }

    #[test]
    fn kitty_apc_chunks_a_large_payload_and_round_trips() {
        // 10 KiB of raw data -> ~13.6 KiB of base64 -> 4 chunks.
        let data: Vec<u8> = (0..10 * 1024).map(|i| (i % 251) as u8).collect();
        let seq = kitty_apc(&data, 80, 20);
        let mut chunks = Vec::new();
        let mut rest = seq.as_str();
        while !rest.is_empty() {
            assert!(rest.starts_with("\x1b_G"), "chunk missing APC: {rest:?}");
            let end = rest.find("\x1b\\").expect("APC terminator");
            chunks.push(&rest[..end + 2]);
            rest = &rest[end + 2..];
        }
        assert!(chunks.len() >= 2, "expected chunking, got {}", chunks.len());
        let mut payload = String::new();
        for (i, chunk) in chunks.iter().enumerate() {
            let body = &chunk[2..chunk.len() - 2];
            let (control, data) = body.split_once(';').expect("control;payload");
            if i == 0 {
                assert!(control.contains("a=T"), "{control}");
                assert!(control.contains("f=100"), "{control}");
            }
            let last = i + 1 == chunks.len();
            assert!(
                control.ends_with(if last { "m=0" } else { "m=1" }),
                "{control}"
            );
            assert!(
                data.len() <= KITTY_CHUNK_SIZE,
                "chunk {i} is {} base64 chars (max {KITTY_CHUNK_SIZE})",
                data.len()
            );
            payload.push_str(data);
        }
        assert_eq!(base64_decode(&payload).as_deref(), Some(&data[..]));
    }

    #[test]
    fn iterm2_osc_has_the_expected_envelope() {
        let data = b"porcupine";
        let seq = iterm2_osc(data, 40, 12, Some("shot.png"));
        assert!(seq.starts_with("\x1b]1337;File="), "{seq:?}");
        assert!(seq.ends_with('\x07'), "{seq:?}");
        assert!(seq.contains("width=40;"), "{seq}");
        assert!(seq.contains("height=12;"), "{seq}");
        assert!(seq.contains("preserveAspectRatio=1"), "{seq}");
        assert!(seq.contains("inline=1"), "{seq}");
        let name_b64 = base64_encode(b"shot.png");
        assert!(seq.contains(&format!("name={name_b64};")), "{seq}");
        let colon = seq.find(':').expect("payload separator");
        let payload = &seq[colon + 1..seq.len() - 1];
        assert_eq!(base64_decode(payload).as_deref(), Some(&data[..]));
    }

    #[test]
    fn placeholder_is_exact() {
        assert_eq!(
            placeholder("image/png", 1024, 768, 2048),
            "[image: image/png · 1024x768 · 2048 bytes]"
        );
    }

    #[test]
    fn render_image_with_none_emits_no_escapes() {
        let payload = base64_encode(b"portrait");
        let lines = render_image(ImageProtocol::None, "image/png", &payload, 640, 480, 40, 15);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains("[image: image/png · 640x480 · 8 bytes]"),
            "{:?}",
            lines[0]
        );
        assert!(
            !lines[0].contains('\x1b'),
            "fallback leaked an escape: {:?}",
            lines[0]
        );
    }

    #[test]
    fn render_image_with_protocols_emits_sequences() {
        let payload = base64_encode(b"portrait");
        let kitty = render_image(
            ImageProtocol::Kitty,
            "image/png",
            &payload,
            640,
            480,
            40,
            15,
        );
        assert_eq!(kitty.len(), 1);
        assert!(kitty[0].starts_with("\x1b_Ga=T,f=100"));
        let iterm = render_image(
            ImageProtocol::Iterm2,
            "image/png",
            &payload,
            640,
            480,
            40,
            15,
        );
        assert_eq!(iterm.len(), 1);
        assert!(iterm[0].starts_with("\x1b]1337;File="));
    }

    #[test]
    fn render_image_bytes_encodes_raw_bytes() {
        let lines =
            render_image_bytes(ImageProtocol::None, "image/jpeg", b"1234567890", 0, 0, 0, 0);
        assert_eq!(
            lines,
            vec!["[image: image/jpeg · ?x? · 10 bytes]".to_string()]
        );
        let kitty = render_image_bytes(ImageProtocol::Kitty, "image/jpeg", b"1234", 10, 10, 8, 4);
        assert!(kitty[0].contains(&base64_encode(b"1234")));
    }

    #[test]
    fn rows_for_keeps_the_aspect_ratio() {
        assert_eq!(rows_for(40, 800, 400), 10);
        assert_eq!(rows_for(0, 800, 400), 0);
        assert_eq!(rows_for(40, 0, 400), 0);
        // Extreme portrait source data is clamped so one image cannot eat the
        // whole transcript.
        assert_eq!(rows_for(40, 10, 10000), 40);
    }

    #[test]
    fn is_image_line_recognises_both_protocols() {
        assert!(is_image_line(&kitty_apc(b"x", 4, 2)));
        assert!(is_image_line(&iterm2_osc(b"x", 4, 2, None)));
        assert!(!is_image_line("[image: image/png · 1x1 · 1 bytes]"));
    }

    #[test]
    fn write_verbatim_stashes_the_sequence_and_skips_the_rest_of_the_row() {
        let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 40, 3));
        let seq = kitty_apc(b"porcupine", 4, 2);
        let used = write_verbatim(&mut buf, 0, 1, &seq);
        assert_eq!(used, 40);
        assert_eq!(buf[(0, 1)].symbol(), seq);
        assert!(!buf[(0, 1)].skip);
        // Every following cell on the row is blanked and skipped, so the
        // graphic is never overdrawn by stale text.
        for x in 1..40u16 {
            assert_eq!(buf[(x, 1)].symbol(), " ", "cell {x} not blanked");
            assert!(buf[(x, 1)].skip, "cell {x} not skipped");
        }
        // Rows outside the target are untouched.
        assert_eq!(buf[(0, 0)].symbol(), " ");
        // Out-of-bounds writes are no-ops.
        assert_eq!(write_verbatim(&mut buf, 0, 9, &seq), 0);
    }
}
