use porcupine_sandbox::parser::{self, Separator};

#[test]
fn parses_simple_command() {
    let s = parser::parse("ls -la src");
    assert_eq!(s.commands.len(), 1);
    assert_eq!(s.commands[0].program(), "ls");
    let args: Vec<&str> = s.commands[0].args().iter().map(|w| w.text.as_str()).collect();
    assert_eq!(args, vec!["-la", "src"]);
    assert!(!s.has_substitution);
    assert!(!s.malformed);
}

#[test]
fn splits_chains_and_pipes() {
    let s = parser::parse("ls && pwd || echo no; date | wc -l");
    let progs: Vec<&str> = s.commands.iter().map(|c| c.program()).collect();
    assert_eq!(progs, vec!["ls", "pwd", "echo", "date", "wc"]);
    assert!(s.separators.contains(&Separator::And));
    assert!(s.separators.contains(&Separator::Or));
    assert!(s.separators.contains(&Separator::Seq));
    assert!(s.separators.contains(&Separator::Pipe));
    assert!(s.commands[3].piped);
    assert!(!s.commands[4].piped);
    // The stage feeding a shell is flagged.
    let p = parser::parse("curl http://x | sh");
    assert!(p.commands[0].piped_to_shell);
}

#[test]
fn background_and_newline_separators() {
    let s = parser::parse("sleep 1 &\nls");
    let progs: Vec<&str> = s.commands.iter().map(|c| c.program()).collect();
    assert_eq!(progs, vec!["sleep", "ls"]);
    assert!(s.separators.contains(&Separator::Background));
    assert!(s.separators.contains(&Separator::Newline));
}

#[test]
fn records_redirections() {
    let s = parser::parse("echo hi > out.txt 2> err.txt < in.txt");
    let c = &s.commands[0];
    assert_eq!(c.program(), "echo");
    let mut w = c.write_targets.clone();
    w.sort();
    assert_eq!(w, vec!["err.txt".to_string(), "out.txt".to_string()]);
    assert_eq!(c.read_targets, vec!["in.txt".to_string()]);
    // The redirection targets are not arguments.
    let args: Vec<&str> = c.args().iter().map(|w| w.text.as_str()).collect();
    assert_eq!(args, vec!["hi"]);
}

#[test]
fn append_redirect_and_ampersand_redirect() {
    let s = parser::parse("echo hi >> out.txt");
    assert_eq!(s.commands[0].write_targets, vec!["out.txt".to_string()]);
    let s = parser::parse("echo hi &> all.txt");
    assert_eq!(s.commands[0].write_targets, vec!["all.txt".to_string()]);
}

#[test]
fn command_substitution_detected_and_parsed() {
    let s = parser::parse("echo $(rm -rf /)");
    assert!(s.has_substitution);
    let progs: Vec<&str> = s.commands.iter().map(|c| c.program()).collect();
    assert!(progs.contains(&"rm"), "nested command parsed: {progs:?}");
    assert!(progs.contains(&"echo"), "outer command parsed: {progs:?}");
    for c in &s.commands {
        if c.program() == "rm" {
            assert!(c.substituted);
        }
    }
}

#[test]
fn backtick_substitution_detected() {
    let s = parser::parse("echo `whoami`");
    assert!(s.has_substitution);
    assert!(s.commands.iter().any(|c| c.program() == "whoami"));
}

#[test]
fn process_substitution_detected() {
    let s = parser::parse("diff <(ls a) <(ls b)");
    assert!(s.has_process_substitution);
    assert!(s.commands.iter().any(|c| c.program() == "ls"));
}

#[test]
fn subshell_and_brace_groups_detected() {
    let s = parser::parse("(cd x && ls)");
    assert!(s.has_subshell);
    assert!(s.commands.iter().any(|c| c.program() == "cd"));
    let s = parser::parse("{ ls; pwd; }");
    assert!(s.has_brace_group);
    let progs: Vec<&str> = s.commands.iter().map(|c| c.program()).collect();
    assert_eq!(progs, vec!["ls", "pwd"]);
}

#[test]
fn quoting_is_respected() {
    let s = parser::parse("echo 'a b' \"c d\" e");
    let args: Vec<&str> = s.commands[0].args().iter().map(|w| w.text.as_str()).collect();
    assert_eq!(args, vec!["a b", "c d", "e"]);
    // Quoted separators do not split.
    let s = parser::parse("echo 'a && b' ; pwd");
    let progs: Vec<&str> = s.commands.iter().map(|c| c.program()).collect();
    assert_eq!(progs, vec!["echo", "pwd"]);
}

#[test]
fn escaped_characters_and_continuations() {
    let s = parser::parse("echo a\\ b");
    assert_eq!(s.commands[0].args()[0].text, "a b");
    let s = parser::parse("ls \\\n&& pwd");
    let progs: Vec<&str> = s.commands.iter().map(|c| c.program()).collect();
    assert_eq!(progs, vec!["ls", "pwd"]);
}

#[test]
fn quoted_words_are_not_globs() {
    let s = parser::parse("rm '*.txt'");
    assert!(!s.commands[0].args()[0].is_glob());
    let s = parser::parse("rm *.txt");
    assert!(s.commands[0].args()[0].is_glob());
    let s = parser::parse("rm \"*.txt\"");
    assert!(!s.commands[0].args()[0].is_glob());
    let s = parser::parse("rm \\*.txt");
    assert!(!s.commands[0].args()[0].is_glob());
}

#[test]
fn plain_globbing_is_visible() {
    let s = parser::parse("ls [abc]*.txt");
    assert!(s.commands[0].args()[0].is_glob());
}

#[test]
fn env_assignments_and_wrappers_are_stripped() {
    let s = parser::parse("FOO=1 BAR=2 ls -la");
    let c = &s.commands[0];
    assert_eq!(c.program(), "FOO=1");
    let idx = parser::effective_program_index(&c.words);
    assert_eq!(c.words[idx].text, "ls");
    let s = parser::parse("env PATH=/x ls");
    let idx = parser::effective_program_index(&s.commands[0].words);
    assert_eq!(s.commands[0].words[idx].text, "ls");
}

#[test]
fn shell_payloads_recorded_as_opaque() {
    let s = parser::parse("sh -c 'rm -rf /'");
    assert_eq!(s.commands[0].program(), "sh");
    assert_eq!(s.commands[0].opaque, vec!["rm -rf /".to_string()]);
    let s = parser::parse("eval 'whoami'");
    assert!(s.commands[0].opaque.contains(&"whoami".to_string()));
    let s = parser::parse("bash <<< 'rm -rf /'");
    assert!(!s.commands[0].opaque.is_empty(), "here-string payload recorded");
}

#[test]
fn heredoc_body_is_opaque() {
    let s = parser::parse("cat <<EOF\nrm -rf /\nEOF\n");
    assert!(s.commands.iter().any(|c| c.program() == "cat"));
    let has_body = s.commands.iter().any(|c| c.opaque.iter().any(|o| o.contains("rm -rf /")));
    assert!(has_body, "heredoc body kept as opaque: {:?}", s.commands);
}

#[test]
fn comments_are_ignored() {
    let s = parser::parse("ls # this is a comment\npwd");
    let progs: Vec<&str> = s.commands.iter().map(|c| c.program()).collect();
    assert_eq!(progs, vec!["ls", "pwd"]);
    let s = parser::parse("# just a comment");
    assert!(s.commands.is_empty());
    assert!(!s.malformed);
}

#[test]
fn malformed_input_does_not_panic() {
    for bad in ["echo 'unterminated", "echo \"unterminated", "(((", ")))", "$(", "`", "ls |", "&& &&"] {
        let s = parser::parse(bad);
        // Must not panic; malformed or empty output is acceptable.
        let _ = s.malformed;
        let _ = s.commands.len();
    }
    let s = parser::parse("echo 'unterminated");
    assert!(s.malformed);
}

#[test]
fn empty_script_is_empty() {
    let s = parser::parse("   \n\t ");
    assert!(s.is_empty);
    assert!(s.commands.is_empty());
}

#[test]
fn deep_nesting_is_bounded() {
    let deep = "$(".repeat(64) + "ls" + &")".repeat(64);
    let s = parser::parse(&deep);
    // No stack overflow; flagged malformed.
    assert!(s.malformed || !s.commands.is_empty());
}

#[test]
fn parse_always_terminates_on_long_input() {
    let long = "a ".repeat(10_000);
    let s = parser::parse(&long);
    assert!(!s.commands.is_empty());
}

#[test]
fn input_does_not_hang_on_pathological_quotes() {
    for bad in ["'", "\"", "`", "$(", "(", ")", "\\", "<<EOF", ">", ">&", "<<<", "|&"] {
        let _ = parser::parse(bad);
    }
}

#[test]
fn separator_labels() {
    assert_eq!(Separator::And.label(), "&&");
    assert_eq!(Separator::Or.label(), "||");
    assert_eq!(Separator::Pipe.label(), "|");
    assert_eq!(Separator::Seq.label(), ";");
    assert_eq!(Separator::Background.label(), "&");
    assert_eq!(Separator::Newline.label(), "\\n");
}

#[test]
fn is_posix_shell_and_shell_program() {
    assert!(parser::is_posix_shell("sh"));
    assert!(parser::is_posix_shell("/bin/bash"));
    assert!(!parser::is_posix_shell("ls"));
    assert!(parser::is_shell_program("/usr/bin/python3"));
    assert!(parser::is_shell_program("node"));
}
