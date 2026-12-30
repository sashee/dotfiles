use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use host_tools_mcp::{log_root, RegisteredCommand};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use rand::random;
use serde_json::{json, Value};

const DEFAULT_TIMEOUT: Duration = Duration::from_millis(1500);
const FILE_TIMEOUT: Duration = Duration::from_millis(1800);
const EXTENDED_TIMEOUT: Duration = Duration::from_millis(3000);
/// How long the harness waits to *observe* a signal-driven sequence: a signal
/// delivered to a process group, a `trap` handler in `/bin/sh` running to
/// completion, the child reaped, and only then a JSON-RPC response or a marker
/// file. That is several context switches worth of process churn, unrelated to
/// the timeouts the tests assert on (`timeoutMs` is the behaviour under test;
/// this is only patience). Deliberately generous — it costs wall clock only
/// when a test is already failing, and the tight `DEFAULT_TIMEOUT` made these
/// tests flake on loaded 4-core ARM boxes.
const SIGNAL_ROUNDTRIP_TIMEOUT: Duration = Duration::from_millis(5000);

fn gen_test_id() -> String {
    format!("{:08x}", random::<u32>())
}

fn base_tmpdir() -> PathBuf {
    // Nest per-test dirs directly under TMPDIR (no extra grouping subdir): the
    // registry UDS path is bounded by sun_path (107 usable bytes), and inside a
    // Nix build sandbox TMPDIR is already deep, so every component counts.
    std::env::var("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
}

fn test_tmpdir(test_id: &str) -> PathBuf {
    base_tmpdir().join(test_id)
}

fn test_log_root(test_id: &str) -> PathBuf {
    test_tmpdir(test_id).join(
        log_root()
            .file_name()
            .expect("host-tools-mcp root should have a final path component"),
    )
}


struct TestDir {
    tmpdir: PathBuf,
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tmpdir);
    }
}

fn test_dir(test_id: &str) -> TestDir {
    let tmpdir = test_tmpdir(test_id);
    fs::create_dir_all(&tmpdir).expect("failed to create test tmpdir");
    TestDir { tmpdir }
}

struct ChildHarness {
    child: Child,
    process_dir: PathBuf,
    stdin: ChildStdin,
    stdout_rx: Receiver<Value>,
    reader_handle: Option<JoinHandle<()>>,
}

impl ChildHarness {
    fn spawn(binary: &str, test_id: &str) -> Self {
        let tmpdir = test_tmpdir(test_id);
        let existing_dirs = server_dirs(test_id);
        fs::create_dir_all(&tmpdir).expect("failed to create test TMPDIR");
        let mut child = Command::new(binary)
            .env("TMPDIR", &tmpdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("failed to spawn child");
        let process_dir = wait_for_new_server_dir(test_id, &existing_dirs);
        let stdin = child.stdin.take().expect("missing child stdin");
        let stdout = child.stdout.take().expect("missing child stdout");
        let (tx, rx) = mpsc::channel();
        let reader_handle = thread::spawn(move || {
            let mut stdout = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match stdout.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let message = serde_json::from_str::<Value>(line.trim_end())
                            .expect("invalid child JSON");
                        if tx.send(message).is_err() {
                            break;
                        }
                    }
                    Err(error) => panic!("failed reading child stdout: {error}"),
                }
            }
        });

        Self {
            child,
            process_dir,
            stdin,
            stdout_rx: rx,
            reader_handle: Some(reader_handle),
        }
    }

    fn host_tools_mcp(test_id: &str) -> Self {
        Self::spawn(env!("CARGO_BIN_EXE_host-tools-mcp"), test_id)
    }

    fn process_dir(&self) -> PathBuf {
        self.process_dir.clone()
    }

    fn socket_path(&self) -> PathBuf {
        self.process_dir().join("registry.sock")
    }

    fn send_json_rpc(&mut self, message: Value) {
        serde_json::to_writer(&mut self.stdin, &message).expect("failed to write request");
        self.stdin
            .write_all(b"\n")
            .expect("failed to write newline");
        self.stdin.flush().expect("failed to flush request");
    }

    fn recv_message_timeout(&self, timeout: Duration) -> Result<Value, RecvTimeoutError> {
        self.stdout_rx.recv_timeout(timeout)
    }

    /// Receive until `predicate` matches. On failure the panic reports the
    /// waited-for duration, whether the child's stdout closed (a crashed
    /// server, not a slow one) and every message that did arrive, so the
    /// failure is diagnosable from test output without reading the source.
    fn recv_matching(&self, timeout: Duration, predicate: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + timeout;
        let mut seen = Vec::new();
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match self.recv_message_timeout(remaining) {
                Ok(message) if predicate(&message) => return message,
                Ok(message) => seen.push(message),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("child stdout closed before a matching message arrived; saw {seen:?}")
                }
            }
        }
        panic!("timed out after {timeout:?} waiting for a matching child message; saw {seen:?}");
    }
}

impl Drop for ChildHarness {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.reader_handle.take() {
            let _ = handle.join();
        }
    }
}

struct RegisterCli {
    child: Child,
    stderr_rx: Receiver<String>,
    stderr_handle: Option<JoinHandle<()>>,
    /// The broker between this CLI and the test's server, when the CLI started
    /// one (`shell`/`prefix`); declared after `child` so it outlives the CLI.
    broker: Option<BrokerProc>,
}

impl RegisterCli {
    fn spawn(binary: &str, args: &[String], test_id: &str) -> Self {
        Self::spawn_with_stdin(binary, args, None, test_id)
    }

    fn spawn_with_stdin(
        binary: &str,
        args: &[String],
        stdin_payload: Option<&str>,
        test_id: &str,
    ) -> Self {
        let mut command = Command::new(binary);
        command
            .env("TMPDIR", test_tmpdir(test_id))
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if stdin_payload.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command.spawn().expect("failed to spawn register cli");
        if let Some(payload) = stdin_payload {
            // Write the command and drop the handle: mcp-register reads stdin to EOF.
            let mut stdin = child.stdin.take().expect("missing register cli stdin");
            stdin
                .write_all(payload.as_bytes())
                .expect("failed to write command to register cli stdin");
        }
        let stderr = child.stderr.take().expect("missing register cli stderr");
        let (stderr_tx, stderr_rx) = mpsc::channel();
        let stderr_handle = thread::spawn(move || {
            let mut stderr = BufReader::new(stderr);
            loop {
                let mut line = String::new();
                match stderr.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        // Captured by the test harness, so a failing test shows
                        // why the CLI exited.
                        eprintln!("[mcp-register] {}", line.trim_end());
                        if stderr_tx.send(line.trim_end().to_string()).is_err() {
                            break;
                        }
                    }
                    Err(error) => panic!("failed reading register cli stderr: {error}"),
                }
            }
        });
        Self {
            child,
            stderr_rx,
            stderr_handle: Some(stderr_handle),
            broker: None,
        }
    }

    // mcp-register only talks to a broker, which does the laptop-side half of
    // every call (tool definition, rendering, results), so run the production
    // path: a real broker in front of the test's server.
    fn shell(command: &str, test_id: &str) -> Self {
        let broker = BrokerProc::start(test_id);
        let mut cli =
            Self::spawn_with_stdin(env!("CARGO_BIN_EXE_mcp-register"), &[], Some(command), test_id);
        cli.broker = Some(broker);
        cli
    }

    fn prefix(args: &[String], test_id: &str) -> Self {
        let broker = BrokerProc::start(test_id);
        let mut cli = Self::spawn(env!("CARGO_BIN_EXE_mcp-register"), &prefix_argv(args), test_id);
        cli.broker = Some(broker);
        cli
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn recv_stderr_matching(&self, timeout: Duration, predicate: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + timeout;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let line = self
                .stderr_rx
                .recv_timeout(remaining)
                .expect("timed out waiting for register cli stderr");
            if predicate(&line) {
                return line;
            }
        }
        panic!("timed out waiting for matching register cli stderr");
    }

    fn wait(&mut self) -> ExitStatus {
        let status = self.child.wait().expect("failed to wait for register cli");
        if let Some(handle) = self.stderr_handle.take() {
            let _ = handle.join();
        }
        status
    }

    fn collect_stderr(&self) -> Vec<String> {
        self.stderr_rx.try_iter().collect()
    }
}

/// `mcp-register` argv that registers `prefix` as an argv prefix.
fn prefix_argv(prefix: &[String]) -> Vec<String> {
    std::iter::once("--prefix".to_string())
        .chain(prefix.iter().cloned())
        .collect()
}

impl Drop for RegisterCli {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.stderr_handle.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn shell_cli_registers_fixed_command_and_streams_progress() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let script = write_script(
        &test_id,
        "exact-progress.sh",
        "#!/bin/sh\nset -eu\nprintf 'hello stdout\\n'\nprintf 'hello stderr\\n' >&2\n",
    );
    let cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["exact_progress_sh"]);
    call_tool(
        &mut server,
        2,
        "exact_progress_sh",
        json!({ "_meta": { "progressToken": 9 } }),
    );

    let progress_a = server.recv_matching(DEFAULT_TIMEOUT, |message| {
        message["method"] == "notifications/progress"
    });
    let progress_b = server.recv_matching(DEFAULT_TIMEOUT, |message| {
        message["method"] == "notifications/progress"
    });
    let progress_messages = vec![
        progress_a["params"]["message"].clone(),
        progress_b["params"]["message"].clone(),
    ];
    assert!(progress_messages.contains(&json!("stdout: hello stdout")));
    assert!(progress_messages.contains(&json!("stderr: hello stderr")));

    let response = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(2));
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("hello stdout"));
    assert!(text.contains("stderr: hello stderr"));
    assert_eq!(
        response["result"]["structuredContent"],
        json!({
            "exitCode": 0,
            "stdout": "hello stdout",
            "stderr": "hello stderr"
        })
    );

    let exec_line = cli.recv_stderr_matching(DEFAULT_TIMEOUT, |line| line.starts_with("exec: "));
    assert_eq!(exec_line, format!("exec: sh -c {}", script.to_string_lossy()));
    let exit_line = cli.recv_stderr_matching(DEFAULT_TIMEOUT, |line| line.starts_with("exit: "));
    assert_eq!(exit_line, "exit: code=0");
}

#[test]
fn shell_cli_runs_shell_syntax_with_and_operator() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let _cli = RegisterCli::shell("echo first && echo second", &test_id);

    wait_for_tools(&mut server, &["echo_first_echo_second"]);
    call_tool(&mut server, 2, "echo_first_echo_second", json!({}));

    let response = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(2));
    assert_eq!(response["result"]["isError"], json!(false));
    assert_eq!(
        response["result"]["structuredContent"],
        json!({
            "exitCode": 0,
            "stdout": "first\nsecond",
            "stderr": ""
        })
    );
}

#[test]
fn register_cli_rejects_argv_command() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut cli = RegisterCli::spawn(
        env!("CARGO_BIN_EXE_mcp-register"),
        &["echo".to_string()],
        &test_id,
    );

    let status = cli.wait();
    assert!(!status.success());
    let stderr = cli.collect_stderr().join("\n");
    // A bare argument must not silently become a prefix (that would let the caller
    // append arguments); the error points at the explicit flag instead.
    assert!(
        stderr.contains("unexpected argument \"echo\"") && stderr.contains("--prefix"),
        "expected an argv-rejection error mentioning --prefix, got {stderr:?}"
    );
}

#[test]
fn register_cli_prefix_flag_requires_a_command() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut cli = RegisterCli::spawn(
        env!("CARGO_BIN_EXE_mcp-register"),
        &["--prefix".to_string()],
        &test_id,
    );

    let status = cli.wait();
    assert!(!status.success());
    let stderr = cli.collect_stderr().join("\n");
    assert!(
        stderr.contains("--prefix needs a command"),
        "expected a missing-prefix error, got {stderr:?}"
    );
}

#[test]
fn register_cli_help_prints_usage() {
    let output = Command::new(env!("CARGO_BIN_EXE_mcp-register"))
        .arg("--help")
        .stdin(Stdio::null())
        .output()
        .expect("failed to run mcp-register --help");

    assert!(output.status.success(), "--help must exit 0: {output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("mcp-register --prefix <command>"),
        "expected usage on stdout, got {stdout:?}"
    );
}

#[test]
fn shell_cli_pty_renders_terminal_output() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let script = write_script(
        &test_id,
        "pty-render.sh",
        "#!/bin/sh
set -eu
printf 'stale'
printf '\r'
printf 'fresh line\n'
printf '\\033[31mred text\\033[0m\n'
printf 'stderr via tty\n' >&2
",
    );
    let cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["pty_render_sh"]);
    call_tool(&mut server, 2, "pty_render_sh", json!({ "vt": true }));

    let response = recv_or_panic_with_stderr(&server, &cli, DEFAULT_TIMEOUT, |message| {
        message["id"] == json!(2)
    });
    assert_eq!(response["result"]["isError"], json!(false));
    assert_eq!(
        response["result"]["structuredContent"],
        json!({
            "exitCode": 0,
            "stdout": "fresh line\nred text\nstderr via tty",
            "stderr": ""
        })
    );
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("content text should be a string");
    assert!(text.contains("fresh line"));
    assert!(text.contains("red text"));
    assert!(!text.contains('\u{1b}'));
}

#[test]
fn shell_cli_vt_true_renders_tui_screen() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    // Draws like a TUI: clear screen, then write the rows OUT OF ORDER via
    // absolute cursor positioning and overwrite a placeholder. The raw byte
    // stream is scrambled, so the assertion only passes if the vt100
    // emulation reassembles the final screen.
    let script = write_script(
        &test_id,
        "tui-screen.sh",
        "#!/bin/sh
set -eu
printf '\\033[2J\\033[H'
printf '\\033[2;1Hloading...'
printf '\\033[3;1Hthird: done'
printf '\\033[1;1Hfirst: \\033[32mok\\033[0m'
printf '\\033[2;1Hsecond: ready\\n'
",
    );
    let cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["tui_screen_sh"]);
    call_tool(&mut server, 2, "tui_screen_sh", json!({ "vt": true }));

    let response = recv_or_panic_with_stderr(&server, &cli, DEFAULT_TIMEOUT, |message| {
        message["id"] == json!(2)
    });
    assert_eq!(response["result"]["isError"], json!(false));
    assert_eq!(
        response["result"]["structuredContent"],
        json!({
            "exitCode": 0,
            "stdout": "first: ok\nsecond: ready\nthird: done",
            "stderr": ""
        })
    );
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("content text should be a string");
    assert!(!text.contains('\u{1b}'));
}

#[test]
fn shell_cli_default_runs_plain_without_vt_rendering() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let script = write_script(
        &test_id,
        "plain-passthrough.sh",
        "#!/bin/sh
set -eu
printf 'stale\\rfresh\\n'
printf '\\033[31mred\\033[0m\\n'
printf 'plain stderr\\n' >&2
",
    );
    let cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["plain_passthrough_sh"]);
    // `vt` absent and explicit `vt: false` behave identically: raw
    // passthrough with escape bytes and mid-line \r preserved, stderr kept
    // in its own field.
    for (id, arguments) in [(2, json!({})), (3, json!({ "vt": false }))] {
        call_tool(&mut server, id, "plain_passthrough_sh", arguments);
        let response = recv_or_panic_with_stderr(&server, &cli, DEFAULT_TIMEOUT, |message| {
            message["id"] == json!(id)
        });
        assert_eq!(response["result"]["isError"], json!(false));
        assert_eq!(
            response["result"]["structuredContent"],
            json!({
                "exitCode": 0,
                "stdout": "stale\rfresh\n\u{1b}[31mred\u{1b}[0m",
                "stderr": "plain stderr"
            })
        );
    }
}

#[test]
fn shell_cli_rejects_non_boolean_vt_without_running_command() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let marker = temp_test_dir(&test_id).join("vt-validate-executed");
    let script = write_script(
        &test_id,
        "vt-validate.sh",
        &format!(
            "#!/bin/sh\nset -eu\ntouch {}\nprintf 'should not run\\n'\n",
            marker.display()
        ),
    );
    let cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["vt_validate_sh"]);
    call_tool(&mut server, 2, "vt_validate_sh", json!({ "vt": "yes" }));

    let response = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(2));
    assert_eq!(response["result"]["isError"], json!(true));
    assert!(response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .contains("Invalid args for shell tool"));
    assert!(!marker.exists(), "command should not have executed");

    let _ = cli;
}

#[test]
fn prefix_cli_forwards_args_to_command_prefix() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let script = write_script(
        &test_id,
        "echo-args.sh",
        "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$*\"\n",
    );
    let _cli = RegisterCli::prefix(&[script.to_string_lossy().to_string()], &test_id);

    wait_for_tools(&mut server, &["echo_args_sh"]);
    call_tool(
        &mut server,
        2,
        "echo_args_sh",
        json!({ "args": ["install", "app.apk"] }),
    );
    let response = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(2));
    assert_eq!(
        response["result"]["content"][0]["text"],
        json!("install app.apk")
    );
    assert_eq!(
        response["result"]["structuredContent"],
        json!({
            "exitCode": 0,
            "stdout": "install app.apk",
            "stderr": ""
        })
    );
}

// Output that is not valid UTF-8 (e.g. a modem's operator name in a legacy
// encoding) used to end the stream: the rest was lost and later writes killed
// the command with SIGPIPE, an error result with no text at all.
#[test]
fn shell_cli_keeps_output_after_non_utf8_bytes() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let script = write_script(
        &test_id,
        "non-utf8.sh",
        "#!/bin/sh\nset -eu\nprintf 'op: Caf\\351\\n'\nsleep 0.2\nprintf 'after\\n'\n",
    );
    let _cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["non_utf8_sh"]);
    call_tool(&mut server, 2, "non_utf8_sh", json!({}));

    let response = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(2));
    assert_eq!(
        response["result"]["structuredContent"],
        json!({
            "exitCode": 0,
            "stdout": "op: Caf\u{FFFD}\nafter",
            "stderr": ""
        })
    );
}

// A command that cannot be started must still answer the call: dropping the
// error left the client waiting until its own timeout.
#[test]
fn prefix_cli_spawn_failure_returns_an_error_result() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let missing = temp_test_dir(&test_id).join("missing-program");
    let _cli = RegisterCli::prefix(&[missing.to_string_lossy().to_string()], &test_id);

    wait_for_tools(&mut server, &["missing_program"]);
    call_tool(&mut server, 2, "missing_program", json!({ "args": ["x"] }));
    let response = server.recv_matching(EXTENDED_TIMEOUT, |message| message["id"] == json!(2));
    assert_eq!(response["result"]["isError"], json!(true), "got {response}");
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.contains("failed to spawn") && text.contains("missing-program"),
        "expected the spawn error in the result, got {text:?}"
    );
}

#[test]
fn prefix_cli_pty_preserves_multi_part_prefix_before_ai_args() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let script = write_script(
        &test_id,
        "echo-tty-args.sh",
        "#!/bin/sh
set -eu
printf '%s\n' \"$*\"
",
    );
    let _cli = RegisterCli::prefix(&[script.to_string_lossy().to_string()], &test_id);

    wait_for_tools(&mut server, &["echo_tty_args_sh"]);
    call_tool(
        &mut server,
        2,
        "echo_tty_args_sh",
        json!({ "args": ["install", "app.apk"], "vt": true }),
    );
    let response = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(2));
    assert_eq!(
        response["result"]["content"][0]["text"],
        json!("install app.apk")
    );
}

#[test]
fn shell_cli_rejects_tool_call_arguments_without_running_command() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let marker = temp_test_dir(&test_id).join("exact-args-executed");
    let script = write_script(
        &test_id,
        "exact-no-args.sh",
        &format!(
            "#!/bin/sh\nset -eu\ntouch {}\nprintf 'should not run\\n'\n",
            marker.display()
        ),
    );
    let cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["exact_no_args_sh"]);
    call_tool(
        &mut server,
        2,
        "exact_no_args_sh",
        json!({ "message": "unexpected" }),
    );

    let response = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(2));
    assert_eq!(response["result"]["isError"], json!(true));
    assert!(response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .contains("unknown field `message`"));
    assert!(!marker.exists(), "exact command should not have executed");

    let _ = cli;
}

#[test]
fn prefix_cli_rejects_invalid_args_and_unknown_fields() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let marker = temp_test_dir(&test_id).join("exec-invalid-executed");
    let script = write_script(
        &test_id,
        "exec-validate.sh",
        &format!(
            "#!/bin/sh\nset -eu\ntouch {}\nprintf '%s\\n' \"$*\"\n",
            marker.display()
        ),
    );
    let _cli = RegisterCli::prefix(&[script.to_string_lossy().to_string()], &test_id);

    wait_for_tools(&mut server, &["exec_validate_sh"]);

    call_tool(
        &mut server,
        2,
        "exec_validate_sh",
        json!({ "args": "install app.apk" }),
    );
    let response = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(2));
    assert_eq!(response["result"]["isError"], json!(true));
    assert!(response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .contains("Invalid args for prefix tool"));

    call_tool(
        &mut server,
        3,
        "exec_validate_sh",
        json!({ "args": ["install"], "unexpected": true }),
    );
    let response = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(3));
    assert_eq!(response["result"]["isError"], json!(true));
    assert!(response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .contains("unknown field `unexpected`"));
    assert!(!marker.exists(), "exec command should not have executed");
}

#[test]
fn prefix_cli_preserves_multi_part_prefix_before_ai_args() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let script = write_script(
        &test_id,
        "prefix-tail.sh",
        "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$*\"\n",
    );
    let _cli = RegisterCli::prefix(
        &["sh".to_string(), script.to_string_lossy().to_string()],
        &test_id,
    );
    let tool_name = RegisteredCommand::argv_prefix(vec![
        "sh".to_string(),
        script.to_string_lossy().to_string(),
    ])
    .expect("valid prefix command")
    .tool_name();

    wait_for_tools(&mut server, &[tool_name.as_str()]);
    call_tool(
        &mut server,
        2,
        &tool_name,
        json!({ "args": ["alpha", "beta"] }),
    );
    let response = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(2));
    assert_eq!(
        response["result"]["content"][0]["text"],
        json!("alpha beta")
    );
    assert_eq!(
        response["result"]["structuredContent"],
        json!({
            "exitCode": 0,
            "stdout": "alpha beta",
            "stderr": ""
        })
    );
}

#[test]
fn shell_cli_timeout_returns_partial_output_and_term_side_effect() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let marker = temp_test_dir(&test_id).join("exact-timeout-terminated");
    fs::create_dir_all(marker.parent().expect("marker should have parent"))
        .expect("failed to create marker dir");
    let script = write_script(
        &test_id,
        "exact-timeout.sh",
        &format!(
            "#!/bin/sh\nset -eu\ntrap 'touch {}; exit 0' TERM INT\nprintf 'before timeout\\n'\nwhile true; do sleep 1; done\n",
            marker.display()
        ),
    );
    let _cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["exact_timeout_sh"]);
    call_tool(
        &mut server,
        2,
        "exact_timeout_sh",
        json!({ "timeoutMs": 100 }),
    );

    let response = server.recv_matching(SIGNAL_ROUNDTRIP_TIMEOUT, |message| {
        message["id"] == json!(2)
    });
    wait_for_file_within(&marker, SIGNAL_ROUNDTRIP_TIMEOUT);

    assert_eq!(response["result"]["isError"], json!(false));
    let timeout_text = response["result"]["content"]
        .as_array()
        .and_then(|content| content.first())
        .and_then(|entry| entry["text"].as_str())
        .unwrap_or_default();
    assert!(timeout_text.contains("before timeout"));
    assert_eq!(
        response["result"]["structuredContent"],
        json!({
            "exitCode": null,
            "stdout": timeout_text,
            "stderr": "",
            "timedOut": true,
            "timedOutMs": 100
        })
    );
}

#[test]
fn prefix_cli_timeout_returns_partial_output_and_term_side_effect() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let marker = temp_test_dir(&test_id).join("prefix-timeout-terminated");
    fs::create_dir_all(marker.parent().expect("marker should have parent"))
        .expect("failed to create marker dir");
    let script = write_script(
        &test_id,
        "prefix-timeout.sh",
        &format!(
            "#!/bin/sh\nset -eu\ntrap 'touch {}; exit 0' TERM INT\nprintf 'prefix start:%s\\n' \"$1\"\nwhile true; do sleep 1; done\n",
            marker.display()
        ),
    );
    let _cli = RegisterCli::prefix(&[script.to_string_lossy().to_string()], &test_id);

    wait_for_tools(&mut server, &["prefix_timeout_sh"]);
    call_tool(
        &mut server,
        2,
        "prefix_timeout_sh",
        json!({ "args": ["hello"], "timeoutMs": 100 }),
    );

    let response = server.recv_matching(SIGNAL_ROUNDTRIP_TIMEOUT, |message| {
        message["id"] == json!(2)
    });
    wait_for_file_within(&marker, SIGNAL_ROUNDTRIP_TIMEOUT);

    assert_eq!(response["result"]["isError"], json!(false));
    let timeout_text = response["result"]["content"]
        .as_array()
        .and_then(|content| content.first())
        .and_then(|entry| entry["text"].as_str())
        .unwrap_or_default();
    assert!(timeout_text.contains("prefix start:hello"));
    assert_eq!(
        response["result"]["structuredContent"],
        json!({
            "exitCode": null,
            "stdout": timeout_text,
            "stderr": "",
            "timedOut": true,
            "timedOutMs": 100
        })
    );
}

#[test]
fn shell_cli_rejects_non_numeric_timeout() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let script = write_script(
        &test_id,
        "exact-invalid-timeout.sh",
        "#!/bin/sh\nset -eu\nprintf 'unused\\n'\n",
    );
    let _cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["exact_invalid_timeout_sh"]);
    call_tool(
        &mut server,
        2,
        "exact_invalid_timeout_sh",
        json!({ "timeoutMs": "soon" }),
    );

    let response = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(2));
    assert_eq!(response["result"]["isError"], json!(true));
    assert!(response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .contains("Invalid args for shell tool"));
}

#[test]
fn prefix_cli_rejects_non_numeric_timeout() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let script = write_script(
        &test_id,
        "prefix-invalid-timeout.sh",
        "#!/bin/sh\nset -eu\nprintf 'unused\\n'\n",
    );
    let _cli = RegisterCli::prefix(&[script.to_string_lossy().to_string()], &test_id);

    wait_for_tools(&mut server, &["prefix_invalid_timeout_sh"]);
    call_tool(
        &mut server,
        2,
        "prefix_invalid_timeout_sh",
        json!({ "args": ["hello"], "timeoutMs": "soon" }),
    );

    let response = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(2));
    assert_eq!(response["result"]["isError"], json!(true));
    assert!(response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .contains("Invalid args for prefix tool"));
}

#[test]
fn shell_cli_timeout_with_no_output_returns_empty_content() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let marker = temp_test_dir(&test_id).join("exact-timeout-no-output-terminated");
    fs::create_dir_all(marker.parent().expect("marker should have parent"))
        .expect("failed to create marker dir");
    let script = write_script(
        &test_id,
        "exact-timeout-no-output.sh",
        &format!(
            "#!/bin/sh\nset -eu\ntrap 'touch {}; exit 0' TERM INT\nwhile true; do sleep 1; done\n",
            marker.display()
        ),
    );
    let _cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["exact_timeout_no_output_sh"]);
    call_tool(
        &mut server,
        2,
        "exact_timeout_no_output_sh",
        json!({ "timeoutMs": 100 }),
    );

    let response = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(2));
    wait_for_file(&marker);

    assert_eq!(response["result"]["isError"], json!(false));
    let timeout_text = response["result"]["content"]
        .as_array()
        .and_then(|content| content.first())
        .and_then(|entry| entry["text"].as_str())
        .unwrap_or_default();
    assert_eq!(
        response["result"]["structuredContent"],
        json!({
            "exitCode": null,
            "stdout": timeout_text,
            "stderr": "",
            "timedOut": true,
            "timedOutMs": 100
        })
    );
}

#[test]
fn shell_cli_timeout_force_kills_when_term_is_ignored() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let script = write_script(
        &test_id,
        "exact-timeout-force-kill.sh",
        "#!/bin/sh\nset -eu\ntrap '' TERM INT\nprintf 'ignoring term\\n'\nwhile true; do sleep 1; done\n",
    );
    let _cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["exact_timeout_force_kill_sh"]);
    call_tool(
        &mut server,
        2,
        "exact_timeout_force_kill_sh",
        json!({ "timeoutMs": 100 }),
    );

    let response = server.recv_matching(EXTENDED_TIMEOUT, |message| message["id"] == json!(2));

    assert_eq!(response["result"]["isError"], json!(false));
    assert_eq!(
        response["result"]["content"][0]["text"],
        json!("ignoring term")
    );
    assert_eq!(
        response["result"]["structuredContent"]["timedOut"],
        json!(true)
    );
    assert_eq!(
        response["result"]["structuredContent"]["timedOutMs"],
        json!(100)
    );
    assert_eq!(
        response["result"]["structuredContent"]["exitCode"],
        json!(null)
    );
}

#[test]
fn shell_cli_finishing_before_timeout_does_not_report_timeout() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let script = write_script(
        &test_id,
        "exact-finishes-before-timeout.sh",
        "#!/bin/sh\nset -eu\nprintf 'done quickly\\n'\n",
    );
    let _cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["exact_finishes_before_timeout_sh"]);
    call_tool(
        &mut server,
        2,
        "exact_finishes_before_timeout_sh",
        json!({ "timeoutMs": 1000 }),
    );

    let response = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(2));

    assert_eq!(response["result"]["isError"], json!(false));
    assert_eq!(
        response["result"]["content"][0]["text"],
        json!("done quickly")
    );
    assert_eq!(
        response["result"]["structuredContent"],
        json!({
            "exitCode": 0,
            "stdout": "done quickly",
            "stderr": ""
        })
    );
    assert_eq!(
        response["result"]["structuredContent"].get("timedOut"),
        None
    );
}

#[test]
fn shell_cli_timeout_should_kill_descendant_processes() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let child_pid_file = temp_test_dir(&test_id).join("timeout-descendant.pid");
    fs::create_dir_all(
        child_pid_file
            .parent()
            .expect("child pid file should have parent"),
    )
    .expect("failed to create child pid dir");
    let script = write_script(
        &test_id,
        "timeout-descendant.sh",
        &format!(
            "#!/bin/sh\nset -eu\nsh -c 'trap \"\" TERM INT; while true; do sleep 1; done' &\nprintf '%s\\n' \"$!\" > {}\nwhile true; do sleep 1; done\n",
            child_pid_file.display()
        ),
    );
    let _cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["timeout_descendant_sh"]);
    call_tool(
        &mut server,
        2,
        "timeout_descendant_sh",
        json!({ "timeoutMs": 100 }),
    );

    let response = server.recv_matching(EXTENDED_TIMEOUT, |message| message["id"] == json!(2));
    wait_for_file(&child_pid_file);

    assert_eq!(
        response["result"]["structuredContent"]["timedOut"],
        json!(true)
    );

    let child_pid = fs::read_to_string(&child_pid_file)
        .expect("failed to read child pid file")
        .trim()
        .parse::<i32>()
        .expect("child pid should be an integer");
    wait_for_process_exit(child_pid);
    let alive = process_is_alive(child_pid);
    if alive {
        kill(Pid::from_raw(child_pid), Signal::SIGKILL).expect("failed to clean up child");
    }

    assert!(
        !alive,
        "descendant process {child_pid} survived timeout; process-tree termination is missing"
    );
}

#[test]
fn shell_cli_pty_timeout_should_kill_descendant_processes() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let child_pid_file = temp_test_dir(&test_id).join("pty-timeout-descendant.pid");
    fs::create_dir_all(
        child_pid_file
            .parent()
            .expect("child pid file should have parent"),
    )
    .expect("failed to create child pid dir");
    let script = write_script(
        &test_id,
        "pty-timeout-descendant.sh",
        &format!(
            "#!/bin/sh\nset -eu\nsh -c 'trap \"\" TERM INT; while true; do sleep 1; done' &\nprintf '%s\\n' \"$!\" > {}\nwhile true; do sleep 1; done\n",
            child_pid_file.display()
        ),
    );
    let cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["pty_timeout_descendant_sh"]);
    call_tool(
        &mut server,
        2,
        "pty_timeout_descendant_sh",
        json!({ "timeoutMs": 100, "vt": true }),
    );

    let response = recv_or_panic_with_stderr(&server, &cli, EXTENDED_TIMEOUT, |message| {
        message["id"] == json!(2)
    });
    wait_for_file(&child_pid_file);
    assert_eq!(
        response["result"]["structuredContent"]["timedOut"],
        json!(true)
    );

    let child_pid = fs::read_to_string(&child_pid_file)
        .expect("failed to read child pid file")
        .trim()
        .parse::<i32>()
        .expect("child pid should be an integer");
    wait_for_process_exit(child_pid);
    let alive = process_is_alive(child_pid);
    if alive {
        kill(Pid::from_raw(child_pid), Signal::SIGKILL).expect("failed to clean up child");
    }
    assert!(
        !alive,
        "descendant process {child_pid} survived PTY timeout"
    );
}

#[test]
fn shell_cli_captures_grandchild_stdout_and_stderr_until_timeout() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let child_pid_file = temp_test_dir(&test_id).join("grandchild-output.pid");
    fs::create_dir_all(
        child_pid_file
            .parent()
            .expect("child pid file should have parent"),
    )
    .expect("failed to create child pid dir");
    let script = write_script(
        &test_id,
        "grandchild-output.sh",
        &format!(
            "#!/bin/sh\nset -eu\nsh -c 'trap \"\" TERM INT; i=1; while [ \"$i\" -le 3 ]; do printf \"grandchild stdout %s\\n\" \"$i\"; printf \"grandchild stderr %s\\n\" \"$i\" >&2; i=$((i + 1)); sleep 1; done; while true; do sleep 1; done' &\nprintf '%s\\n' \"$!\" > {}\nwhile true; do sleep 1; done\n",
            child_pid_file.display()
        ),
    );
    let _cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["grandchild_output_sh"]);
    call_tool(
        &mut server,
        2,
        "grandchild_output_sh",
        json!({ "timeoutMs": 2500 }),
    );

    let response = server.recv_matching(EXTENDED_TIMEOUT, |message| message["id"] == json!(2));
    wait_for_file(&child_pid_file);

    assert_eq!(response["result"]["isError"], json!(false));
    assert_eq!(
        response["result"]["structuredContent"]["timedOut"],
        json!(true)
    );

    let stdout = response["result"]["structuredContent"]["stdout"]
        .as_str()
        .expect("stdout should be a string");
    let stderr = response["result"]["structuredContent"]["stderr"]
        .as_str()
        .expect("stderr should be a string");
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("content text should be a string");

    for line in [
        "grandchild stdout 1",
        "grandchild stdout 2",
        "grandchild stdout 3",
    ] {
        assert!(stdout.contains(line), "missing stdout line: {line}");
        assert!(text.contains(line), "missing content line: {line}");
    }
    for line in [
        "grandchild stderr 1",
        "grandchild stderr 2",
        "grandchild stderr 3",
    ] {
        assert!(stderr.contains(line), "missing stderr line: {line}");
        assert!(
            text.contains(&format!("stderr: {line}")),
            "missing content stderr line: {line}"
        );
    }

    let child_pid = fs::read_to_string(&child_pid_file)
        .expect("failed to read child pid file")
        .trim()
        .parse::<i32>()
        .expect("child pid should be an integer");
    wait_for_process_exit(child_pid);
    let alive = process_is_alive(child_pid);
    if alive {
        kill(Pid::from_raw(child_pid), Signal::SIGKILL).expect("failed to clean up child");
    }
    assert!(
        !alive,
        "grandchild process {child_pid} survived timeout after producing output"
    );
}

// After the parent exits, output from a wrapper-spawned descendant that keeps
// the pipes open is collected until the EOF fallback (2s) bounds the wait —
// the call must return without hanging on the descendant and without a
// timeout being reported.
#[test]
fn shell_cli_captures_descendant_output_after_parent_exit_until_eof_fallback() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let child_pid_file = temp_test_dir(&test_id).join("wrapper-descendant.pid");
    fs::create_dir_all(
        child_pid_file
            .parent()
            .expect("child pid file should have parent"),
    )
    .expect("failed to create child pid dir");
    let monitor = write_script(
        &test_id,
        "wrapper-monitor.sh",
        "#!/bin/sh\nset -eu\ntrap \"\" TERM INT\nprintf 'wrapper stdout 1\\n'\nprintf 'wrapper stderr 1\\n' >&2\nsleep 0.5\nprintf 'wrapper stdout 2\\n'\nprintf 'wrapper stderr 2\\n' >&2\nsleep 10\nprintf 'wrapper stdout late\\n'\n",
    );
    let script = write_script(
        &test_id,
        "wrapper-descendant-output.sh",
        &format!(
            "#!/bin/sh\nset -eu\nsh -c '{}' &\nprintf '%s\\n' \"$!\" > {}\n",
            monitor.display(),
            child_pid_file.display()
        ),
    );
    let _cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["wrapper_descendant_output_sh"]);
    call_tool(&mut server, 2, "wrapper_descendant_output_sh", json!({}));

    let response = server.recv_matching(EXTENDED_TIMEOUT, |message| message["id"] == json!(2));
    wait_for_file(&child_pid_file);

    assert_eq!(response["result"]["isError"], json!(false));
    assert_eq!(
        response["result"]["structuredContent"].get("timedOut"),
        None
    );

    let stdout = response["result"]["structuredContent"]["stdout"]
        .as_str()
        .expect("stdout should be a string");
    let stderr = response["result"]["structuredContent"]["stderr"]
        .as_str()
        .expect("stderr should be a string");

    for line in ["wrapper stdout 1", "wrapper stdout 2"] {
        assert!(stdout.contains(line), "missing stdout line: {line}");
    }
    for line in ["wrapper stderr 1", "wrapper stderr 2"] {
        assert!(stderr.contains(line), "missing stderr line: {line}");
    }
    assert!(
        !stdout.contains("wrapper stdout late"),
        "output past the EOF fallback must not delay the result"
    );

    // The fallback returns the result but does not kill the descendant; clean it up.
    let child_pid = fs::read_to_string(&child_pid_file)
        .expect("failed to read child pid file")
        .trim()
        .parse::<i32>()
        .expect("child pid should be an integer");
    if process_is_alive(child_pid) {
        kill(Pid::from_raw(child_pid), Signal::SIGKILL).expect("failed to clean up child");
    }
}

#[test]
fn shell_cli_reports_non_zero_exit_in_structured_result_and_logs_status() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let script = write_script(
        &test_id,
        "fails-with-seven.sh",
        "#!/bin/sh\nset -eu\nprintf 'before fail\\n'\nprintf 'bad news\\n' >&2\nexit 7\n",
    );
    let cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["fails_with_seven_sh"]);
    call_tool(&mut server, 2, "fails_with_seven_sh", json!({}));

    let response = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(2));
    assert_eq!(response["result"]["isError"], json!(true));
    assert_eq!(
        response["result"]["structuredContent"],
        json!({
            "exitCode": 7,
            "stdout": "before fail",
            "stderr": "bad news"
        })
    );

    let exec_line = cli.recv_stderr_matching(DEFAULT_TIMEOUT, |line| line.starts_with("exec: "));
    assert_eq!(exec_line, format!("exec: sh -c {}", script.to_string_lossy()));
    let exit_line = cli.recv_stderr_matching(DEFAULT_TIMEOUT, |line| line.starts_with("exit: "));
    assert_eq!(exit_line, "exit: code=7");
}

#[test]
fn ctrl_c_in_register_cli_disconnects_and_cancels_calls() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let marker = temp_test_dir(&test_id).join("register-cli-cancelled");
    fs::create_dir_all(marker.parent().expect("marker should have parent"))
        .expect("failed to create marker dir");
    let script = write_script(&test_id,
        "long-running.sh",
        &format!(
            "#!/bin/sh\nset -eu\ntrap 'touch {}; exit 0' TERM INT\nprintf 'started\\n'\nwhile true; do sleep 1; done\n",
            marker.display()
        ),
    );
    let cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["long_running_sh"]);
    call_tool(
        &mut server,
        2,
        "long_running_sh",
        json!({ "_meta": { "progressToken": 3 } }),
    );
    let _ = server.recv_matching(DEFAULT_TIMEOUT, |message| {
        message["method"] == "notifications/progress"
    });

    send_sigint(cli.pid());
    wait_for_file_within(&marker, SIGNAL_ROUNDTRIP_TIMEOUT);
    let (response, list_changed) = recv_call_response_and_list_changed(&server, json!(2));
    assert!(response.get("error").is_some());
    assert_eq!(
        list_changed["method"],
        json!("notifications/tools/list_changed")
    );
}

#[test]
fn ctrl_c_in_register_cli_disconnects_and_cancels_pty_calls() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let script = write_script(
        &test_id,
        "pty-long-running.sh",
        "#!/bin/sh\nset -eu\ntrap 'exit 0' TERM INT\nprintf 'started\\n'\nwhile true; do sleep 1; done\n",
    );
    let cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["pty_long_running_sh"]);
    call_tool(
        &mut server,
        2,
        "pty_long_running_sh",
        json!({ "vt": true, "_meta": { "progressToken": 3 } }),
    );
    let _ = server.recv_matching(DEFAULT_TIMEOUT, |message| {
        message["method"] == "notifications/progress"
    });

    send_sigint(cli.pid());
    let (response, list_changed) = recv_call_response_and_list_changed(&server, json!(2));
    assert!(response.get("error").is_some());
    assert_eq!(
        list_changed["method"],
        json!("notifications/tools/list_changed")
    );
}

#[test]
fn server_shutdown_cancels_active_register_cli_processes() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let marker = temp_test_dir(&test_id).join("server-shutdown-cancelled");
    fs::create_dir_all(marker.parent().expect("marker should have parent"))
        .expect("failed to create marker dir");
    let script = write_script(&test_id,
        "server-shutdown.sh",
        &format!(
            "#!/bin/sh\nset -eu\ntrap 'touch {}; exit 0' TERM INT\nprintf 'started\\n'\nwhile true; do sleep 1; done\n",
            marker.display()
        ),
    );
    let _cli = RegisterCli::shell(&script.to_string_lossy(), &test_id);

    wait_for_tools(&mut server, &["server_shutdown_sh"]);
    call_tool(
        &mut server,
        2,
        "server_shutdown_sh",
        json!({ "_meta": { "progressToken": 4 } }),
    );
    let _ = server.recv_matching(DEFAULT_TIMEOUT, |message| {
        message["method"] == "notifications/progress"
    });

    let _ = server.child.kill();
    let _ = server.child.wait();
    // Waiting on the marker spans a multi-process teardown chain (server EOF ->
    // register CLI SIGTERM -> shell TERM trap -> touch), which can exceed the tight
    // FILE_TIMEOUT under CI load.
    wait_for_file_within(&marker, SIGNAL_ROUNDTRIP_TIMEOUT);
}

#[test]
fn register_cli_fails_cleanly_when_no_broker_is_running() {
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let script = write_script(
        &test_id,
        "no-server.sh",
        "#!/bin/sh\nset -eu\nprintf 'unused\\n'\n",
    );
    // No server and no broker -> mcp-register bails.
    let mut cli = RegisterCli::spawn_with_stdin(
        env!("CARGO_BIN_EXE_mcp-register"),
        &[],
        Some(&script.to_string_lossy()),
        &test_id,
    );

    let status = cli.wait();
    assert!(!status.success());
    let stderr = cli.collect_stderr().join("\n");
    assert!(stderr.contains("no broker"), "expected a no-broker error, got {stderr:?}");
}

/// A running `host-tools-mcp-broker`, scoped to a test's TMPDIR, killed on drop.
struct BrokerProc {
    child: Child,
}

impl BrokerProc {
    fn spawn(test_id: &str) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_host-tools-mcp-broker"))
            .env("TMPDIR", test_tmpdir(test_id))
            .env("HOST_TOOLS_MCP_BROKER_RECONCILE_MS", "50")
            .spawn()
            .expect("failed to spawn broker");
        Self { child }
    }

    /// Spawn and wait until it accepts connections.
    fn start(test_id: &str) -> Self {
        let broker = Self::spawn(test_id);
        wait_for_listener(&test_log_root(test_id).join("broker.sock"));
        broker
    }
}

impl Drop for BrokerProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn broker_bridges_register_cli_to_server() {
    // Full production-shape path: real server + real broker + real
    // mcp-register --prefix. mcp-register finds the broker at its known socket path
    // (broker_socket_path under the shared TMPDIR); the broker fans out to the
    // server. A tools/call on the server must run the command through the broker
    // and round-trip the output. Uses the raw `spawn` (not shell/prefix) so the
    // server is NOT symlinked over the broker's socket.
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let _broker = BrokerProc::spawn(&test_id);
    let broker_sock = test_log_root(&test_id).join("broker.sock");
    wait_for_listener(&broker_sock);

    let _cli = RegisterCli::spawn(
        env!("CARGO_BIN_EXE_mcp-register"),
        &prefix_argv(&["sh".to_string(), "-c".to_string()]),
        &test_id,
    );

    wait_for_tools(&mut server, &["sh_c"]);
    call_tool(&mut server, 2, "sh_c", json!({ "args": ["echo hello-broker"] }));
    let response = server.recv_matching(EXTENDED_TIMEOUT, |message| message["id"] == json!(2));
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("hello-broker"), "expected command output, got {text:?}");
}

#[test]
fn duplicate_registration_through_broker_gets_a_suffixed_name() {
    // Two mcp-register --prefix processes with the same prefix (e.g. `sh -c` from
    // the laptop and from a remote box) map to one tool name. The server lists the
    // second under a suffixed name, so both are callable.
    let test_id = gen_test_id();
    let _test_dir = test_dir(&test_id);
    let mut server = ChildHarness::host_tools_mcp(&test_id);
    wait_for_file(&server.socket_path());
    initialize_client(&mut server);

    let _broker = BrokerProc::spawn(&test_id);
    wait_for_listener(&test_log_root(&test_id).join("broker.sock"));

    let prefix = prefix_argv(&["sh".to_string(), "-c".to_string()]);
    let first = RegisterCli::spawn(env!("CARGO_BIN_EXE_mcp-register"), &prefix, &test_id);
    wait_for_tools(&mut server, &["sh_c"]);
    let _second = RegisterCli::spawn(env!("CARGO_BIN_EXE_mcp-register"), &prefix, &test_id);
    wait_for_tools(&mut server, &["sh_c", "sh_c_2"]);

    // With the first gone, the suffixed tool is still served, by the second.
    drop(first);
    wait_for_tools(&mut server, &["sh_c_2"]);
    call_tool(&mut server, 2, "sh_c_2", json!({ "args": ["echo from-second"] }));
    let response = server.recv_matching(EXTENDED_TIMEOUT, |message| message["id"] == json!(2));
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("from-second"), "expected command output, got {text:?}");
}

fn initialize_client(server: &mut ChildHarness) {
    server.send_json_rpc(json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {
                "name": "register-cli-test",
                "version": "0.1.0"
            }
        }
    }));
    let _ = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(0));
    server.send_json_rpc(json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }));
}

fn wait_for_tools(server: &mut ChildHarness, expected: &[&str]) {
    let mut expected = expected
        .iter()
        .map(|name| (*name).to_string())
        .collect::<Vec<_>>();
    expected.sort();
    let deadline = Instant::now() + DEFAULT_TIMEOUT;
    let mut last_seen = Vec::new();

    while Instant::now() < deadline {
        last_seen = list_tools(server);
        if last_seen == expected {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }

    panic!(
        "timed out waiting for expected tools: expected {:?}, got {:?}",
        expected, last_seen
    );
}

fn list_tools(server: &mut ChildHarness) -> Vec<String> {
    server.send_json_rpc(json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "tools/list"
    }));
    let response = server.recv_matching(DEFAULT_TIMEOUT, |message| message["id"] == json!(99));
    let mut names = response["result"]["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|tool| {
            tool["name"]
                .as_str()
                .expect("missing tool name")
                .to_string()
        })
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn call_tool(server: &mut ChildHarness, id: i64, tool: &str, extra_params: Value) {
    let mut params = serde_json::Map::new();
    params.insert("name".to_string(), json!(tool));
    let mut arguments = serde_json::Map::new();
    if let Some(extra) = extra_params.as_object() {
        for (key, value) in extra {
            if key == "_meta" {
                params.insert(key.clone(), value.clone());
            } else {
                arguments.insert(key.clone(), value.clone());
            }
        }
    }
    if !arguments.is_empty() {
        params.insert("arguments".to_string(), Value::Object(arguments));
    }
    server.send_json_rpc(json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": params,
    }));
}

/// Wait until the broker accepts connections. Its socket file appears at
/// `bind()`, but connects are refused until the separate `listen()` call, and
/// `mcp-register` tries only once, so `wait_for_file` alone races (CI flake
/// under load). The broker ignores a connection that closes without registering.
fn wait_for_listener(path: &Path) {
    let deadline = Instant::now() + FILE_TIMEOUT;
    while Instant::now() < deadline {
        if UnixStream::connect(path).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for a listener at {}", path.display());
}

fn wait_for_file(path: &Path) {
    wait_for_file_within(path, FILE_TIMEOUT);
}

fn wait_for_file_within(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {}", path.display());
}

fn recv_call_response_and_list_changed(server: &ChildHarness, id: Value) -> (Value, Value) {
    // Only ever called after a SIGINT, so this spans a signal round-trip.
    let deadline = Instant::now() + SIGNAL_ROUNDTRIP_TIMEOUT;
    let mut response = None;
    let mut list_changed = None;

    while Instant::now() < deadline && (response.is_none() || list_changed.is_none()) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let message = server
            .recv_message_timeout(remaining)
            .expect("timed out waiting for cancellation messages");
        if message["id"] == id {
            response = Some(message);
        } else if message["method"] == "notifications/tools/list_changed" {
            list_changed = Some(message);
        }
    }

    (
        response.expect("missing call response"),
        list_changed.expect("missing tools/list_changed notification"),
    )
}

fn recv_or_panic_with_stderr(
    server: &ChildHarness,
    cli: &RegisterCli,
    timeout: Duration,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + timeout;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let Ok(message) = server.recv_message_timeout(remaining) else {
            panic!(
                "timed out waiting for child message; register stderr: {:?}",
                cli.collect_stderr()
            );
        };
        if predicate(&message) {
            return message;
        }
    }
    panic!(
        "timed out waiting for matching child message; register stderr: {:?}",
        cli.collect_stderr()
    );
}

fn write_script(test_id: &str, name: &str, content: &str) -> PathBuf {
    let dir = temp_test_dir(test_id);
    fs::create_dir_all(&dir).expect("failed to create temp dir");
    let path = dir.join(name);
    fs::write(&path, content).expect("failed to write script");
    let mut perms = fs::metadata(&path)
        .expect("missing script metadata")
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).expect("failed to chmod script");
    path
}

fn temp_test_dir(test_id: &str) -> PathBuf {
    test_tmpdir(test_id).join("subdir")
}

fn send_sigint(pid: u32) {
    kill(Pid::from_raw(pid as i32), Signal::SIGINT).expect("failed to deliver SIGINT");
}

fn process_is_alive(pid: i32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn wait_for_process_exit(pid: i32) {
    let deadline = Instant::now() + FILE_TIMEOUT;
    while Instant::now() < deadline {
        if !process_is_alive(pid) {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn server_dirs(test_id: &str) -> BTreeSet<PathBuf> {
    fs::read_dir(test_log_root(test_id))
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_dir())
        .collect()
}

fn wait_for_new_server_dir(test_id: &str, existing_dirs: &BTreeSet<PathBuf>) -> PathBuf {
    let deadline = Instant::now() + FILE_TIMEOUT;
    while Instant::now() < deadline {
        for dir in server_dirs(test_id) {
            if !existing_dirs.contains(&dir) && dir.join("server.log").exists() {
                return dir;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for new server directory");
}
