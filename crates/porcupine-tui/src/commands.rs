//! Slash-command catalog, `/` autocomplete matching and local `/help` text.

use crate::textwrap;

/// One slash command known to the cockpit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlashCommand {
    /// Command name without the leading slash.
    pub name: &'static str,
    /// One-line description shown in the autocomplete popup.
    pub description: &'static str,
}

/// Every command the cockpit understands, in popup order.
pub const SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "hud",
        description: "switch HUD layout: cockpit|compact|minimal",
    },
    SlashCommand {
        name: "plan",
        description: "show or edit the current plan",
    },
    SlashCommand {
        name: "model",
        description: "pick the active model + thinking",
    },
    SlashCommand {
        name: "login",
        description: "authenticate a provider",
    },
    SlashCommand {
        name: "new",
        description: "start a fresh session",
    },
    SlashCommand {
        name: "resume",
        description: "resume an earlier session",
    },
    SlashCommand {
        name: "subagents",
        description: "list live subagent runs",
    },
    SlashCommand {
        name: "clear",
        description: "clear the transcript",
    },
    SlashCommand {
        name: "help",
        description: "show the command reference",
    },
    SlashCommand {
        name: "quit",
        description: "exit the cockpit",
    },
    SlashCommand {
        name: "mode",
        description: "cycle mode: ask | normal | auto",
    },
    SlashCommand {
        name: "theme",
        description: "pick a theme (8 built-ins, live)",
    },
    SlashCommand {
        name: "thinking",
        // Short enough that the `/help` line stays under 80 columns.
        description: "set thinking: off|low|medium|max",
    },
    SlashCommand {
        name: "logout",
        description: "remove stored provider credentials",
    },
    SlashCommand {
        name: "mcp",
        description: "list MCP servers and their tools",
    },
    SlashCommand {
        name: "anim",
        description: "preview kinetic animations (Esc stops)",
    },
    SlashCommand {
        name: "settings",
        description: "open the settings panel",
    },
    SlashCommand {
        name: "compact",
        description: "compact the transcript, free context",
    },
    SlashCommand {
        name: "cost",
        description: "show the session cost so far",
    },
    SlashCommand {
        name: "usage",
        description: "show token usage and context fuel",
    },
    SlashCommand {
        name: "hotkeys",
        description: "show the keyboard shortcut reference",
    },
    SlashCommand {
        name: "refresh",
        description: "refresh the file index and HUD state",
    },
    // ---- Sprint P2A commands (appended: existing order is preserved) ----
    SlashCommand {
        name: "memory",
        description: "manage durable memory: list, add, remove",
    },
    SlashCommand {
        name: "projects",
        description: "list or switch known projects",
    },
    SlashCommand {
        name: "task",
        description: "list, add or run background tasks",
    },
    SlashCommand {
        name: "cron",
        description: "list, add or remove scheduled timers",
    },
    SlashCommand {
        name: "remind",
        description: "schedule a reminder in the session",
    },
    SlashCommand {
        name: "fork",
        description: "fork the session into a new branch",
    },
    SlashCommand {
        name: "clone",
        description: "clone the session with its full history",
    },
    SlashCommand {
        name: "tree",
        description: "browse the session tree, switch branch",
    },
    SlashCommand {
        name: "name",
        description: "name or rename the current session",
    },
    SlashCommand {
        name: "session",
        description: "show session info: id, path, tokens, cost",
    },
    SlashCommand {
        name: "export",
        description: "export the transcript to markdown or json",
    },
    SlashCommand {
        name: "import",
        description: "import a transcript exported earlier",
    },
    SlashCommand {
        name: "copy",
        description: "copy the last reply to the clipboard",
    },
    SlashCommand {
        name: "init",
        description: "write a starter AGENTS.md for this workspace",
    },
    SlashCommand {
        name: "sandbox",
        description: "show or toggle the tool sandbox",
    },
    SlashCommand {
        name: "reload",
        description: "reload providers, models, skills, settings",
    },
    SlashCommand {
        name: "scoped-models",
        description: "multi-select the models this session may use",
    },
    SlashCommand {
        name: "stacks",
        description: "list the installed skill stacks",
    },
    // ---- Sprint P2B commands (appended: existing order is preserved) ----
    SlashCommand {
        name: "view",
        description: "toggle compact or expanded transcript",
    },
    SlashCommand {
        name: "trace",
        description: "toggle the raw event and tool trace",
    },
    SlashCommand {
        name: "auto",
        description: "switch to auto mode (no prompts)",
    },
    SlashCommand {
        name: "reasoning",
        description: "set the reasoning level (alias of thinking)",
    },
    SlashCommand {
        name: "parity",
        description: "show the live capability parity summary",
    },
    // ---- Sprint P2C commands (appended: existing order is preserved) ----
    SlashCommand {
        name: "guide",
        description: "walk through the cockpit tour",
    },
    SlashCommand {
        name: "reasoning-show",
        description: "show the reasoning settings",
    },
    SlashCommand {
        name: "restart",
        description: "restart the cockpit process",
    },
    SlashCommand {
        name: "update",
        description: "check for and install updates",
    },
    SlashCommand {
        name: "changelog",
        description: "show what changed in this build",
    },
    SlashCommand {
        name: "kill",
        description: "stop a running subagent or tool",
    },
    SlashCommand {
        name: "share",
        description: "share the session with a link",
    },
    SlashCommand {
        name: "extract-stack",
        description: "extract a skill stack from the session",
    },
    SlashCommand {
        name: "craft-stack",
        description: "craft a new skill stack step by step",
    },
    SlashCommand {
        name: "learning",
        description: "record and review learned lessons",
    },
    SlashCommand {
        name: "email",
        description: "configure the email bridge",
    },
    SlashCommand {
        name: "x",
        description: "configure the X bridge",
    },
    SlashCommand {
        name: "voice",
        description: "toggle the voice bridge",
    },
    SlashCommand {
        name: "bridges",
        description: "list and configure message bridges",
    },
    SlashCommand {
        name: "extensions",
        description: "list installed extensions",
    },
    SlashCommand {
        name: "undo",
        description: "undo the last turn's file changes",
    },
    SlashCommand {
        name: "redo",
        description: "redo an undone turn",
    },
    SlashCommand {
        name: "diff",
        description: "show the workspace diff for this session",
    },
    SlashCommand {
        name: "lsp",
        description: "show LSP server status",
    },
    SlashCommand {
        name: "proactive",
        description: "JARVIS mode: on|off|now|channel|interval",
    },
    SlashCommand {
        name: "adaptive",
        description: "adaptive reasoning: on|off|status",
    },
    SlashCommand {
        name: "modes",
        description: "alias for /mode: ask | normal | auto",
    },
    SlashCommand {
        name: "trust",
        description: "trust this workspace for context/skills",
    },
    SlashCommand {
        name: "tokens",
        description: "show live token budget, deferred tools, and prompt-cache breakdown",
    },
    SlashCommand {
        name: "rewind",
        description: "rewind both conversation and workspace files to an earlier turn",
    },
    SlashCommand {
        name: "trigger",
        description: "manage event-driven JARVIS triggers (file, cmd, mcp)",
    },
];

/// Max candidates shown in the autocomplete popup.
pub const MAX_POPUP_ROWS: usize = 6;

/// Commands matching the composer prefix, or an empty vec when the input is
/// not a slash command being typed.
///
/// A single trailing space ends the command token, so `/hud ` (an argument
/// being typed) yields no matches.
pub fn autocomplete_matches(input: &str) -> Vec<&'static SlashCommand> {
    let trimmed = input.trim_start_matches(' ');
    let Some(rest) = trimmed.strip_prefix('/') else {
        return Vec::new();
    };
    if rest.contains(char::is_whitespace) {
        return Vec::new();
    }
    let needle = rest.to_ascii_lowercase();
    SLASH_COMMANDS
        .iter()
        .filter(|c| c.name.starts_with(&needle))
        .collect()
}

/// Width of the `/name` field inside a help cell (`/` + name + padding).
///
/// Sized for the longest command name in the catalog, `/reasoning-show`
/// (15 cells), so no command name is ever truncated.
pub const HELP_NAME_WIDTH: usize = 15;
/// Width of the description field inside a help cell.
///
/// Compact on purpose: three cells (name + space + description) must fit inside
/// the 88-column chat pane alongside the 10-cell row gutter.
pub const HELP_DESC_WIDTH: usize = 9;
/// Total width of a help cell: `/name` field + one space + description field.
pub const HELP_CELL_WIDTH: usize = HELP_NAME_WIDTH + 1 + HELP_DESC_WIDTH;
/// Column stop of the **second** cell, counted from the start of a help row.
///
/// `commands:` heading (9 cells) + one space + one fixed-width cell
/// ([`HELP_CELL_WIDTH`]) = 35, plus the one-space column separator = 36, so the
/// second cell starts at column [`HELP_COLUMN_STOP`] on **every** row — the
/// three columns line up as razor-straight vertical lines.
pub const HELP_COLUMN_STOP: usize = 9 + 1 + HELP_CELL_WIDTH + 1;
/// Column stop of the **third** cell: the second stop plus one more cell and
/// one space of separator.
pub const HELP_COLUMN_STOP_2: usize = HELP_COLUMN_STOP + HELP_CELL_WIDTH + 1;
/// Width of a complete three-column row: the second column stop plus one more
/// cell.
pub const HELP_ROW_WIDTH: usize = HELP_COLUMN_STOP_2 + HELP_CELL_WIDTH;
/// Hard cap on the width of a rendered help row.
pub const HELP_MAX_WIDTH: usize = 88;
/// Maximum number of rows in the `/help` block.
pub const HELP_MAX_ROWS: usize = 26;
/// Number of command columns per help row.
pub const HELP_COLUMNS: usize = 3;
/// Heading that leads the first help row (also the `/help` block marker in the
/// transcript renderer).
pub const HELP_HEADING: &str = "commands:";
/// Leading gutter of a help row (`commands:` plus one space, or its blank
/// equivalent on every following row).
pub const HELP_GUTTER: usize = 10;

/// `/help` output: a compact **three-column** command reference (three commands
/// per row) followed by a single condensed key legend row.
///
/// Layout contract (asserted by the unit tests below):
///
/// * `commands:` + one space ([`HELP_GUTTER`]) precedes the first command cell;
///   the second and third cells start at fixed columns [`HELP_COLUMN_STOP`] and
///   [`HELP_COLUMN_STOP_2`] on **every** row.
/// * A cell is `/name` padded to [`HELP_NAME_WIDTH`], one space, then the
///   description truncated (on a word boundary) and padded to
///   [`HELP_DESC_WIDTH`].
/// * Every three-column row is exactly [`HELP_ROW_WIDTH`] cells (87), which is
///   at most [`HELP_MAX_WIDTH`], so nothing wraps inside the 88-column chat
///   pane of a 120x30 cockpit.
/// * The block is `ceil(SLASH_COMMANDS.len() / 3)` command rows plus one key
///   legend row, capped at [`HELP_MAX_ROWS`] (20 + 1 = 21 rows for the 60
///   commands in the catalog).
///
/// The legend row starts with `Ctrl+` so the transcript renderer can recognise
/// the tail of a `/help` dump (see `draw::help_block_len`).
pub fn help_lines() -> Vec<String> {
    // Row-major split into three columns: command `i` sits at row `i / 3`,
    // column `i % 3`.
    let rows = SLASH_COMMANDS.len().div_ceil(HELP_COLUMNS);
    let mut lines = Vec::with_capacity(rows + 1);
    for row in 0..rows {
        let head = if row == 0 {
            HELP_HEADING.to_string()
        } else {
            " ".repeat(textwrap::width(HELP_HEADING))
        };
        let mut line = format!("{head} ");
        for col in 0..HELP_COLUMNS {
            let idx = row * HELP_COLUMNS + col;
            if let Some(cmd) = SLASH_COMMANDS.get(idx) {
                line.push_str(&help_cell(cmd));
                // Pad to the exact start of the next column: the cell is a
                // fixed width, so this is one separator space.
                if col + 1 < HELP_COLUMNS {
                    let stop = if col == 0 {
                        HELP_COLUMN_STOP
                    } else {
                        HELP_COLUMN_STOP_2
                    };
                    let pad = stop.saturating_sub(textwrap::width(&line)).max(1);
                    line.push_str(&" ".repeat(pad));
                }
            }
        }
        let rem = HELP_ROW_WIDTH.saturating_sub(textwrap::width(&line));
        if rem > 0 {
            line.push_str(&" ".repeat(rem));
        }
        lines.push(line);
    }
    lines.push(help_key_legend());
    lines
}

/// One fixed-width help cell: `/name` padded to `HELP_NAME_WIDTH`, a space, and
/// the description shortened to `HELP_DESC_WIDTH` on a word boundary.
fn help_cell(cmd: &SlashCommand) -> String {
    let name = format!("/{}", cmd.name);
    let name_w = textwrap::width(&name);
    let name_field = if name_w > HELP_NAME_WIDTH {
        // Defensive: never let a long name push the description column.
        textwrap::truncate_hard(&name, HELP_NAME_WIDTH).0
    } else {
        name
    };
    let desc = help_desc(cmd.description);
    let name_pad = HELP_NAME_WIDTH.saturating_sub(textwrap::width(&name_field));
    format!("{}{}{}{}", name_field, " ".repeat(name_pad), " ", desc)
}

/// Shorten `desc` to exactly `HELP_DESC_WIDTH` cells (word boundary when
/// possible, ellipsis when not) so the description column also ends on a
/// straight line.
fn help_desc(desc: &str) -> String {
    let trimmed = desc.trim();
    let w = textwrap::width(trimmed);
    if w <= HELP_DESC_WIDTH {
        // Pad to the field width so the description column ends on a straight
        // line too.
        return format!("{trimmed}{}", " ".repeat(HELP_DESC_WIDTH - w));
    }
    // Keep whole words: trim back to the last space that fits, then add an
    // ellipsis inside the field budget. `trailing` spaces keep the cell a
    // fixed width so the right-hand column stays aligned.
    let body = word_trim(trimmed, HELP_DESC_WIDTH - 1);
    let mut out = format!("{}…", body.trim_end());
    let w = textwrap::width(&out);
    if w > HELP_DESC_WIDTH {
        out = textwrap::truncate_hard(&out, HELP_DESC_WIDTH).0;
    }
    let pad = HELP_DESC_WIDTH.saturating_sub(textwrap::width(&out));
    format!("{out}{}", " ".repeat(pad))
}

/// The single condensed key-legend row that closes the `/help` block.
///
/// It starts with `Ctrl+` so the transcript renderer recognises the tail of a
/// `/help` dump, and stays inside [`HELP_MAX_WIDTH`] columns.
fn help_key_legend() -> String {
    // Condensed to one row that fits HELP_MAX_WIDTH so the whole `/help` block
    // stays `ceil(n/3) + 1` rows and never wraps inside the 88-column chat
    // pane.
    let legend = "Ctrl+T thinking·Ctrl+O tools·Ctrl+K kill·Ctrl+Y yank·Ctrl+B cockpit·Esc cancel"
        .to_string();
    debug_assert!(
        textwrap::width(&legend) <= HELP_MAX_WIDTH,
        "legend is {} cells; must not exceed {HELP_MAX_WIDTH}",
        textwrap::width(&legend)
    );
    legend
}

/// Trim `text` back to the last whole word inside `max` cells (never cutting a
/// word in half), falling back to the raw text when there is no separator.
fn word_trim(text: &str, max: usize) -> String {
    let cut = text.trim_end_matches('…').trim_end();
    if textwrap::width(cut) <= max {
        return cut.to_string();
    }
    let mut used = 0usize;
    let mut end = 0usize;
    let mut last_space: Option<usize> = None;
    for (i, ch) in cut.char_indices() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > max {
            break;
        }
        if ch == ' ' {
            last_space = Some(i);
        }
        used += w;
        end = i + ch.len_utf8();
    }
    match last_space {
        Some(i) if i > 0 => cut[..i].trim_end().to_string(),
        _ => cut[..end].to_string(),
    }
}

/// Look up a command by name.
pub fn find(name: &str) -> Option<&'static SlashCommand> {
    SLASH_COMMANDS
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(name.trim_start_matches('/')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_prefixes() {
        let names = |s: &str| -> Vec<&str> {
            autocomplete_matches(s)
                .into_iter()
                .map(|c| c.name)
                .collect()
        };
        // `/h` lists `hud` first (the Tab-on-empty-composer target), then
        // `help` and `hotkeys` in catalog order.
        assert_eq!(names("/h"), vec!["hud", "help", "hotkeys"]);
        assert_eq!(names("/hu"), vec!["hud"]);
        assert_eq!(names("/he"), vec!["help"]);
        assert_eq!(names("/ho"), vec!["hotkeys"]);
        assert_eq!(names("/quit"), vec!["quit"]);
        // P2A commands are appended after the existing ones.
        assert_eq!(names("/mem"), vec!["memory"]);
        assert_eq!(names("/scoped"), vec!["scoped-models"]);
        assert!(names("/zzz").is_empty());
        assert!(names("hello").is_empty());
        assert!(names("/hud ").is_empty());
    }

    #[test]
    fn help_mentions_every_command() {
        let joined = help_lines().join("\n");
        for cmd in SLASH_COMMANDS {
            assert!(
                joined.contains(&format!("/{}", cmd.name)),
                "missing /{}",
                cmd.name
            );
        }
    }

    #[test]
    fn catalog_has_the_p1_commands() {
        let names: Vec<&str> = SLASH_COMMANDS.iter().map(|c| c.name).collect();
        for expected in ["settings", "compact", "cost", "usage", "hotkeys", "refresh"] {
            assert!(
                names.contains(&expected),
                "missing /{expected} in {names:?}"
            );
        }
        // Every command is looked up case-insensitively, with or without `/`.
        assert_eq!(find("/compact").map(|c| c.name), Some("compact"));
        assert_eq!(find("HOTKEYS").map(|c| c.name), Some("hotkeys"));
        assert!(find("nope").is_none());
    }

    #[test]
    fn catalog_order_keeps_plan_second_for_the_tab_popup() {
        // `Tab` on an empty composer inserts `/` and the popup selects the
        // second entry, so `/plan` must stay at index 1.
        assert_eq!(SLASH_COMMANDS[0].name, "hud");
        assert_eq!(SLASH_COMMANDS[1].name, "plan");
        // The P1 commands keep their order, immediately before the P2A block.
        let names: Vec<&str> = SLASH_COMMANDS.iter().map(|c| c.name).collect();
        let p1 = names.iter().position(|n| *n == "settings").unwrap();
        assert_eq!(
            &names[p1..p1 + 6],
            ["settings", "compact", "cost", "usage", "hotkeys", "refresh"]
        );
        // The 18 P2A commands come next, then the 5 P2B commands, then the 15
        // P2C commands as the tail.
        assert_eq!(
            &names[p1 + 6..p1 + 6 + P2A_COMMANDS.len()],
            super::tests::P2A_COMMANDS
        );
        assert_eq!(
            &names[p1 + 6 + P2A_COMMANDS.len()..p1 + 6 + P2A_COMMANDS.len() + P2B_COMMANDS.len()],
            super::tests::P2B_COMMANDS
        );
        let p2c_start = p1 + 6 + P2A_COMMANDS.len() + P2B_COMMANDS.len();
        assert_eq!(
            &names[p2c_start..p2c_start + P2C_COMMANDS.len()],
            super::tests::P2C_COMMANDS
        );
        // The 4 P3 commands followed by `/proactive` are the tail of the catalog.
        let p3_start = p2c_start + P2C_COMMANDS.len();
        assert_eq!(
            &names[p3_start..p3_start + super::tests::P3_COMMANDS.len()],
            super::tests::P3_COMMANDS
        );
        assert_eq!(
            &names[p3_start + super::tests::P3_COMMANDS.len()..],
            &["proactive", "adaptive", "modes", "trust", "tokens", "rewind", "trigger"]
        );
    }

    /// The 4 commands added by Sprint P3, in catalog order.
    const P3_COMMANDS: [&str; 4] = ["undo", "redo", "diff", "lsp"];

    /// The 15 commands added by Sprint P2C, in catalog order.
    const P2C_COMMANDS: [&str; 15] = [
        "guide",
        "reasoning-show",
        "restart",
        "update",
        "changelog",
        "kill",
        "share",
        "extract-stack",
        "craft-stack",
        "learning",
        "email",
        "x",
        "voice",
        "bridges",
        "extensions",
    ];

    #[test]
    fn catalog_has_the_p2c_and_p3_commands_and_the_64_entry_total() {
        let names: Vec<&str> = SLASH_COMMANDS.iter().map(|c| c.name).collect();
        for expected in P2C_COMMANDS {
            assert!(
                names.contains(&expected),
                "missing /{expected} in {names:?}"
            );
        }
        for expected in P3_COMMANDS {
            assert!(
                names.contains(&expected),
                "missing /{expected} in {names:?}"
            );
        }
        assert_eq!(SLASH_COMMANDS.len(), 71, "catalog must hold 71 commands");
        // `/plan` stays at index 1 for the Tab popup.
        assert_eq!(SLASH_COMMANDS[1].name, "plan");
        // No duplicates.
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), names.len(), "duplicate command names");
    }

    #[test]
    fn p2c_commands_are_reachable_by_prefix() {
        let names = |s: &str| -> Vec<&str> {
            autocomplete_matches(s)
                .into_iter()
                .map(|c| c.name)
                .collect()
        };
        assert_eq!(names("/gui"), vec!["guide"]);
        assert_eq!(names("/reasoning-s"), vec!["reasoning-show"]);
        assert_eq!(names("/rest"), vec!["restart"]);
        assert_eq!(names("/upd"), vec!["update"]);
        assert_eq!(names("/chan"), vec!["changelog"]);
        assert_eq!(names("/ki"), vec!["kill"]);
        assert_eq!(names("/sha"), vec!["share"]);
        assert_eq!(names("/extract"), vec!["extract-stack"]);
        assert_eq!(names("/craft"), vec!["craft-stack"]);
        assert_eq!(names("/lear"), vec!["learning"]);
        assert_eq!(names("/em"), vec!["email"]);
        assert_eq!(names("/x"), vec!["x"]);
        assert_eq!(names("/vo"), vec!["voice"]);
        assert_eq!(names("/brid"), vec!["bridges"]);
        assert_eq!(names("/exten"), vec!["extensions"]);
    }

    #[test]
    fn the_longest_name_fits_the_help_name_field() {
        let longest = SLASH_COMMANDS
            .iter()
            .map(|c| textwrap::width(&format!("/{}", c.name)))
            .max()
            .unwrap_or(0);
        assert!(
            longest <= HELP_NAME_WIDTH,
            "longest `/name` is {longest} cells; HELP_NAME_WIDTH is {HELP_NAME_WIDTH}"
        );
    }

    /// The 5 commands added by Sprint P2B, in catalog order.
    const P2B_COMMANDS: [&str; 5] = ["view", "trace", "auto", "reasoning", "parity"];

    /// The 18 commands added by Sprint P2A, in catalog order.
    const P2A_COMMANDS: [&str; 18] = [
        "memory",
        "projects",
        "task",
        "cron",
        "remind",
        "fork",
        "clone",
        "tree",
        "name",
        "session",
        "export",
        "import",
        "copy",
        "init",
        "sandbox",
        "reload",
        "scoped-models",
        "stacks",
    ];

    #[test]
    fn catalog_has_the_p2a_commands() {
        let names: Vec<&str> = SLASH_COMMANDS.iter().map(|c| c.name).collect();
        for expected in P2A_COMMANDS {
            assert!(
                names.contains(&expected),
                "missing /{expected} in {names:?}"
            );
        }
        // Every command has a non-empty one-line description.
        for cmd in SLASH_COMMANDS {
            assert!(
                !cmd.description.is_empty(),
                "/{} has no description",
                cmd.name
            );
            assert!(
                !cmd.description.contains('\n'),
                "/{} description must be one line",
                cmd.name
            );
        }
        assert_eq!(
            find("/scoped-models").map(|c| c.name),
            Some("scoped-models")
        );
        assert_eq!(find("TREE").map(|c| c.name), Some("tree"));
    }

    #[test]
    fn slash_autocomplete_is_not_swamped_by_the_new_commands() {
        let names = |s: &str| -> Vec<&str> {
            autocomplete_matches(s)
                .into_iter()
                .map(|c| c.name)
                .collect()
        };
        // The existing commands keep their positions: the P2A additions are
        // appended, so they only ever show up after the P1 block.
        assert_eq!(names("/h"), vec!["hud", "help", "hotkeys"]);
        // P2C commands are appended after the older blocks, so they only ever
        // show up at the tail of a prefix match.
        assert_eq!(
            names("/c"),
            vec![
                "clear",
                "compact",
                "cost",
                "cron",
                "clone",
                "copy",
                "changelog",
                "craft-stack"
            ]
        );
        assert_eq!(names("/co"), vec!["compact", "cost", "copy"]);
        assert_eq!(
            names("/s"),
            vec![
                "subagents",
                "settings",
                "session",
                "sandbox",
                "scoped-models",
                "stacks",
                "share"
            ]
        );
        assert_eq!(
            names("/r"),
            vec![
                "resume",
                "refresh",
                "remind",
                "reload",
                "reasoning",
                "reasoning-show",
                "restart",
                "redo",
                "rewind"
            ]
        );
        assert_eq!(names("/u"), vec!["usage", "update", "undo"]);
        // P2B commands are reachable by prefix.
        assert_eq!(names("/v"), vec!["view", "voice"]);
        assert_eq!(
            names("/t"),
            vec![
                "theme", "thinking", "task", "tree", "trace", "trust", "tokens", "trigger"
            ]
        );
        assert_eq!(names("/a"), vec!["anim", "auto", "adaptive"]);
        assert_eq!(
            names("/re"),
            vec![
                "resume",
                "refresh",
                "remind",
                "reload",
                "reasoning",
                "reasoning-show",
                "restart",
                "redo",
                "rewind"
            ]
        );
        assert_eq!(names("/p"), vec!["plan", "projects", "parity", "proactive"]);
        // A single `/` still lists the whole catalog in popup order.
        assert_eq!(names("/").len(), SLASH_COMMANDS.len());
    }

    #[test]
    fn help_documents_thinking_and_tool_output_toggles() {
        let joined = help_lines().join("\n");
        assert!(joined.contains("Ctrl+T thinking"), "{joined}");
        assert!(joined.contains("Ctrl+O tools"), "{joined}");
        assert!(joined.contains("Ctrl+B cockpit"), "{joined}");
        assert!(joined.contains("Esc cancel"), "{joined}");
        // `commands:` leads the first command row; three commands share a row.
        let lines = help_lines();
        assert!(
            lines[0].starts_with(HELP_HEADING),
            "heading missing: {:?}",
            lines[0]
        );
        assert!(lines[0].contains("/hud"), "{:?}", lines[0]);
        assert!(
            lines[0].contains(&format!("/{}", SLASH_COMMANDS[1].name)),
            "second column missing on the first row: {:?}",
            lines[0]
        );
        assert!(
            lines[0].contains(&format!("/{}", SLASH_COMMANDS[2].name)),
            "third column missing on the first row: {:?}",
            lines[0]
        );
        // ceil(n/3) command rows, then a single condensed legend row.
        assert_eq!(
            lines.len(),
            SLASH_COMMANDS.len().div_ceil(HELP_COLUMNS) + 1,
            "three commands per row, then one key legend row"
        );
        let legend = lines.len() - 1;
        assert!(lines[legend].starts_with("Ctrl+"), "{:?}", lines[legend]);
        // Every command appears in the three-column block.
        let block = lines[..legend].join("\n");
        for cmd in SLASH_COMMANDS {
            assert!(
                block.contains(&format!("/{}", cmd.name)),
                "missing /{}",
                cmd.name
            );
        }
    }

    #[test]
    fn help_columns_start_at_the_same_cells_on_every_row() {
        let lines = help_lines();
        let rows = SLASH_COMMANDS.len().div_ceil(HELP_COLUMNS);
        assert!(lines.len() >= rows, "expected at least {rows} command rows");
        for (i, line) in lines.iter().take(rows).enumerate() {
            let cells: Vec<char> = line.chars().collect();
            // Every column starts at a fixed cell: 10 (after `commands: ` or its
            // blank equivalent), HELP_COLUMN_STOP and HELP_COLUMN_STOP_2.
            for (col, stop) in [
                (0usize, HELP_GUTTER),
                (1, HELP_COLUMN_STOP),
                (2, HELP_COLUMN_STOP_2),
            ] {
                let Some(cmd) = SLASH_COMMANDS.get(i * HELP_COLUMNS + col) else {
                    continue;
                };
                let head: String = cells.iter().skip(stop).take(HELP_NAME_WIDTH).collect();
                assert!(
                    head.starts_with(&format!("/{}", cmd.name)),
                    "row {i}: column {col} does not start at cell {stop}: {line:?}"
                );
                // Descriptions start at the same cell too (name field + space).
                assert_eq!(
                    cells.get(stop + HELP_NAME_WIDTH),
                    Some(&' '),
                    "row {i}: description separator missing in column {col}: {line:?}"
                );
            }
        }
    }

    #[test]
    fn help_rows_fit_the_88_column_chat_pane() {
        let lines = help_lines();
        for line in &lines {
            let w = textwrap::width(line);
            assert!(
                w <= HELP_MAX_WIDTH,
                "help row is {w} cells (max {HELP_MAX_WIDTH}): {line}"
            );
        }
        assert!(
            lines.len() <= HELP_MAX_ROWS,
            "help is {} rows; must stay at or under {HELP_MAX_ROWS}",
            lines.len()
        );
        // Every command row is exactly HELP_ROW_WIDTH cells, so the block is a
        // clean rectangle.
        for (i, line) in lines
            .iter()
            .take(SLASH_COMMANDS.len().div_ceil(HELP_COLUMNS))
            .enumerate()
        {
            assert_eq!(
                textwrap::width(line),
                HELP_ROW_WIDTH,
                "row {i} is ragged ({} != {HELP_ROW_WIDTH}): {line:?}",
                textwrap::width(line)
            );
        }
    }
}
