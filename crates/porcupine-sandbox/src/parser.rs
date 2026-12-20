//! Conservative POSIX-shell command parsing used by the policy engine.
//!
//! The goal is *detection*, not faithful emulation: we split a command string
//! into the individual simple commands a shell could end up executing
//! (`&&`, `||`, `;`, `|`, `&`, newlines, subshells, command substitution),
//! record every output redirection target, and collect opaque "unresolved"
//! fragments (e.g. the body of `eval`) that the policy engine must treat
//! conservatively.
//!
//! Quote handling follows the shell: `'...'` is fully literal, `"..."` keeps
//! backslash escapes for `\" \\ \$ \`` only, and a backslash outside quotes
//! escapes the next character. Word splitting stops at shell metacharacters.

/// A single parsed command word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    /// Unquoted text with inner quotes removed and glob characters preserved
    /// (`*`, `?`, `[...]` survive, so glob rules can see them).
    pub text: String,
    /// True when any part of the word was quoted and contained a glob
    /// metacharacter. Such words are literal to the shell and must never be
    /// treated as glob expansions.
    pub has_quoted_glob: bool,
}

impl Word {
    /// True when the word would be subject to pathname expansion by a shell.
    pub fn is_glob(&self) -> bool {
        !self.has_quoted_glob && looks_like_glob(&self.text)
    }
}

fn looks_like_glob(text: &str) -> bool {
    if text.contains('*') || text.contains('?') {
        return true;
    }
    // `[abc]` style character class (ignore the common `[!...]` negation which
    // is still a glob, so any bracket pair counts).
    matches!(
        (text.find('['), text.rfind(']')),
        (Some(open), Some(close)) if close > open + 1
    )
}

/// One simple command (a single pipeline stage).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SimpleCommand {
    /// Argument words in order (argv[0] is the command name).
    pub words: Vec<Word>,
    /// Redirection targets that the shell will create/truncate (stdout/stderr
    /// `>`/`>>`/`&>`/`>|`), including fd-numbered forms (`2>file`).
    pub write_targets: Vec<String>,
    /// Redirection targets that only need to be readable (`<file`, `<<<...`).
    pub read_targets: Vec<String>,
    /// True when the command appears inside a substituted context (`$(...)` or
    /// backticks): its stdout is captured, not printed.
    pub substituted: bool,
    /// True when the command is part of a pipeline (`a | b`).
    pub piped: bool,
    /// True when this command's stdout feeds a shell interpreter.
    pub piped_to_shell: bool,
    /// A nested `eval`/`sh -c`/here-string argument that could not be fully
    /// parsed; the engine scans this text conservatively.
    pub opaque: Vec<String>,
    /// Alternative spellings of the same command with redirections stripped
    /// (used for hardline `redirect to protected path` checks).
    pub redirect_alts: Vec<String>,
}

impl SimpleCommand {
    /// The command name (argv[0]) or an empty string.
    pub fn program(&self) -> &str {
        self.words.first().map(|w| w.text.as_str()).unwrap_or("")
    }

    /// Argument words after argv[0].
    pub fn args(&self) -> &[Word] {
        if self.words.is_empty() {
            &[]
        } else {
            &self.words[1..]
        }
    }

    /// Whether argv[0] was quoted (so `"rm"` is recognized as `rm`).
    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }
}

/// Result of parsing a full command line.
#[derive(Debug, Clone, Default)]
pub struct ParsedScript {
    /// Every simple command in execution order.
    pub commands: Vec<SimpleCommand>,
    /// Command separators seen at the top level, in order.
    pub separators: Vec<Separator>,
    /// True when the script contains `$(...)` or backtick substitution.
    pub has_substitution: bool,
    /// True when the script contains `<(cmd)` / `>(cmd)` process substitution.
    pub has_process_substitution: bool,
    /// True when the script contains a subshell group `( ... )`.
    pub has_subshell: bool,
    /// True when the script contains a brace group `{ ...; }`.
    pub has_brace_group: bool,
    /// True when the script is empty / whitespace only.
    pub is_empty: bool,
    /// True when the parser gave up (unterminated quote, runaway nesting).
    pub malformed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Separator {
    And,
    Or,
    Seq,
    Pipe,
    Background,
    Newline,
}

impl Separator {
    pub fn label(&self) -> &'static str {
        match self {
            Separator::And => "&&",
            Separator::Or => "||",
            Separator::Seq => ";",
            Separator::Pipe => "|",
            Separator::Background => "&",
            Separator::Newline => "\\n",
        }
    }
}

const MAX_DEPTH: usize = 16;
/// Maximum number of simple commands we are willing to model per script.
const MAX_COMMANDS: usize = 512;

/// Parse a command line into simple commands.
///
/// Never panics. Malformed input (unterminated quotes, runaway nesting) sets
/// [`ParsedScript::malformed`] and still returns whatever was parsed.
pub fn parse(script: &str) -> ParsedScript {
    let mut out = ParsedScript {
        is_empty: script.trim().is_empty(),
        ..Default::default()
    };
    let mut parser = Parser {
        chars: script.chars().collect(),
        pos: 0,
        out: &mut out,
    };
    parser.parse_sequence(0, false, false);
    // Mark commands whose stdout feeds a shell interpreter.
    for i in 0..out.commands.len() {
        if i + 1 < out.commands.len() && out.commands[i].piped {
            let right = out.commands[i + 1].program().to_string();
            if is_posix_shell(&right) {
                out.commands[i].piped_to_shell = true;
            }
        }
    }
    if out.commands.len() > MAX_COMMANDS {
        out.commands.truncate(MAX_COMMANDS);
        out.malformed = true;
    }
    out
}

struct Parser<'a> {
    chars: Vec<char>,
    pos: usize,
    out: &'a mut ParsedScript,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }

    /// Parse a sequence of commands until EOF or an unmatched `)` (when
    /// `in_group` is set).
    fn parse_sequence(&mut self, depth: usize, in_group: bool, substituted: bool) {
        if depth > MAX_DEPTH {
            self.out.malformed = true;
            return;
        }
        let mut current = SimpleCommand {
            substituted,
            ..Default::default()
        };
        let mut piped = false;
        // Whether the previous token was a redirection operator that still
        // needs its target word.
        let mut pending_redirect: Option<RedirectKind> = None;
        let mut pending_heredocs: Vec<String> = Vec::new();
        let mut redir_starts: Vec<usize> = Vec::new();
        let mut line_start = self.pos;

        while let Some(c) = self.peek() {
            // Whitespace (not newline).
            if c == ' ' || c == '\t' || c == '\r' {
                self.pos += 1;
                continue;
            }

            // Newline terminates a command unless escaped.
            if c == '\n' {
                if !redir_starts.is_empty() {
                    let alt = self.line_without_redirs(line_start, &redir_starts);
                    if !alt.is_empty() {
                        current.redirect_alts.push(alt);
                    }
                    redir_starts.clear();
                }
                self.pos += 1;
                // Consume any heredoc bodies queued on the line that just ended,
                // after all trailing commands/redirections on that line were parsed.
                for delim in pending_heredocs.drain(..) {
                    let body = self.read_heredoc_body_lines(&delim);
                    if !body.trim().is_empty() {
                        current.opaque.push(body);
                    }
                }
                self.flush(&mut current, &mut pending_redirect, piped);
                piped = false;
                self.out.separators.push(Separator::Newline);
                line_start = self.pos;
                continue;
            }

            // Shell comments: `#` at the start of a word.
            if c == '#' && current.words.is_empty() && pending_redirect.is_none() {
                while let Some(ch) = self.peek() {
                    self.pos += 1;
                    if ch == '\n' {
                        self.out.separators.push(Separator::Newline);
                        break;
                    }
                }
                continue;
            }

            // Line continuation.
            if c == '\\' && self.peek_at(1) == Some('\n') {
                self.pos += 2;
                continue;
            }

            // Command separators.
            if c == '&' {
                if self.peek_at(1) == Some('&') {
                    if !redir_starts.is_empty() {
                        let alt = self.line_without_redirs(line_start, &redir_starts);
                        if !alt.is_empty() {
                            current.redirect_alts.push(alt);
                        }
                        redir_starts.clear();
                    }
                    self.pos += 2;
                    self.flush(&mut current, &mut pending_redirect, piped);
                    piped = false;
                    self.out.separators.push(Separator::And);
                    line_start = self.pos;
                } else if self.peek_at(1) == Some('>') {
                    // `&>file` / `&>>file`: redirect both streams.
                    self.pos += 2;
                    let append = self.peek() == Some('>');
                    if append {
                        self.pos += 1;
                    }
                    pending_redirect = Some(if append {
                        RedirectKind::WriteAppend
                    } else {
                        RedirectKind::Write
                    });
                } else {
                    // Bare `&`: background separator (not `&&`).
                    if !redir_starts.is_empty() {
                        let alt = self.line_without_redirs(line_start, &redir_starts);
                        if !alt.is_empty() {
                            current.redirect_alts.push(alt);
                        }
                        redir_starts.clear();
                    }
                    self.pos += 1;
                    self.flush(&mut current, &mut pending_redirect, piped);
                    piped = false;
                    self.out.separators.push(Separator::Background);
                    line_start = self.pos;
                }
                continue;
            }

            if c == '|' {
                if self.peek_at(1) == Some('|') {
                    if !redir_starts.is_empty() {
                        let alt = self.line_without_redirs(line_start, &redir_starts);
                        if !alt.is_empty() {
                            current.redirect_alts.push(alt);
                        }
                        redir_starts.clear();
                    }
                    self.pos += 2;
                    self.flush(&mut current, &mut pending_redirect, piped);
                    piped = false;
                    self.out.separators.push(Separator::Or);
                    line_start = self.pos;
                } else if self.peek_at(1) == Some('&') {
                    // `|&` (bash): pipe stdout+stderr.
                    self.pos += 2;
                    self.flush(&mut current, &mut pending_redirect, true);
                    piped = false;
                    self.out.separators.push(Separator::Pipe);
                } else {
                    if !redir_starts.is_empty() {
                        let alt = self.line_without_redirs(line_start, &redir_starts);
                        if !alt.is_empty() {
                            current.redirect_alts.push(alt);
                        }
                        redir_starts.clear();
                    }
                    self.pos += 1;
                    // The producer stage is marked `piped`; the consumer is not.
                    self.flush(&mut current, &mut pending_redirect, true);
                    piped = false;
                    self.out.separators.push(Separator::Pipe);
                    line_start = self.pos;
                }
                continue;
            }

            if c == ';' {
                if !redir_starts.is_empty() {
                    let alt = self.line_without_redirs(line_start, &redir_starts);
                    if !alt.is_empty() {
                        current.redirect_alts.push(alt);
                    }
                    redir_starts.clear();
                }
                self.pos += 1;
                if self.peek() == Some(';') {
                    // `;;` / `;&` case terminators: treat as a separator.
                    self.pos += 1;
                }
                self.flush(&mut current, &mut pending_redirect, piped);
                piped = false;
                self.out.separators.push(Separator::Seq);
                line_start = self.pos;
                continue;
            }

            // Subshell group or command substitution.
            if c == '(' {
                self.out.has_subshell = true;
                self.pos += 1;
                self.flush(&mut current, &mut pending_redirect, piped);
                piped = false;
                self.parse_sequence(depth + 1, true, substituted);
                if self.peek() == Some(')') {
                    self.pos += 1;
                } else {
                    self.out.malformed = true;
                }
                continue;
            }

            if c == ')' {
                if in_group {
                    self.flush(&mut current, &mut pending_redirect, piped);
                    return;
                }
                // Stray `)` — skip it, parser stays conservative via malformed.
                self.out.malformed = true;
                self.pos += 1;
                continue;
            }

            // Brace groups `{ cmd; }`.
            if c == '{' {
                // Only when `{` is a standalone word.
                let next = self.peek_at(1);
                if matches!(next, Some(' ') | Some('\t') | Some('\n') | None) && current.words.is_empty() {
                    self.out.has_brace_group = true;
                    self.pos += 1;
                    continue;
                }
            }
            if c == '}' {
                let next = self.peek_at(1);
                if matches!(next, Some(' ') | Some('\t') | Some(';') | Some('\n') | None) {
                    self.pos += 1;
                    self.flush(&mut current, &mut pending_redirect, piped);
                    piped = false;
                    continue;
                }
            }

            // Process substitution `<(cmd)` / `>(cmd)`.
            if (c == '<' || c == '>') && self.peek_at(1) == Some('(') {
                self.out.has_process_substitution = true;
                self.pos += 2;
                self.parse_sequence(depth + 1, true, true);
                if self.peek() == Some(')') {
                    self.pos += 1;
                } else {
                    self.out.malformed = true;
                }
                continue;
            }

            // Heredocs: `<<EOF ... EOF`. Queue the delimiter so any trailing
            // redirections or chained commands on the same line (e.g.
            // `cat <<EOF; rm -rf /` or `cat <<EOF > /etc/passwd`) are still
            // parsed before the heredoc body is consumed after `\n`.
            if c == '<' && self.peek_at(1) == Some('<') && self.peek_at(2) != Some('<') {
                self.pos += 2;
                let mut strip_tabs = false;
                if self.peek() == Some('-') {
                    strip_tabs = true;
                    self.pos += 1;
                }
                while matches!(self.peek(), Some(' ') | Some('\t')) {
                    self.pos += 1;
                }
                let (delim, _) = self.read_word(0);
                let _ = strip_tabs;
                if !delim.is_empty() {
                    pending_heredocs.push(delim);
                }
                // `<<<` (herestring) is handled by the generic `<` path below.
                continue;
            }

            // Redirections.
            if c == '>' || c == '<' || (c.is_ascii_digit() && self.is_fd_redirect()) {
                redir_starts.push(self.pos);
                if c.is_ascii_digit() {
                    // Consume the fd number; the operator follows.
                    self.pos += 1;
                }
                let op = self.bump().unwrap_or('>');
                let kind = match op {
                    '>' => {
                        let append = self.peek() == Some('>');
                        if append {
                            self.pos += 1;
                        }
                        // `>|` clobber operator.
                        if self.peek() == Some('|') {
                            self.pos += 1;
                            RedirectKind::Write
                        } else if !append && self.peek() == Some('&') {
                            // `>&fd`: duplicate a file descriptor.
                            self.pos += 1;
                            RedirectKind::Dup
                        } else if append {
                            RedirectKind::WriteAppend
                        } else {
                            RedirectKind::Write
                        }
                    }
                    '<' => {
                        let read = self.peek() == Some('<');
                        if read {
                            self.pos += 1;
                            // `<<<` herestring.
                            if self.peek() == Some('<') {
                                self.pos += 1;
                                RedirectKind::HereString
                            } else {
                                RedirectKind::Read
                            }
                        } else if self.peek() == Some('&') {
                            // `<&fd` duplicate.
                            self.pos += 1;
                            RedirectKind::Dup
                        } else {
                            RedirectKind::Read
                        }
                    }
                    _ => RedirectKind::Read,
                };
                pending_redirect = Some(kind);
                continue;
            }

            // Otherwise: a word.
            let (word, quoted_glob) = self.read_word(depth);
            if word.is_empty() && !quoted_glob {
                // Defensive: avoid infinite loop on an unrecognized character.
                self.pos += 1;
                continue;
            }
            let w = Word {
                text: word,
                has_quoted_glob: quoted_glob,
            };

            if let Some(kind) = pending_redirect.take() {
                match kind {
                    RedirectKind::Write | RedirectKind::WriteAppend => {
                        current.write_targets.push(w.text.clone());
                        // The target word is not an argument.
                        continue;
                    }
                    RedirectKind::Read => {
                        current.read_targets.push(w.text.clone());
                        continue;
                    }
                    RedirectKind::HereString => {
                        // Here-string payload is data, not a path; keep it as an
                        // opaque argument so `sh <<< "rm -rf /"` is visible.
                        current.opaque.push(w.text.clone());
                        continue;
                    }
                    RedirectKind::Dup => {
                        // `2>&1` / `<&0`: the target is a file descriptor, not
                        // a word or a file path.
                        continue;
                    }
                }
            }

            // Nested `sh -c '...'` / `bash -c "..."` / `eval '...'`: keep the
            // payload for the engine, but also record the word as an argument.
            if self.next_word_is_command_payload(&current) {
                current.opaque.push(w.text.clone());
            }

            current.words.push(w);
        }

        if !redir_starts.is_empty() {
            let alt = self.line_without_redirs(line_start, &redir_starts);
            if !alt.is_empty() {
                current.redirect_alts.push(alt);
            }
            redir_starts.clear();
        }
        self.flush(&mut current, &mut pending_redirect, piped);
    }

    /// Reconstruct the current command line with the redirection tokens
    /// removed (hardline detection of direct redirects to protected paths).
    fn line_without_redirs(&self, start: usize, redir_starts: &[usize]) -> String {
        let mut out = String::new();
        let mut i = start;
        while i < self.pos && i < self.chars.len() {
            if redir_starts.contains(&i) {
                // Skip the operator and its target word.
                i += 1;
                while i < self.chars.len() && (self.chars[i] == ' ' || self.chars[i] == '\t') {
                    i += 1;
                }
                if i < self.chars.len() && matches!(self.chars[i], '>' | '<' | '&') {
                    i += 1;
                }
                while i < self.chars.len()
                    && !matches!(
                        self.chars[i],
                        ' ' | '\t' | '\n' | ';' | '|' | '&' | '>' | '<' | ')'
                    )
                {
                    i += 1;
                }
                continue;
            }
            out.push(self.chars[i]);
            i += 1;
        }
        out.trim().to_string()
    }

    /// True when `pos` points at an fd-number prefix of a redirection, e.g.
    /// `2>` or `1>>`.
    fn is_fd_redirect(&self) -> bool {
        let mut i = self.pos;
        while let Some(c) = self.chars.get(i).copied() {
            if c.is_ascii_digit() {
                i += 1;
            } else {
                break;
            }
        }
        matches!(self.chars.get(i).copied(), Some('>') | Some('<'))
    }

    /// True when the *next* word for `current` is the string operand of a
    /// command payload (`sh -c`, `bash -lc`, `eval`, `exec ...`).
    fn next_word_is_command_payload(&self, current: &SimpleCommand) -> bool {
        let prog = current.program();
        if prog == "eval" {
            return true;
        }
        let shell = is_shell_program(prog);
        if !shell {
            return false;
        }
        // `sh -c <payload>` / `bash -lc <payload>`: the word right after the
        // flag that contains `c` (and not `-i` only) is a script.
        let args: Vec<&str> = current.args().iter().map(|w| w.text.as_str()).collect();
        let mut i = 0;
        while i < args.len() {
            let a = args[i];
            if a == "-c"
                || a == "-lc"
                || a == "-ic"
                || a == "-cl"
                || (a.starts_with('-') && !a.starts_with("--") && a.contains('c') && a.len() <= 4)
            {
                // The payload is the next argument.
                return i + 1 == args.len();
            }
            if a == "--" {
                return false;
            }
            i += 1;
        }
        false
    }

    fn flush(
        &mut self,
        current: &mut SimpleCommand,
        pending_redirect: &mut Option<RedirectKind>,
        piped: bool,
    ) {
        *pending_redirect = None;
        if current.words.is_empty() && current.write_targets.is_empty() && current.read_targets.is_empty() {
            return;
        }
        if piped {
            current.piped = true;
        }
        let finished = std::mem::take(current);
        self.out.commands.push(finished);
    }

    /// Read a shell word starting at `pos`. Returns the unquoted text and
    /// whether a quoted segment contained a glob metacharacter.
    fn read_word(&mut self, depth: usize) -> (String, bool) {
        let mut text = String::new();
        let mut quoted_glob = false;
        let mut quote: Option<char> = None;

        loop {
            let Some(c) = self.peek() else {
                if quote.is_some() {
                    self.out.malformed = true;
                }
                break;
            };

            if let Some(q) = quote {
                if c == q {
                    quote = None;
                    self.pos += 1;
                    continue;
                }
                if q == '"' && c == '\\' {
                    if let Some(esc) = self.peek_at(1) {
                        if matches!(esc, '"' | '\\' | '$' | '`') {
                            self.pos += 2;
                            if matches!(esc, '*' | '?' | '[' | ']') {
                                quoted_glob = true;
                            }
                            text.push(esc);
                            continue;
                        }
                        // Backslash before a non-special char stays literal in
                        // double quotes.
                        self.pos += 1;
                        text.push('\\');
                        continue;
                    }
                }
                if q == '"' && c == '$' && self.peek_at(1) == Some('(') {
                    // Command substitution inside double quotes.
                    self.out.has_substitution = true;
                    self.pos += 2;
                    self.parse_sequence(depth + 1, true, true);
                    if self.peek() == Some(')') {
                        self.pos += 1;
                    }
                    // Preserve the substitution text as a marker so the engine
                    // sees it did happen.
                    text.push_str("$(");
                    text.push(')');
                    continue;
                }
                if c == '\n' && q != '"' {
                    // Newline inside single quotes is fine and part of the word.
                }
                if looks_like_glob_char(c) {
                    quoted_glob = true;
                }
                self.pos += 1;
                text.push(c);
                continue;
            }

            // Unquoted context.
            match c {
                '\'' | '"' => {
                    quote = Some(c);
                    self.pos += 1;
                    // An empty quoted segment still creates a word.
                }
                '\\' => {
                    self.pos += 1;
                    if let Some(esc) = self.bump() {
                        // `\*` is a literal glob character.
                        if looks_like_glob_char(esc) {
                            quoted_glob = true;
                        }
                        text.push(esc);
                    } else {
                        self.out.malformed = true;
                    }
                }
                '$' if self.peek_at(1) == Some('(') => {
                    self.out.has_substitution = true;
                    self.pos += 2;
                    self.parse_sequence(depth + 1, true, true);
                    if self.peek() == Some(')') {
                        self.pos += 1;
                    }
                    text.push_str("$()");
                }
                '`' => {
                    self.out.has_substitution = true;
                    self.pos += 1;
                    let inner = self.read_backtick();
                    let mut sub = parse(&inner);
                    for mut cmd in sub.commands.drain(..) {
                        cmd.substituted = true;
                        self.out.commands.push(cmd);
                    }
                    if let Some(sep) = sub.separators.first() {
                        let _ = sep;
                    }
                    text.push('`');
                    text.push('`');
                }
                ' ' | '\t' | '\r' | '\n' | ';' | '|' | '&' | '<' | '>' | '(' | ')' => break,
                _ => {
                    self.pos += 1;
                    text.push(c);
                }
            }
        }

        if quote.is_some() {
            self.out.malformed = true;
        }
        (text, quoted_glob)
    }

    /// Read until the next unescaped closing backtick (or EOF).
    fn read_backtick(&mut self) -> String {
        let mut inner = String::new();
        loop {
            let Some(c) = self.bump() else {
                self.out.malformed = true;
                break;
            };
            if c == '`' {
                break;
            }
            if c == '\\' {
                match self.peek() {
                    Some('`') | Some('$') | Some('\\') => {
                        if let Some(e) = self.bump() {
                            inner.push(e);
                        }
                    }
                    _ => inner.push('\\'),
                }
                continue;
            }
            inner.push(c);
        }
        inner
    }

    /// Consume the body lines of a heredoc (starting right after the `\n`
    /// that terminated the command line) up to a line equal to `delimiter`.
    fn read_heredoc_body_lines(&mut self, delimiter: &str) -> String {
        let mut body = String::new();
        loop {
            let line_start = self.pos;
            let mut line = String::new();
            while let Some(c) = self.peek() {
                if c == '\n' {
                    break;
                }
                self.pos += 1;
                line.push(c);
            }
            let at_eof = self.pos >= self.chars.len();
            if self.peek() == Some('\n') {
                self.pos += 1;
            }
            if line.trim_start_matches('\t') == delimiter {
                break;
            }
            if at_eof && line.is_empty() {
                self.out.malformed = true;
                break;
            }
            body.push_str(&line);
            body.push('\n');
            if body.len() > 65_536 {
                self.out.malformed = true;
                break;
            }
            let _ = line_start;
            if at_eof {
                break;
            }
        }
        body
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RedirectKind {
    Write,
    WriteAppend,
    Read,
    HereString,
    /// `>&fd` / `<&fd` file-descriptor duplication.
    Dup,
}

fn looks_like_glob_char(c: char) -> bool {
    matches!(c, '*' | '?' | '[' | ']')
}

/// Shell interpreters that accept `-c <script>`.
pub fn is_shell_program(program: &str) -> bool {
    let base = program.rsplit('/').next().unwrap_or(program);
    matches!(
        base,
        "sh" | "bash"
            | "zsh"
            | "dash"
            | "ksh"
            | "fish"
            | "csh"
            | "tcsh"
            | "ash"
            | "busybox-sh"
            | "busybox"
            | "python"
            | "python3"
            | "perl"
            | "ruby"
            | "node"
            | "osascript"
    )
}

/// True when the program name is a shell that can execute a script payload
/// via `-c`.
pub fn is_posix_shell(program: &str) -> bool {
    let base = program.rsplit('/').next().unwrap_or(program);
    matches!(
        base,
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" | "csh" | "tcsh" | "ash"
    )
}

/// Strip leading `VAR=value` assignments and wrappers (`env`, `command`,
/// `nohup`, `nice`, `time`, `sudo`, `xargs`) from a word list, returning the
/// index of the effective program word.
pub fn effective_program_index(words: &[Word]) -> usize {
    let mut i = 0;
    while i < words.len() {
        let t = words[i].text.as_str();
        if t.contains('=') && !t.starts_with('=') && is_assignment(&words[i].text) {
            i += 1;
            continue;
        }
        if matches!(t, "command" | "builtin" | "exec" | "nohup" | "time" | "\\time") {
            i += 1;
            // Skip `-p` style flags on `command`.
            while i < words.len() && words[i].text.starts_with('-') {
                i += 1;
            }
            continue;
        }
        if t == "env" {
            i += 1;
            // Skip `env` flags (consuming the operand of `-u`/`--unset`/
            // `--chdir`/`-C`) and `VAR=value` operands; the effective program
            // is the first non-flag, non-assignment word.
            while i < words.len() {
                let w = words[i].text.as_str();
                if w.starts_with('-') {
                    let consumes_next =
                        matches!(w, "-u" | "--unset" | "-C" | "--chdir" | "-S" | "--split-string");
                    i += 1;
                    if consumes_next && i < words.len() {
                        i += 1;
                    }
                    continue;
                }
                if is_assignment(w) {
                    i += 1;
                    continue;
                }
                break;
            }
            continue;
        }
        break;
    }
    i
}

pub fn is_assignment(word: &str) -> bool {
    let Some(eq) = word.find('=') else {
        return false;
    };
    let name = &word[..eq];
    !name.is_empty()
        && name
            .chars()
            .next()
            .map(|c| c.is_ascii_alphabetic() || c == '_')
            .unwrap_or(false)
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}
