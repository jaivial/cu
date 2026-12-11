//! A daemon that dies while the client that started it is alive must be reaped.
//!
//! `cu mcp` starts the daemon when nothing answers, and then lives as long as
//! its client. Nothing waited for that child, so a daemon stopped or crashed
//! under a live `cu mcp` stayed a zombie until the client disconnected, and
//! every restart under the same client left one more behind. The test runs
//! the real binary as `cu mcp` against the fake Chromium, stops its daemon
//! and expects nothing of the process to be left.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

/// A loopback port for a server that binds it later: the OS's choice.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind for port")
        .local_addr()
        .expect("local addr")
        .port()
}

/// State and parent of a process, or `None` once nothing of it is left: a
/// zombie still has a `/proc` entry, a reaped one has none.
fn proc_state(pid: u32) -> Option<(char, u32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = stat.get(stat.rfind(')')? + 2..)?;
    let mut fields = after.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let parent = fields.next()?.parse().ok()?;
    Some((state, parent))
}

/// Every `cu daemon` running on the data directory `dir`, by `/proc`.
fn daemons_of(dir: &std::path::Path) -> Vec<u32> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        let cmdline = std::fs::read_to_string(format!("/proc/{pid}/cmdline")).ok();
        let is_daemon = cmdline.is_some_and(|c| c.split('\0').nth(1) == Some("daemon"));
        let environ = std::fs::read_to_string(format!("/proc/{pid}/environ")).ok();
        let runs_there = environ.is_some_and(|e| {
            e.split('\0')
                .any(|v| v == format!("CU_DAEMON_DIR={}", dir.display()))
        });
        if is_daemon && runs_there && proc_state(pid).is_some_and(|(state, _)| state != 'Z') {
            found.push(pid);
        }
    }
    found
}

/// The `cu daemon` that the client process `parent` started.
fn daemon_child(parent: u32) -> Option<u32> {
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        let cmdline = std::fs::read_to_string(format!("/proc/{pid}/cmdline")).ok();
        let is_daemon = cmdline.is_some_and(|c| c.split('\0').nth(1) == Some("daemon"));
        if is_daemon && proc_state(pid).is_some_and(|(_, ppid)| ppid == parent) {
            return Some(pid);
        }
    }
    None
}

/// One JSON-RPC request over the server's stdio, answered with its reply.
fn rpc(
    input: &mut ChildStdin,
    output: &mut BufReader<ChildStdout>,
    id: u32,
    method: &str,
    params: &str,
) -> String {
    writeln!(
        input,
        r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#
    )
    .expect("write to cu mcp");
    input.flush().expect("flush cu mcp");
    let mut line = String::new();
    output.read_line(&mut line).expect("read from cu mcp");
    assert!(
        !line.is_empty(),
        "cu mcp closed its stdout before answering {method}"
    );
    line
}

#[test]
fn a_daemon_that_dies_under_a_live_client_is_reaped() {
    let dir = std::env::temp_dir().join(format!("cu-it-reap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("daemon dir");
    let (port, cdp_port) = (free_port(), free_port());
    let mut mcp = Command::new(env!("CARGO_BIN_EXE_cu"))
        .args(["mcp"])
        .env("CU_DAEMON_DIR", &dir)
        .env("CU_PORT", port.to_string())
        .env("CU_CDP_PORT", cdp_port.to_string())
        .env(
            "CU_BROWSER",
            format!("{}/tests/fake_chromium.py", env!("CARGO_MANIFEST_DIR")),
        )
        .env("CU_HEADLESS", "1")
        .env("CU_SESSION_KEY_FILE", dir.join("session.key"))
        .env_remove("CU_DATA_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn cu mcp");
    let mut input = mcp.stdin.take().expect("stdin");
    let mut output = BufReader::new(mcp.stdout.take().expect("stdout"));

    rpc(
        &mut input,
        &mut output,
        1,
        "initialize",
        r#"{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"reap-test","version":"1"}}"#,
    );
    writeln!(
        input,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
    )
    .expect("write to cu mcp");
    // The first call starts the daemon, the way a CLI call would.
    let status = rpc(
        &mut input,
        &mut output,
        2,
        "tools/call",
        r#"{"name":"status","arguments":{}}"#,
    );

    // The daemon is the client's child.
    let deadline = Instant::now() + Duration::from_secs(10);
    let daemon = loop {
        if let Some(pid) = daemon_child(mcp.id()) {
            break pid;
        }
        assert!(
            Instant::now() < deadline,
            "cu mcp started no daemon (status: {status})"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = Command::new("kill").arg(daemon.to_string()).status();

    // Gone means gone: once it has been waited for, no `/proc` entry is left.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut left = proc_state(daemon);
    while left.is_some() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
        left = proc_state(daemon);
    }
    // Shut the client before asserting anything, so a failure leaks nothing.
    drop(input);
    let _ = mcp.wait();
    for pid in daemons_of(&dir) {
        let _ = Command::new("kill").arg(pid.to_string()).status();
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        status.contains(r#"\"running\":true"#),
        "the daemon did not come up: {status}"
    );
    assert!(
        left.is_none(),
        "daemon {daemon} was left behind as {left:?} by the client that started it"
    );
}
