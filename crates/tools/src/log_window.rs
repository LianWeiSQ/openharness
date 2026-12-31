//! Stream UTF-8 logs, retaining only lookbehind and a bounded page of results.
use crate::{ToolContext, ToolExecError, ToolExecResult, ToolOutput, io_error, is_binary_file};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
    sync::LazyLock,
};

pub const LOG_WINDOW_TOOL_ID: &str = "log_window";
const DEFAULT_PATTERN: &str =
    r"(?i)\b(ERROR|FATAL|CRITICAL|PANIC|OOMKilled|Xid|Traceback|Exception)\b";
const LIMIT: usize = 256 * 1024;
const PAGE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    And,
    Or,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    file_path: String,
    severity_pattern: Option<String>,
    trace_id: Option<String>,
    query: Option<String>,
    #[serde(default)]
    match_mode: Mode,
    since: Option<String>,
    until: Option<String>,
    before_lines: Option<usize>,
    after_lines: Option<usize>,
    max_windows: Option<usize>,
    offset_line: Option<usize>,
}

// Traditional syslog omits the year. Use the supplied time bound's year.
fn timestamp(line: &str, year: &str) -> Option<String> {
    static ISO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([0-9]{4}-[01][0-9]-[0-3][0-9])[T ]([0-2][0-9]:[0-5][0-9]:[0-5][0-9])")
            .expect("timestamp")
    });
    static SYS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([A-Z][a-z]{2}) +([0-9]{1,2}) ([0-9]{2}:[0-9]{2}:[0-9]{2})")
            .expect("syslog timestamp")
    });
    if let Some(c) = ISO.captures(line) {
        return Some(format!("{}T{}", &c[1], &c[2]));
    }
    let c = SYS.captures(line)?;
    let month = "Jan Feb Mar Apr May Jun Jul Aug Sep Oct Nov Dec"
        .split_whitespace()
        .position(|s| s == &c[1])?
        + 1;
    Some(format!("{year}-{month:02}-{:0>2}T{}", &c[2], &c[3]))
}

#[derive(Default)]
struct Window {
    start: usize,
    end: usize,
    anchors: Vec<usize>,
    body: String,
}
impl Window {
    fn push(&mut self, n: usize, line: &str, anchor: bool) {
        if self.start == 0 {
            self.start = n;
        }
        self.end = n;
        if anchor {
            self.anchors.push(n);
        }
        let marker = if anchor { ">>>" } else { "  |" };
        self.body.push_str(&format!("{n}{marker} {line}\n"));
    }
}

pub(super) fn log_window_tool(input: Value, ctx: &ToolContext) -> ToolExecResult<ToolOutput> {
    let req: Request = serde_json::from_value(input)
        .map_err(|_| ToolExecError::invalid_args("Invalid log_window arguments"))?;
    let before = req.before_lines.unwrap_or(5);
    let after = req.after_lines.unwrap_or(15);
    let max = req.max_windows.unwrap_or(10);
    let offset = req.offset_line.unwrap_or(1);
    if before > 50
        || after > 100
        || !(1..=50).contains(&max)
        || offset == 0
        || Path::new(&req.file_path).is_absolute()
    {
        return Err(ToolExecError::invalid_args(
            "Invalid log_window limits or path",
        ));
    }
    let path = ctx.workspace_boundary().resolve_file(&req.file_path)?;
    if !path.exists() {
        return Err(ToolExecError::with_kind(
            "path_not_found",
            "Expected a UTF-8 log file",
        ));
    }
    if !path.is_file() || is_binary_file(&path)? {
        return Err(ToolExecError::plain("Expected a UTF-8 log file"));
    }
    let bound = |s: &str| {
        timestamp(s, "0000").ok_or_else(|| ToolExecError::invalid_args("Invalid log timestamp"))
    };
    let since = req.since.as_deref().map(bound).transpose()?;
    let until = req.until.as_deref().map(bound).transpose()?;
    if matches!((&since,&until),(Some(s),Some(t)) if s>t) {
        return Err(ToolExecError::invalid_args("Inverted time window"));
    }
    let year = since
        .as_ref()
        .or(until.as_ref())
        .map_or("0000", |s| &s[..4]);
    let query = req.query.map(|q| q.to_lowercase());
    let pattern = req
        .severity_pattern
        .as_deref()
        .or_else(|| (query.is_none() && req.trace_id.is_none()).then_some(DEFAULT_PATTERN));
    if pattern.is_some_and(|p| p.len() > LIMIT) {
        return Err(ToolExecError::invalid_args("Oversized severity_pattern"));
    }
    let severity = pattern
        .map(|s| {
            RegexBuilder::new(s)
                .size_limit(LIMIT)
                .dfa_size_limit(LIMIT)
                .build()
        })
        .transpose()
        .map_err(|_| ToolExecError::invalid_args("Invalid or oversized severity_pattern"))?;
    let mut file = BufReader::new(File::open(path).map_err(io_error)?);
    let mut previous = VecDeque::<(usize, String)>::with_capacity(before);
    let mut windows = Vec::<Window>::new();
    let mut stamp = None;
    let mut n = 0;
    let mut through = 0;
    let mut next = None;
    let mut truncated_by_windows = false;
    let mut bytes = 0;
    let mut matches = 0;
    loop {
        let mut line = String::new();
        let read = file
            .by_ref()
            .take((LIMIT + 1) as u64)
            .read_line(&mut line)
            .map_err(io_error)?;
        if read == 0 {
            break;
        }
        if read > LIMIT || line.contains('\0') {
            return Err(ToolExecError::plain("Binary or oversized log line"));
        }
        n += 1;
        if (since.is_some() || until.is_some())
            && let Some(t) = timestamp(&line, year)
        {
            stamp = Some(t);
        }
        if n < offset
            || since
                .as_ref()
                .is_some_and(|s| stamp.as_ref().is_none_or(|t| t < s))
            || until
                .as_ref()
                .is_some_and(|u| stamp.as_ref().is_none_or(|t| t > u))
        {
            previous.clear();
            continue;
        }
        line.truncate(line.trim_end_matches(['\r', '\n']).len());
        let tests = [
            severity.as_ref().map(|p| p.is_match(&line)),
            req.trace_id.as_ref().map(|id| line.contains(id)),
            query.as_ref().map(|q| line.to_lowercase().contains(q)),
        ];
        let mut active = tests.into_iter().flatten();
        let anchor = match req.match_mode {
            Mode::And => active.all(|b| b),
            Mode::Or => active.any(|b| b),
        };
        if !anchor && n > through {
            if before > 0 {
                if previous.len() == before {
                    previous.pop_front();
                }
                previous.push_back((n, line));
            }
            continue;
        }
        if anchor {
            let first = previous.front().map_or(n, |v| v.0);
            if windows.last().is_none_or(|w| first > w.end + 1) {
                if windows.len() == max {
                    truncated_by_windows = true;
                    next = Some(first);
                    break;
                }
                windows.push(Window::default());
            }
            through = n + after;
        }
        let Some(window) = windows.last_mut() else {
            continue;
        };
        let added = line.len() + 32 + previous.iter().map(|v| v.1.len() + 32).sum::<usize>();
        if bytes + added > PAGE_BYTES {
            if matches == 0 {
                return Err(ToolExecError::plain(
                    "Log context too large, reduce before_lines",
                ));
            }
            next = Some(previous.front().map_or(n, |v| v.0));
            break;
        }
        bytes += added;
        for (i, text) in previous.drain(..) {
            window.push(i, &text, false);
        }
        window.push(n, &line, anchor);
        matches += usize::from(anchor);
    }
    windows.retain(|w| w.start > 0);
    let mut text = format!(
        "[LOG_WINDOW | file={} | scanned={offset}..={n} | matched_lines={matches} | windows={}/{max} | truncated_by_windows={}]\n",
        req.file_path,
        windows.len(),
        truncated_by_windows
    );
    for (i, w) in windows.iter().enumerate() {
        text.push_str(&format!(
            "=== Window {} (lines {}..={}, anchors={:?}) ===\n",
            i + 1,
            w.start,
            w.end,
            w.anchors
        ));
        text.push_str(&w.body);
    }
    if let Some(start) = next {
        let page = json!({"file_path":req.file_path,"offset_line":start});
        text.push_str(&format!(
            "[LOG_WINDOW_NEXT] Repeat log_window with the same filters and {page}\n"
        ));
    }
    let mut output = ToolOutput::new(req.file_path, text);
    output
        .metadata
        .insert("next_offset_line".into(), json!(next));
    output
        .metadata
        .insert("matched_lines".into(), json!(matches));
    Ok(output)
}

pub(super) fn parameter_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "file_path": {
                "type": "string",
                "description": "Workspace-relative path to a UTF-8 log file (enforced by WorkspaceBoundary)."
            },
            "severity_pattern": {
                "type": "string",
                "description": "Optional regex for fault/severity markers. Defaults to '(?i)\\b(ERROR|FATAL|CRITICAL|PANIC|OOMKilled|Xid|Traceback|Exception)\\b' unless trace_id or query is explicitly provided."
            },
            "trace_id": {
                "type": "string",
                "description": "Optional literal trace/request correlation ID to filter matching lines."
            },
            "query": {
                "type": "string",
                "description": "Optional literal substring filter (case-insensitive) combined with severity/trace filters."
            },
            "match_mode": {
                "type": "string",
                "enum": [
                    "and",
                    "or"
                ],
                "description": "How to combine trace_id, query, and severity_pattern when multiple filters are active (default: 'and')."
            },
            "since": {
                "type": "string",
                "description": "Optional inclusive lower timestamp bound (ISO-8601 / 'YYYY-MM-DD HH:MM:SS' prefix)."
            },
            "until": {
                "type": "string",
                "description": "Optional inclusive upper timestamp bound (ISO-8601 / 'YYYY-MM-DD HH:MM:SS' prefix)."
            },
            "before_lines": {
                "type": "integer",
                "minimum": 0,
                "maximum": 50,
                "description": "Context lines before each matched line (default: 5)."
            },
            "after_lines": {
                "type": "integer",
                "minimum": 0,
                "maximum": 100,
                "description": "Context lines after each matched line (default: 15)."
            },
            "max_windows": {
                "type": "integer",
                "minimum": 1,
                "maximum": 50,
                "description": "Maximum merged context windows to return (default: 10)."
            },
            "offset_line": {
                "type": "integer",
                "minimum": 1,
                "description": "1-indexed line number to start scanning from for pagination (default: 1)."
            }
        },
        "required": [
            "file_path"
        ],
        "additionalProperties": false
    })
}
