#![deny(clippy::all)]

mod rpc_bridge;

use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use globset::GlobBuilder;
use ignore::WalkBuilder;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Terminal;
use rpc_bridge::{RpcEvent, TsRpcBridge};
use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const WARM_NEON_ORANGE: Color = Color::Rgb(255, 122, 51); // #FF7A33
const SOFT_ORANGE: Color = Color::Rgb(245, 158, 108); // #F59E6C
const TEXT_LIGHT: Color = Color::Rgb(236, 236, 236); // #ECECEC
const MUTED: Color = Color::Rgb(156, 163, 175); // #9CA3AF
const DIM: Color = Color::Rgb(107, 114, 128); // #6B7280

const WORDMARK: [&str; 6] = [
    "██████╗  ██████╗ ██████╗  ██████╗██╗   ██╗██████╗ ██╗███╗   ██╗███████╗",
    "██╔══██╗██╔═══██╗██╔══██╗██╔════╝██║   ██║██╔══██╗██║████╗  ██║██╔════╝",
    "██████╔╝██║   ██║██████╔╝██║     ██║   ██║██████╔╝██║██╔██╗ ██║█████╗  ",
    "██╔═══╝ ██║   ██║██╔══██╗██║     ██║   ██║██╔═══╝ ██║██║╚██╗██║██╔══╝  ",
    "██║     ╚██████╔╝██║  ██║╚██████╗╚██████╔╝██║     ██║██║ ╚████║███████╗",
    "╚═╝      ╚═════╝ ╚═╝  ╚═╝ ╚═════╝ ╚═════╝ ╚═╝     ╚═╝╚═╝  ╚═══╝╚══════╝",
];

fn print_help() {
    println!(
        "porcupine-rs v{VERSION} — Rust-first Porcupine Core & Neon-Orange TUI\n\
         \n\
         Usage:\n\
         \x20 porcupine-rs                 Launch instant (<15ms) Rust TUI bridged to TS runtime\n\
         \x20 porcupine-rs --version       Print version natively in Rust (<5ms)\n\
         \x20 porcupine-rs --help          Show this help (<5ms)\n\
         \x20 porcupine-rs find <glob>     Fast native .gitignore-aware file search\n\
         \x20 porcupine-rs grep <pattern>  Fast native .gitignore-aware content search"
    );
}

fn run_native_find(pattern: &str, root: &Path) -> Result<(), String> {
    let normalized = if pattern.contains('/') {
        pattern.to_string()
    } else {
        format!("**/{pattern}")
    };
    let matcher = GlobBuilder::new(&normalized)
        .literal_separator(false)
        .build()
        .map_err(|e| format!("Invalid glob: {e}"))?
        .compile_matcher();

    let walker = WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .git_ignore(true)
        .filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            n != ".git" && n != "node_modules"
        })
        .build();

    for entry in walker.flatten() {
        let p = entry.path();
        if p == root {
            continue;
        }
        if let Ok(rel) = p.strip_prefix(root) {
            let rel_s = rel.to_string_lossy();
            if matcher.is_match(rel_s.as_ref())
                || p.file_name().map(|n| matcher.is_match(n)).unwrap_or(false)
            {
                println!("{rel_s}");
            }
        }
    }
    Ok(())
}

fn run_native_grep(pattern: &str, root: &Path) -> Result<(), String> {
    let re = regex::Regex::new(pattern).map_err(|e| format!("Invalid regex: {e}"))?;
    let walker = WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .git_ignore(true)
        .filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            n != ".git" && n != "node_modules"
        })
        .build();

    for entry in walker.flatten() {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        if !re.is_match(&content) {
            continue;
        }
        let display = entry
            .path()
            .strip_prefix(root)
            .unwrap_or(entry.path())
            .to_string_lossy();
        for (idx, line) in content.lines().enumerate() {
            if re.is_match(line) {
                println!("{display}:{}: {line}", idx + 1);
            }
        }
    }
    Ok(())
}

fn locate_cli_js() -> Option<PathBuf> {
    if let Ok(p) = env::var("PORCUPINE_CLI_JS") {
        let path = PathBuf::from(p);
        if path.exists() {
            return Some(path);
        }
    }
    if let Ok(exe) = env::current_exe() {
        // Porcupine/packages/core-rs/target/release/porcupine-rs -> Porcupine/packages/coding-agent/dist/cli.js
        for ancestor in exe.ancestors() {
            let candidate = ancestor.join("packages/coding-agent/dist/cli.js");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

struct AppState {
    messages: Vec<(String, String)>,
    input: String,
    status: String,
    streaming: bool,
}

fn run_tui() -> Result<(), String> {
    let cwd = env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_string());

    // Enter TUI immediately (<15ms) while spawning TS RPC bridge in background.
    let mut bridge = TsRpcBridge::spawn(locate_cli_js(), &cwd).ok();

    enable_raw_mode().map_err(|e| e.to_string())?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen).map_err(|e| e.to_string())?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).map_err(|e| e.to_string())?;

    let mut state = AppState {
        messages: vec![(
            "system".into(),
            format!(
                "Porcupine Rust Core v{VERSION} (Neon Orange) — TS RPC bridge {}",
                if bridge.is_some() { "connected" } else { "offline" }
            ),
        )],
        input: String::new(),
        status: "Ready • Enter to send • Ctrl+C / /quit to exit".into(),
        streaming: false,
    };

    let run_result: Result<(), String> = (|| {
        loop {
            // Drain incoming events from TS RPC runtime
            if let Some(ref b) = bridge {
                while let Ok(ev) = b.events.try_recv() {
                    match ev {
                        RpcEvent::Ready => {}
                        RpcEvent::TextDelta(delta) => {
                            if state.messages.last().map(|(r, _)| r.as_str()) == Some("assistant") {
                                if let Some((_, body)) = state.messages.last_mut() {
                                    body.push_str(&delta);
                                }
                            } else {
                                state.messages.push(("assistant".into(), delta));
                            }
                        }
                        RpcEvent::ToolStart { name } => {
                            state.status = format!("Running tool: {name}...");
                        }
                        RpcEvent::ToolEnd { name, is_error } => {
                            state.status = if is_error {
                                format!("Tool failed: {name}")
                            } else {
                                format!("Tool done: {name}")
                            };
                        }
                        RpcEvent::TurnEnd => {
                            state.streaming = false;
                            state.status = "Ready • Enter to send • Ctrl+C / /quit to exit".into();
                        }
                        RpcEvent::Error(err) => {
                            state.streaming = false;
                            state.messages.push(("error".into(), err));
                            state.status = "Error received from TS runtime".into();
                        }
                        RpcEvent::Exited => {
                            state.streaming = false;
                            state.status = "TS RPC runtime exited".into();
                        }
                    }
                }
            }

            terminal
                .draw(|frame| {
                    let area = frame.area();
                    let rule = "─".repeat(area.width as usize);
                    let chunks = Layout::default()
                        .direction(Direction::Vertical)
                        .constraints([
                            Constraint::Min(8),
                            Constraint::Length(1),
                            Constraint::Length(1),
                            Constraint::Length(1),
                            Constraint::Length(1),
                        ])
                        .split(area);

                    let mut body_lines: Vec<Line> = Vec::new();
                    if area.width >= 73 {
                        for row in WORDMARK {
                            body_lines.push(Line::from(Span::styled(
                                row,
                                Style::default()
                                    .fg(WARM_NEON_ORANGE)
                                    .add_modifier(Modifier::BOLD),
                            )));
                        }
                    } else {
                        body_lines.push(Line::from(Span::styled(
                            "porcupine",
                            Style::default()
                                .fg(WARM_NEON_ORANGE)
                                .add_modifier(Modifier::BOLD),
                        )));
                    }
                    body_lines.push(Line::from(Span::styled(
                        format!("porcupine v{VERSION}"),
                        Style::default().fg(DIM),
                    )));
                    body_lines.push(Line::from(vec![
                        Span::styled("ctrl+c/ctrl+d ", Style::default().fg(DIM)),
                        Span::styled("exit", Style::default().fg(MUTED)),
                        Span::styled(" · ", Style::default().fg(DIM)),
                        Span::styled("/quit ", Style::default().fg(DIM)),
                        Span::styled("quit", Style::default().fg(MUTED)),
                        Span::styled(" · ", Style::default().fg(DIM)),
                        Span::styled("enter ", Style::default().fg(DIM)),
                        Span::styled("send", Style::default().fg(MUTED)),
                    ]));
                    body_lines.push(Line::from(""));

                    for (role, text) in &state.messages {
                        let (prefix, color) = match role.as_str() {
                            "user" => ("› ", WARM_NEON_ORANGE),
                            "assistant" => ("", TEXT_LIGHT),
                            "error" => ("error: ", Color::Red),
                            _ => ("", DIM),
                        };
                        body_lines.push(Line::from(vec![
                            Span::styled(
                                prefix,
                                Style::default().fg(color).add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(
                                text.as_str(),
                                Style::default().fg(if role == "system" { DIM } else { TEXT_LIGHT }),
                            ),
                        ]));
                    }

                    let chat = Paragraph::new(body_lines)
                        .wrap(Wrap { trim: false })
                        .block(Block::default().borders(Borders::NONE));
                    frame.render_widget(chat, chunks[0]);

                    let top_rule = Paragraph::new(Span::styled(
                        rule.as_str(),
                        Style::default().fg(WARM_NEON_ORANGE),
                    ));
                    frame.render_widget(top_rule, chunks[1]);

                    let prompt_line = Paragraph::new(Line::from(vec![
                        Span::styled("› ", Style::default().fg(WARM_NEON_ORANGE)),
                        Span::styled(state.input.as_str(), Style::default().fg(TEXT_LIGHT)),
                    ]));
                    frame.render_widget(prompt_line, chunks[2]);

                    let bottom_rule = Paragraph::new(Span::styled(
                        rule.as_str(),
                        Style::default().fg(SOFT_ORANGE),
                    ));
                    frame.render_widget(bottom_rule, chunks[3]);

                    let footer = Paragraph::new(Line::from(vec![
                        Span::styled(format!("{cwd}  "), Style::default().fg(DIM)),
                        Span::styled(state.status.as_str(), Style::default().fg(MUTED)),
                    ]));
                    frame.render_widget(footer, chunks[4]);
                })
                .map_err(|e| e.to_string())?;

            if event::poll(Duration::from_millis(16)).map_err(|e| e.to_string())? {
                if let Event::Key(key) = event::read().map_err(|e| e.to_string())? {
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('d'))
                    {
                        break;
                    }
                    match key.code {
                        KeyCode::Enter => {
                            let prompt = state.input.trim().to_string();
                            state.input.clear();
                            if prompt == "/quit" || prompt == "/exit" {
                                break;
                            }
                            if !prompt.is_empty() {
                                state.messages.push(("user".into(), prompt.clone()));
                                if let Some(ref mut b) = bridge {
                                    state.streaming = true;
                                    state.status = "Streaming from TS runtime...".into();
                                    if let Err(err) = b.send_prompt(prompt) {
                                        state.messages.push(("error".into(), err));
                                        state.streaming = false;
                                    }
                                } else {
                                    state.messages.push((
                                        "error".into(),
                                        "TS RPC bridge not running".into(),
                                    ));
                                }
                            }
                        }
                        KeyCode::Backspace => {
                            state.input.pop();
                        }
                        KeyCode::Char(c) => {
                            state.input.push(c);
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    })();

    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();
    if let Some(ref mut b) = bridge {
        b.shutdown();
    }
    run_result
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    match args.first().map(|s| s.as_str()) {
        Some("--version" | "-v") => println!("{VERSION}"),
        Some("--help" | "-h") => print_help(),
        Some("find") => {
            let pattern = args.get(1).map(|s| s.as_str()).unwrap_or("*");
            if let Err(e) = run_native_find(pattern, &cwd) {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
        Some("grep") => {
            let Some(pattern) = args.get(1) else {
                eprintln!("Usage: porcupine-rs grep <pattern>");
                std::process::exit(1);
            };
            if let Err(e) = run_native_grep(pattern, &cwd) {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
        None => {
            if let Err(e) = run_tui() {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
        Some(other) => {
            eprintln!("Unknown command: {other}. Run `porcupine-rs --help`.");
            std::process::exit(1);
        }
    }
}
