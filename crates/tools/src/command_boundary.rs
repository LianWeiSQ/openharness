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

#[derive(Default)]
struct SimpleCommand {
    words: Vec<String>,
    redirects: Vec<String>,
}

enum Destination {
    Redirect,
    HereDoc(bool),
}

#[derive(Default)]
struct Lexer {
    commands: Vec<SimpleCommand>,
    current: SimpleCommand,
    word: Option<String>,
    destination: Option<Destination>,
    heredocs: Vec<(String, bool)>,
}

impl Lexer {
    fn finish_word(&mut self) {
        let Some(word) = self.word.take() else { return };
        match self.destination.take() {
            None => self.current.words.push(word),
            Some(Destination::Redirect) => self.current.redirects.push(word),
            Some(Destination::HereDoc(strip_tabs)) => self.heredocs.push((word, strip_tabs)),
        }
    }

    fn separator(&mut self) {
        self.finish_word();
        self.destination = None;
        if !self.current.words.is_empty() || !self.current.redirects.is_empty() {
            self.commands.push(std::mem::take(&mut self.current));
        }
    }

    // Here-documents follow the entire command line, including any trailing
    // redirects or pipelines. Multiple bodies arrive in lexical order.
    fn tokenize(command: &str) -> Vec<SimpleCommand> {
        let mut lexer = Self::default();
        let mut chars = command.chars().peekable();
        let mut quote = None;
        while let Some(ch) = chars.next() {
            if ch == '\\' && quote != Some('\'') && cfg!(unix) {
                if let Some(next) = chars.next()
                    && next != '\n'
                {
                    let word = lexer.word.get_or_insert_default();
                    if quote == Some('"') && !matches!(next, '"' | '\\' | '$' | '`') {
                        word.push('\\');
                    }
                    word.push(next);
                }
            } else if quote == Some(ch) {
                quote = None;
            } else if quote.is_some() {
                lexer.word.get_or_insert_default().push(ch);
            } else if matches!(ch, '\'' | '"') {
                quote = Some(ch);
                lexer.word.get_or_insert_default();
            } else if ch == '#' && lexer.word.is_none() {
                while chars.next_if(|c| *c != '\n').is_some() {}
            } else if ch == '\n' {
                lexer.separator();
                for (delimiter, strip_tabs) in lexer.heredocs.drain(..) {
                    while chars.peek().is_some() {
                        let line: String = chars.by_ref().take_while(|c| *c != '\n').collect();
                        let line = if strip_tabs {
                            line.trim_start_matches('\t')
                        } else {
                            &line
                        };
                        if line == delimiter {
                            break;
                        }
                    }
                }
            } else if ch == '$' && chars.clone().take(5).eq("(pwd)".chars()) {
                lexer.word.get_or_insert_default().push_str("$(pwd)");
                for _ in 0..5 {
                    chars.next();
                }
            } else if ";|&()".contains(ch) {
                lexer.separator();
            } else if ch == '<' || ch == '>' {
                if lexer
                    .word
                    .as_ref()
                    .is_some_and(|w| !w.is_empty() && w.bytes().all(|c| c.is_ascii_digit()))
                {
                    lexer.word = None;
                }
                lexer.finish_word();
                lexer.destination = if ch == '<' && chars.next_if_eq(&'<').is_some() {
                    if chars.next_if_eq(&'<').is_some() {
                        None
                    } else {
                        Some(Destination::HereDoc(chars.next_if_eq(&'-').is_some()))
                    }
                } else {
                    chars.next_if_eq(&'>');
                    chars.next_if_eq(&'&');
                    Some(Destination::Redirect)
                };
            } else if ch.is_whitespace() {
                lexer.finish_word();
            } else {
                lexer.word.get_or_insert_default().push(ch);
            }
        }
        lexer.separator();
        lexer.commands
    }
}

fn basename(word: &str) -> String {
    word.rsplit(['/', '\\'])
        .next()
        .unwrap_or(word)
        .to_ascii_lowercase()
}

fn assignment(word: &str) -> Option<&str> {
    let (key, value) = word.split_once('=')?;
    (!key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).then_some(value)
}

impl SimpleCommand {
    // Both policy checks must agree on which word is the executable.
    fn executable(&self) -> usize {
        let mut i = 0;
        while let Some(word) = self.words.get(i) {
            if assignment(word).is_some()
                || matches!(
                    word.as_str(),
                    "!" | "if" | "then" | "else" | "elif" | "while" | "until" | "do" | "{"
                )
            {
                i += 1;
                continue;
            }
            let wrapper = basename(word);
            if !matches!(
                wrapper.as_str(),
                "env" | "command" | "builtin" | "time" | "nohup" | "nice" | "exec"
            ) {
                break;
            }
            i += 1;
            while let Some(flag) = self.words.get(i).filter(|s| s.starts_with('-')) {
                i += 1;
                if flag == "--" {
                    break;
                }
                if matches!(
                    (wrapper.as_str(), flag.as_str()),
                    ("env", "-u" | "--unset" | "-C" | "--chdir")
                        | ("nice", "-n" | "--adjustment")
                        | ("exec", "-a")
                        | ("time", "-f" | "-o")
                ) {
                    i += 1;
                }
            }
        }
        i.min(self.words.len())
    }
}

pub(super) fn blocked(command: &str, allow_delete: bool) -> Option<String> {
    Lexer::tokenize(command).iter().find_map(|cmd| {
        let name = basename(cmd.words.get(cmd.executable())?);
        let blocked = match name.as_str() {
            "rm" | "rmdir" | "unlink" => !allow_delete,
            "del" | "erase" | "deltree" | "remove-item" | "shred" => true,
            _ => false,
        };
        blocked.then_some(name)
    })
}

fn escape() -> ToolExecError {
    denied(BoundaryErrorKind::PathEscape)
}

fn has_protected_delete_component(path: &Path) -> bool {
    path.components().any(|c| match c {
        std::path::Component::Normal(part) => {
            let s = part.to_string_lossy();
            s.eq_ignore_ascii_case(".git") || s.eq_ignore_ascii_case(".openharness")
        }
        _ => false,
    })
}

fn delete_operand(boundary: &WorkspaceBoundary, cwd: &Path, word: &str) -> ToolExecResult<()> {
    // 1. Fail-closed on empty, home/variable/subshell/glob expansions, or any absolute path
    //    (including /tmp/..., /etc/..., /...) and any parent traversal (`..`).
    if word.is_empty() || word.starts_with('~') || word.contains(['$', '`', '*', '?', '[', '{']) {
        return Err(escape());
    }
    let raw_path = Path::new(word);
    if raw_path.is_absolute()
        || raw_path.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return Err(escape());
    }
    if has_protected_delete_component(raw_path) {
        return Err(escape());
    }

    // 2. Resolve strictly inside workspace jail (expands every symlink component including
    //    dangling symlinks & ancestor symlinks, and enforces sensitive-file denylist).
    let target = boundary
        .resolve_file(cwd.join(raw_path))
        .map_err(|e| denied(e.kind))?;
    let root = boundary.canonical_root();

    // 3. Reject workspace root itself, any ancestor of root or cwd (`.`, `./`, etc.),
    //    anything outside canonical root, or any resolved symlink target inside `.git`/`.openharness`.
    let Ok(rel) = target.strip_prefix(root) else {
        return Err(escape());
    };
    if rel.as_os_str().is_empty()
        || root.starts_with(&target)
        || cwd.starts_with(&target)
        || has_protected_delete_component(rel)
    {
        return Err(escape());
    }
    Ok(())
}

fn git_args<'a>(
    mut args: &'a [String],
    cwd: &mut PathBuf,
    boundary: &WorkspaceBoundary,
) -> ToolExecResult<&'a [String]> {
    while let Some((flag, rest)) = args.split_first() {
        if !flag.starts_with('-') {
            break;
        }
        args = rest;
        let value = match flag.as_str() {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix"
            | "--config-env" => {
                let Some((value, rest)) = args.split_first() else {
                    return Err(escape());
                };
                args = rest;
                Some(value.as_str())
            }
            _ => flag
                .strip_prefix("-C")
                .or_else(|| flag.split_once('=').map(|(_, v)| v)),
        };
        if let Some(value) = value {
            let path = operand(boundary, cwd, value)?;
            if flag.starts_with("-C") {
                if !path.starts_with(boundary.canonical_root()) || !path.is_dir() {
                    return Err(escape());
                }
                *cwd = path;
            }
        }
    }
    if args.first().is_some_and(|sub| sub == "push") {
        return Err(ToolExecError {
            message: "git_push_denied: git push is disabled by workspace boundary policy".into(),
            error_kind: Some("git_push_denied"),
            metadata: Default::default(),
        });
    }
    Ok(args)
}

fn check_args(
    name: &str,
    args: &[String],
    cwd: &mut PathBuf,
    boundary: &WorkspaceBoundary,
) -> ToolExecResult<()> {
    let mut local = cwd.clone();
    let args = if name == "git" {
        git_args(args, &mut local, boundary)?
    } else {
        args
    };
    let restore = name == "git"
        && args
            .first()
            .is_some_and(|s| matches!(s.as_str(), "checkout" | "restore"));
    let grep = matches!(name, "grep" | "rg" | "egrep" | "fgrep");
    let interpreter = matches!(name, "python" | "python3" | "node" | "perl" | "ruby");
    let mut needs_pattern = grep;
    let mut flags = true;
    let mut changed = false;
    let mut args = args.iter();
    while let Some(word) = args.next() {
        let word = word.as_str();
        if flags && word == "--" {
            flags = false;
            continue;
        }
        if flags && word.starts_with('-') && word != "-" {
            if grep && matches!(word, "-e" | "--regexp" | "-f" | "--file") {
                needs_pattern = false;
                if let Some(next) = args.next()
                    && matches!(word, "-f" | "--file")
                {
                    operand(boundary, &local, next)?;
                }
            } else if grep && (word.starts_with("-e") || word.starts_with("--regexp=")) {
                needs_pattern = false;
            } else if grep && (word.starts_with("-f") || word.starts_with("--file=")) {
                needs_pattern = false;
                operand(
                    boundary,
                    &local,
                    word.strip_prefix("--file=").unwrap_or(&word[2..]),
                )?;
            } else if interpreter && matches!(word, "-c" | "-e") {
                if let Some(code) = args.next() {
                    if code.contains("/etc/shadow")
                        || code.contains("$HOME")
                        || code.contains("~/.ssh")
                    {
                        return Err(escape());
                    }
                    for literal in code.split(['\'', '"']) {
                        if boundary.is_sensitive_path(&local.join(literal)) {
                            return Err(denied(BoundaryErrorKind::SensitiveFileDenied));
                        }
                    }
                }
                flags = false;
            } else if let Some((_, value)) = word.split_once('=') {
                operand(boundary, &local, value)?;
            }
            continue;
        }
        if needs_pattern {
            needs_pattern = false;
            continue;
        }
        if name == "cd" && matches!(word, "." | "$PWD" | "${PWD}" | "$(pwd)" | "`pwd`") {
            changed = true;
            continue;
        }
        if matches!(name, "rm" | "rmdir" | "unlink") {
            delete_operand(boundary, &local, word)?;
            continue;
        }
        let path = operand(boundary, &local, word)?;
        if restore
            && !flags
            && (Path::new(word).is_absolute() || !path.starts_with(boundary.canonical_root()))
        {
            return Err(escape());
        }
        if name == "cd" {
            if !path.starts_with(boundary.canonical_root()) || !path.is_dir() {
                return Err(escape());
            }
            *cwd = path;
            changed = true;
        }
    }
    if name == "cd" && !changed {
        return Err(escape());
    }
    Ok(())
}

pub(super) fn check(command: &str, cwd: &Path, boundary: &WorkspaceBoundary) -> ToolExecResult<()> {
    let mut cwd = cwd.to_path_buf();
    for cmd in Lexer::tokenize(command) {
        for target in &cmd.redirects {
            operand(boundary, &cwd, target)?;
        }
        let index = cmd.executable();
        for word in &cmd.words[..index] {
            // A wrapper that changes directory invalidates relative operand checks.
            if matches!(word.as_str(), "-C" | "--chdir")
                || word.starts_with("--chdir=")
                || word.starts_with("-C")
            {
                return Err(escape());
            }
            if let Some(value) = assignment(word) {
                operand(boundary, &cwd, value)?;
            } else if word.contains('/') {
                executable_path(word, &cwd, boundary)?;
            }
        }
        if let Some((word, args)) = cmd.words[index..].split_first() {
            executable_path(word, &cwd, boundary)?;
            check_args(&basename(word), args, &mut cwd, boundary)?;
        }
    }
    Ok(())
}

fn executable_path(word: &str, cwd: &Path, boundary: &WorkspaceBoundary) -> ToolExecResult<()> {
    let path = Path::new(word);
    if !(matches!(
        path.parent().and_then(Path::to_str),
        Some("/bin" | "/usr/bin" | "/usr/local/bin" | "/opt/homebrew/bin")
    ) && path.is_file())
    {
        operand(boundary, cwd, word)?;
    }
    Ok(())
}

#[test]
fn unsafe_delete_targets_are_rejected_before_spawn() {
    let boundary = WorkspaceBoundary::new(std::env::current_dir().expect("cwd"));
    for command in [
        "rm -rf .git",
        "rm -rf sub/.GIT/index.lock",
        "rm -rf .openharness",
        "rm -rf .OpenHarness/hooks/guard.sh",
        "rm -rf /tmp/sub",
        "rm -rf /tmp",
        "rm -rf /",
        "rm -rf ~",
        "rm -rf ..",
        "rm -rf ../outside",
        "rm -rf .",
        "unlink .git/index",
        "rm -rf .env",
        "rm ok ; rmdir .git/hooks",
        "rm -- $HOME",
        "rm -rf $TMPDIR/",
        "rm -rf ${TMPDIR}/sub",
        "rm -rf ./sub/../ok",
        "rm -rf ''",
        "rm -rf ./",
        "rm -rf ?",
        "rm -rf [ab]",
        "rm -rf {a,b}",
        "rm -rf *",
    ] {
        assert!(
            check(command, boundary.canonical_root(), &boundary).is_err(),
            "{command}"
        );
    }
}
