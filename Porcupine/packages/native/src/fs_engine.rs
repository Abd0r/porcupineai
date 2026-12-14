use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use napi::bindgen_prelude::*;
use napi_derive::napi;
use regex::RegexBuilder;
use similar::{ChangeTag, TextDiff};
use std::fs;
use std::path::Path;

#[napi(object)]
#[derive(Debug, Clone)]
pub struct GrepNativeResult {
    pub lines: Vec<String>,
    pub match_count: u32,
    pub match_limit_reached: bool,
    pub lines_truncated: bool,
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct DiffNativeResult {
    pub diff: String,
    pub first_changed_line: Option<u32>,
}

fn to_posix(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn build_glob_matcher(pattern: &str) -> std::result::Result<(GlobMatcher, bool), String> {
    let has_slash = pattern.contains('/') || pattern.contains('\\');
    let normalized = pattern.replace('\\', "/");
    let full_pattern = if has_slash {
        normalized
    } else {
        format!("**/{normalized}")
    };
    let glob = GlobBuilder::new(&full_pattern)
        .literal_separator(false)
        .build()
        .map_err(|e| format!("Invalid glob pattern '{pattern}': {e}"))?;
    Ok((glob.compile_matcher(), has_slash))
}

/// Fast in-process `.gitignore`-respecting file search matching a glob pattern.
#[napi]
pub fn find_files(root: String, pattern: String, limit: u32) -> Result<Vec<String>> {
    let root_path = Path::new(&root);
    if !root_path.exists() {
        return Err(Error::from_reason(format!("Path not found: {root}")));
    }

    let (matcher, _has_slash) =
        build_glob_matcher(&pattern).map_err(Error::from_reason)?;
    let max_results = limit.max(1) as usize;

    let walker = WalkBuilder::new(root_path)
        .hidden(false)
        .require_git(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            name != ".git" && name != "node_modules"
        })
        .build();

    let mut results = Vec::with_capacity(max_results.min(256));
    for entry in walker.flatten() {
        let path = entry.path();
        if path == root_path {
            continue;
        }
        let Ok(rel) = path.strip_prefix(root_path) else {
            continue;
        };
        let rel_posix = to_posix(rel);
        let is_match = matcher.is_match(&rel_posix)
            || path
                .file_name()
                .map(|n| matcher.is_match(n))
                .unwrap_or(false);
        if is_match {
            let formatted = if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                format!("{rel_posix}/")
            } else {
                rel_posix
            };
            results.push(formatted);
            if results.len() >= max_results {
                break;
            }
        }
    }

    results.sort();
    Ok(results)
}

fn truncate_grep_line(line: &str, max_len: usize) -> (String, bool) {
    if line.len() <= max_len {
        return (line.to_string(), false);
    }
    let mut end = max_len.min(line.len());
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    (format!("{}... [truncated]", &line[..end]), true)
}

struct SearchConfig<'a> {
    regex: &'a regex::Regex,
    context: usize,
    max_matches: usize,
    max_line_len: usize,
}

struct SearchAccumulator {
    match_count: usize,
    lines_truncated: bool,
    out_lines: Vec<String>,
}

fn search_single_file(
    file_path: &Path,
    display_path: &str,
    cfg: &SearchConfig<'_>,
    acc: &mut SearchAccumulator,
) -> bool {
    let Ok(bytes) = fs::read(file_path) else {
        return false;
    };
    // Skip binary files (null byte in first 8KB)
    let check_len = bytes.len().min(8192);
    if memchr::memchr(0, &bytes[..check_len]).is_some() {
        return false;
    }
    let Ok(content) = std::str::from_utf8(&bytes) else {
        return false;
    };

    // Fast pre-check before splitting lines
    if !cfg.regex.is_match(content) {
        return false;
    }

    let lines: Vec<&str> = content.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    let mut matching_indices: Vec<usize> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if cfg.regex.is_match(line) {
            matching_indices.push(idx);
            acc.match_count += 1;
            if acc.match_count >= cfg.max_matches {
                break;
            }
        }
    }

    if matching_indices.is_empty() {
        return false;
    }

    if cfg.context == 0 {
        for idx in matching_indices {
            let (text, was_trunc) = truncate_grep_line(lines[idx], cfg.max_line_len);
            if was_trunc {
                acc.lines_truncated = true;
            }
            acc.out_lines.push(format!("{display_path}:{}: {text}", idx + 1));
        }
    } else {
        let mut emitted = vec![false; lines.len()];
        let is_match_line = {
            let mut m = vec![false; lines.len()];
            for &idx in &matching_indices {
                m[idx] = true;
            }
            m
        };
        for &idx in &matching_indices {
            let start = idx.saturating_sub(cfg.context);
            let end = (idx + cfg.context + 1).min(lines.len());
            for (line_idx, line_ref) in lines.iter().enumerate().take(end).skip(start) {
                if emitted[line_idx] {
                    continue;
                }
                emitted[line_idx] = true;
                let (text, was_trunc) = truncate_grep_line(line_ref, cfg.max_line_len);
                if was_trunc {
                    acc.lines_truncated = true;
                }
                let sep = if is_match_line[line_idx] { ":" } else { "-" };
                acc.out_lines.push(format!("{display_path}{sep}{}{sep} {text}", line_idx + 1));
            }
        }
    }

    acc.match_count >= cfg.max_matches
}

/// Fast in-process `.gitignore`-respecting content search with optional glob & context lines.
#[napi]
#[allow(clippy::too_many_arguments)]
pub fn grep_files(
    root: String,
    pattern: String,
    glob: Option<String>,
    ignore_case: bool,
    literal: bool,
    context: u32,
    limit: u32,
    max_line_length: u32,
) -> Result<GrepNativeResult> {
    let root_path = Path::new(&root);
    let meta = fs::metadata(root_path)
        .map_err(|_| Error::from_reason(format!("Path not found: {root}")))?;

    let regex_pattern = if literal {
        regex::escape(&pattern)
    } else {
        pattern.clone()
    };
    let regex = RegexBuilder::new(&regex_pattern)
        .case_insensitive(ignore_case)
        .build()
        .map_err(|e| Error::from_reason(format!("Invalid regex pattern: {e}")))?;

    let glob_matcher = match glob {
        Some(ref g) if !g.is_empty() => Some(build_glob_matcher(g).map_err(Error::from_reason)?.0),
        _ => None,
    };

    let max_matches = limit.max(1) as usize;
    let cfg = SearchConfig {
        regex: &regex,
        context: context as usize,
        max_matches,
        max_line_len: max_line_length.max(1) as usize,
    };
    let mut acc = SearchAccumulator {
        match_count: 0,
        lines_truncated: false,
        out_lines: Vec::new(),
    };

    if meta.is_file() {
        let display = root_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| root.clone());
        search_single_file(root_path, &display, &cfg, &mut acc);
    } else {
        let walker = WalkBuilder::new(root_path)
            .hidden(false)
            .require_git(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .filter_entry(|entry| {
                let name = entry.file_name().to_string_lossy();
                name != ".git" && name != "node_modules"
            })
            .build();

        for entry in walker.flatten() {
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let file_path = entry.path();
            let Ok(rel) = file_path.strip_prefix(root_path) else {
                continue;
            };
            let rel_posix = to_posix(rel);
            if let Some(ref gm) = glob_matcher {
                let matched = gm.is_match(&rel_posix)
                    || file_path
                        .file_name()
                        .map(|n| gm.is_match(n))
                        .unwrap_or(false);
                if !matched {
                    continue;
                }
            }
            if search_single_file(file_path, &rel_posix, &cfg, &mut acc) {
                break;
            }
        }
    }

    Ok(GrepNativeResult {
        lines: acc.out_lines,
        match_count: acc.match_count as u32,
        match_limit_reached: acc.match_count >= max_matches,
        lines_truncated: acc.lines_truncated,
    })
}

/// Fast line-level diff formatted identically to `generateDiffString` in `edit-diff.ts`.
#[napi]
pub fn generate_diff_string(
    old_content: String,
    new_content: String,
    context_lines: Option<u32>,
) -> DiffNativeResult {
    let ctx = context_lines.unwrap_or(4) as usize;
    let old_line_count = old_content.split('\n').count();
    let new_line_count = new_content.split('\n').count();
    let max_line_num = old_line_count.max(new_line_count).max(1);
    let line_num_width = max_line_num.to_string().len();

    let diff = TextDiff::from_lines(&old_content, &new_content);

    // Group consecutive changes into (tag, lines) blocks
    struct Part {
        tag: ChangeTag,
        lines: Vec<String>,
    }

    let mut parts: Vec<Part> = Vec::new();
    for change in diff.iter_all_changes() {
        let tag = change.tag();
        let line = change
            .value()
            .strip_suffix('\n')
            .unwrap_or(change.value())
            .to_string();
        if let Some(last) = parts.last_mut() {
            if last.tag == tag {
                last.lines.push(line);
                continue;
            }
        }
        parts.push(Part {
            tag,
            lines: vec![line],
        });
    }

    let mut output: Vec<String> = Vec::new();
    let mut old_line_num: usize = 1;
    let mut new_line_num: usize = 1;
    let mut last_was_change = false;
    let mut first_changed_line: Option<u32> = None;

    for i in 0..parts.len() {
        let part = &parts[i];
        match part.tag {
            ChangeTag::Insert | ChangeTag::Delete => {
                if first_changed_line.is_none() {
                    first_changed_line = Some(new_line_num as u32);
                }
                for line in &part.lines {
                    if part.tag == ChangeTag::Insert {
                        output.push(format!("+{new_line_num:>line_num_width$} {line}"));
                        new_line_num += 1;
                    } else {
                        output.push(format!("-{old_line_num:>line_num_width$} {line}"));
                        old_line_num += 1;
                    }
                }
                last_was_change = true;
            }
            ChangeTag::Equal => {
                let next_is_change = i + 1 < parts.len() && parts[i + 1].tag != ChangeTag::Equal;
                let has_leading = last_was_change;
                let has_trailing = next_is_change;
                let raw = &part.lines;

                if has_leading && has_trailing {
                    if raw.len() <= ctx * 2 {
                        for line in raw {
                            output.push(format!(" {old_line_num:>line_num_width$} {line}"));
                            old_line_num += 1;
                            new_line_num += 1;
                        }
                    } else {
                        let leading = &raw[..ctx];
                        let trailing = &raw[raw.len() - ctx..];
                        let skipped = raw.len() - leading.len() - trailing.len();
                        for line in leading {
                            output.push(format!(" {old_line_num:>line_num_width$} {line}"));
                            old_line_num += 1;
                            new_line_num += 1;
                        }
                        output.push(format!(" {:>line_num_width$} ...", ""));
                        old_line_num += skipped;
                        new_line_num += skipped;
                        for line in trailing {
                            output.push(format!(" {old_line_num:>line_num_width$} {line}"));
                            old_line_num += 1;
                            new_line_num += 1;
                        }
                    }
                } else if has_leading {
                    let shown = raw.len().min(ctx);
                    let skipped = raw.len() - shown;
                    for line in &raw[..shown] {
                        output.push(format!(" {old_line_num:>line_num_width$} {line}"));
                        old_line_num += 1;
                        new_line_num += 1;
                    }
                    if skipped > 0 {
                        output.push(format!(" {:>line_num_width$} ...", ""));
                        old_line_num += skipped;
                        new_line_num += skipped;
                    }
                } else if has_trailing {
                    let skipped = raw.len().saturating_sub(ctx);
                    if skipped > 0 {
                        output.push(format!(" {:>line_num_width$} ...", ""));
                        old_line_num += skipped;
                        new_line_num += skipped;
                    }
                    for line in &raw[skipped..] {
                        output.push(format!(" {old_line_num:>line_num_width$} {line}"));
                        old_line_num += 1;
                        new_line_num += 1;
                    }
                } else {
                    old_line_num += raw.len();
                    new_line_num += raw.len();
                }
                last_was_change = false;
            }
        }
    }

    DiffNativeResult {
        diff: output.join("\n"),
        first_changed_line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_formats_added_removed_and_context() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n".to_string();
        let new = "a\nb\nc\nd\nE\nf\ng\nh\ni\nj\n".to_string();
        let res = generate_diff_string(old, new, Some(2));
        assert_eq!(res.first_changed_line, Some(5));
        assert!(res.diff.contains("- 5 e"));
        assert!(res.diff.contains("+ 5 E"));
    }
}
