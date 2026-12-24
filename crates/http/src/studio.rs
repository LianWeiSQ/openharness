use std::{
    env, fs,
    io::Write,
    net::TcpStream,
    path::{Path, PathBuf},
};

use openharness_tools::WorkspaceBoundary;

const STUDIO: &str = "crates/http/assets/studio.html";
const STATUS: &str = r#"<!doctype html>
<html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>OpenHarness Sidecar</title>
<style>body{font:16px/1.6 system-ui;max-width:48rem;margin:10vh auto;padding:1rem;color:#173336}
code{font-size:.9rem}a{color:#076d60}h1{letter-spacing:-.04em}</style>
<h1>OpenHarness Sidecar</h1><p>Running · <a href="/healthz">Health</a> · <a href="/v1/presets">Scenario presets</a></p>
<h2>API quick reference</h2><pre><code>POST /v1/sessions
POST /v1/sessions/{session_id}/turns
GET  /v1/turns/{turn_id}
GET  /v1/turns/{turn_id}/events</code></pre>
<p>Set <code>OPENHARNESS_STUDIO_HTML</code> to the Studio HTML file to load the full console.</p></html>"#;

pub(super) fn serve(stream: &mut TcpStream, workspace: &Path) {
    let custom = env::var_os("OPENHARNESS_STUDIO_HTML").map(PathBuf::from);
    let local = WorkspaceBoundary::new(workspace).resolve_file(STUDIO).ok();
    let executable = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|dir| dir.join(STUDIO)));
    let html = [custom, local, executable]
        .into_iter()
        .flatten()
        .find_map(|path| {
            fs::read_to_string(path)
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| STATUS.to_owned());
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
}
