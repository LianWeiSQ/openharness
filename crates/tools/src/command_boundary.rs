//! Preflight literal shell operands, including redirect destinations, before spawning.
//! This is defense in depth. An approved interpreter can compute paths at runtime,
//! so callers still need OS isolation for execution of untrusted programs.

use std::path::{Path, PathBuf};

use super::{BoundaryErrorKind, ToolExecError, ToolExecResult, WorkspaceBoundary};

fn denied(kind: BoundaryErrorKind) -> ToolExecError {
    let code = if kind == BoundaryErrorKind::SensitiveFileDenied {
        kind.as_code()
    } else {
        "workspace_boundary_denied"
    };
    ToolExecError {
        message: format!(
            "{code}: bash path is outside the allowed workspace or names a protected file"
        ),
        error_kind: Some(code),
        metadata: Default::default(),
    }
}

fn operand(boundary: &WorkspaceBoundary, cwd: &Path, word: &str) -> ToolExecResult<PathBuf> {
    if word.starts_with('~') || word.contains("$HOME") || word.contains("${HOME}") {
        return Err(denied(BoundaryErrorKind::PathEscape));
    }
    let path = Path::new(word);
    let target = cwd.join(path);
    // A relative escape or workspace symlink never qualifies as a temp path,
    // even when the workspace itself is a child of the system temp directory.
    if path.is_absolute() && !path.starts_with(boundary.canonical_root()) {
        if path == Path::new("/dev/null") {
            return Ok(target);
        }
        for temp in [std::env::temp_dir(), PathBuf::from("/tmp")] {
            if path.starts_with(&temp) {
                return WorkspaceBoundary::with_config(temp, boundary.config().clone())
                    .resolve_file(path)
                    .map_err(|e| denied(e.kind));
            }
        }
    }
    boundary.resolve_file(target).map_err(|e| denied(e.kind))
}

enum Token {
    Word(String),
    Separator,
    Redirect,
}

// Keep quoted/escaped spaces inside filenames and concatenate adjacent pieces
// of a word. Operators end a word even when there is no intervening space.
fn tokenize(command: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut chars = command.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' && quote != Some('\'') && cfg!(unix) {
            if let Some(next) = chars.next()
                && next != '\n'
            {
                word.push(next);
            }
        } else if quote == Some(ch) {
            quote = None;
        } else if quote.is_some() {
            word.push(ch);
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if ch.is_whitespace() || ";|&()<>".contains(ch) {
            if !word.is_empty() {
                tokens.push(Token::Word(std::mem::take(&mut word)));
            }
            match ch {
                ';' | '|' | '&' | '(' | ')' | '\n' => tokens.push(Token::Separator),
                '<' | '>' => tokens.push(Token::Redirect),
                _ => {}
            }
        } else {
            word.push(ch);
        }
    }
    if !word.is_empty() {
        tokens.push(Token::Word(word));
    }
    tokens
}

pub(super) fn check(command: &str, cwd: &Path, boundary: &WorkspaceBoundary) -> ToolExecResult<()> {
    let mut cwd = cwd.to_path_buf();
    let mut executable = true;
    let mut change_dir = false;
    for token in tokenize(command).into_iter().chain([Token::Separator]) {
        let word = match token {
            Token::Separator => {
                if change_dir {
                    return Err(denied(BoundaryErrorKind::PathEscape));
                }
                executable = true;
                continue;
            }
            Token::Redirect => {
                executable = false;
                continue;
            }
            Token::Word(word) => word,
        };
        let assignment = word.split_once('=').filter(|(name, _)| {
            name.starts_with('-') || name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        if executable && assignment.is_none() {
            executable = false;
            if word == "cd" {
                change_dir = true;
                continue;
            }
            // Only exempt the executable position, never a file operand.
            let path = Path::new(&word);
            if matches!(
                path.parent().and_then(Path::to_str),
                Some("/bin" | "/usr/bin" | "/usr/local/bin" | "/opt/homebrew/bin")
            ) && path.is_file()
            {
                continue;
            }
        }
        if change_dir && word == "--" {
            continue;
        }
        let value = assignment.map_or(word.as_str(), |(_, value)| value);
        let resolved = operand(boundary, &cwd, value)?;
        if change_dir {
            if !resolved.starts_with(boundary.canonical_root()) || !resolved.is_dir() {
                return Err(denied(BoundaryErrorKind::PathEscape));
            }
            cwd = resolved;
            change_dir = false;
        }
    }
    Ok(())
}
