//! Read-only, bounded pre-handover inspection. Never clean the workspace automatically.
use std::{process::Command, time::Duration};

use openharness_tools::{SecretRedactor, SubprocessEnvPolicy, run_command_bounded};

use crate::TurnConfig;

fn prompt_requests_test_changes(prompt: &str) -> bool {
    [
        "add test",
        "add a test",
        "add regression test",
        "add a regression test",
        "update test",
        "modify test",
        "write a test",
        "write test",
        "新增测试",
        "修改测试",
    ]
    .iter()
    .any(|phrase| prompt.contains(phrase))
}

fn temporary(path: &str, name: &str) -> bool {
    !path.starts_with(".openharness")
        && (["repro", "tmp", "temp", "debug", "scratch", "test_repro"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
            || [".tmp", ".bak", ".orig", ".log"]
                .iter()
                .any(|suffix| name.ends_with(suffix))
            || (!path.contains('/') && (name.ends_with(".py") || name.ends_with(".sh"))))
}

fn test_path(path: &str, name: &str) -> bool {
    path.split('/')
        .any(|part| matches!(part, "tests" | "testing"))
        || (name.starts_with("test_") && name.ends_with(".py"))
        || ["_test.py", "_test.rs", ".spec.ts", ".test.ts"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

pub(crate) fn inspect(
    config: &TurnConfig,
    redactor: &SecretRedactor,
) -> Option<(Vec<String>, Vec<String>)> {
    // Disable optional index writes and repository-configured file system monitors.
    let mut cmd = Command::new("git");
    SubprocessEnvPolicy::default().apply_to_command(&mut cmd);
    cmd.arg("-C").arg(&config.workspace).args([
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
        "status",
        "--porcelain",
        "-z",
        "--untracked-files=all",
        "--ignore-submodules=all",
    ]);
    let result = run_command_bounded(&mut cmd, Duration::from_millis(2_000), 256 * 1024).ok()?;
    if result.returncode != 0 {
        return None;
    }
    let prompt = config.prompt.to_lowercase();
    let check_tests =
        !config.handover_hygiene.allow_test_file_edits && !prompt_requests_test_changes(&prompt);
    let (mut temp, mut tests) = (Vec::new(), Vec::new());
    let mut entries = result.stdout.split_terminator('\0');
    while let Some(entry) = entries.next() {
        let Some(raw) = entry.get(3..) else { continue };
        let status = &entry[..2];
        if status.contains(['R', 'C']) {
            entries.next(); // porcelain -z puts the old path after the new one.
        }
        let path = raw.to_lowercase();
        let name = path.rsplit('/').next().unwrap_or_default();
        if status == "??" && temporary(&path, name) {
            temp.push(redactor.redact_str(raw));
        } else if check_tests
            && status.contains(['M', 'A', 'R'])
            && test_path(&path, name)
            && !prompt.contains(name)
        {
            tests.push(redactor.redact_str(raw));
        }
    }
    (!temp.is_empty() || !tests.is_empty()).then_some((temp, tests))
}
