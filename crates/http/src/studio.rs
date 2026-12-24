use std::{
    env, fs,
    io::Write,
    net::TcpStream,
    path::{Path, PathBuf},
};

use openharness_tools::WorkspaceBoundary;

const STUDIO: &str = "crates/http/assets/studio.html";
const EMBEDDED_STUDIO: &str = include_str!("../assets/studio.html");

pub(super) fn serve(stream: &mut TcpStream, workspace: &Path) {
    let custom = env::var_os("OPENHARNESS_STUDIO_HTML").map(PathBuf::from);
    let local = WorkspaceBoundary::new(workspace).resolve_file(STUDIO).ok();
    let executable = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|dir| dir.join(STUDIO)));
    let external = [custom, local, executable]
        .into_iter()
        .flatten()
        .find_map(|path| {
            fs::read_to_string(path)
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    let html = external.as_deref().unwrap_or(EMBEDDED_STUDIO);
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
}
