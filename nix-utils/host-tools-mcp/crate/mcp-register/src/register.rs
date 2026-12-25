//! The runner: what `mcp-register` does. It registers one command with the
//! broker, runs it when the broker says so, and reports raw output and the exit
//! (see [`crate::RunnerToBroker`]). Tool definitions, argument validation,
//! terminal rendering and results are the broker's job (the parent crate's
//! `tool_call`), so this side stays small enough to build on remote boxes.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
use std::process::Command as StdCommand;
use std::process::Stdio;
use std::thread;

use anyhow::{anyhow, bail, Context, Result};
use nix::fcntl::{fcntl, FcntlArg, FdFlag};
use nix::pty::openpty;
use nix::sys::signal::{kill, signal, SigHandler, Signal};
use nix::sys::wait::{waitpid, WaitStatus};
use nix::unistd::setpgid;
use nix::unistd::Pid;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{timeout, Duration};

use crate::{
    broker_socket_path, debug_log, live_broker_server, BrokerToRunner, OutputStream,
    RegisteredCommand, RunnerToBroker, RUNNER_PROTOCOL_VERSION,
};

/// Upper bound on how long a finished command's output may keep flowing
/// before the result is returned without waiting for EOF. Only reached when an
/// orphaned grandchild keeps the PTY slave or an output pipe open past the
/// child's exit; in the normal case EOF arrives immediately and the result
/// returns right away.
const EOF_FALLBACK: Duration = Duration::from_millis(2000);

pub async fn run_register(mode: RegisteredCommand) -> Result<()> {
    debug_log(format!("starting registration for tool {}", mode.tool_name()));
    // mcp-register only ever talks to the broker (the broker fans out to every
    // registry). Locally that's the auto-started broker; over an ssh -R forward
    // it's the remote-side broker socket — same known path either way.
    let Some(broker) = live_broker_server() else {
        bail!(
            "no broker at {} — is a host-tools-mcp client running, or the socket forwarded?",
            broker_socket_path().display()
        );
    };
    debug_log(format!("registering via broker at {}", broker.socket_path.display()));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut connection = tokio::spawn(connection_task(broker.socket_path, mode, shutdown_rx));
    tokio::select! {
        joined = &mut connection => joined?,
        signal = tokio::signal::ctrl_c() => {
            signal.context("failed to wait for ctrl-c")?;
            let _ = shutdown_tx.send(true);
            // Let the task cancel its calls: returning now would drop the
            // runtime and abort it before the processes are killed.
            let _ = connection.await;
            Ok(())
        }
    }
}

async fn connection_task(
    socket_path: std::path::PathBuf,
    mode: RegisteredCommand,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<()> {
    let stream = UnixStream::connect(&socket_path)
        .await
        .with_context(|| format!("failed to connect to {}", socket_path.display()))?;
    debug_log(format!("connected to {}", socket_path.display()));
    let (reader, writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<RunnerToBroker>();

    let writer_task = tokio::spawn(async move {
        let mut writer = writer;
        while let Some(message) = outbound_rx.recv().await {
            let mut payload =
                serde_json::to_vec(&message).context("failed to encode runner message")?;
            payload.push(b'\n');
            writer
                .write_all(&payload)
                .await
                .context("failed to write runner message")?;
        }
        Ok::<(), anyhow::Error>(())
    });

    outbound_tx
        .send(RunnerToBroker::Register {
            version: RUNNER_PROTOCOL_VERSION,
            command: mode.clone(),
        })
        .map_err(|_| anyhow!("failed to queue the registration"))?;

    // Call tasks report through `events`; forwarding them from this loop keeps
    // `active_calls` in step with which calls are still running.
    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<RunnerToBroker>();
    let mut active_calls = HashMap::<String, ActiveCall>::new();
    let mut registration_complete = false;

    let outcome = loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_ok() && *shutdown_rx.borrow() {
                    break Ok(());
                }
            }
            maybe_event = events_rx.recv() => {
                let Some(event) = maybe_event else { continue; };
                if let RunnerToBroker::Exited { call_id, .. } | RunnerToBroker::Failed { call_id, .. } = &event {
                    active_calls.remove(call_id);
                }
                let _ = outbound_tx.send(event);
            }
            line = read_line(&mut reader) => {
                let Some(line) = line? else {
                    debug_log(format!("broker {} closed the connection", socket_path.display()));
                    break Ok(());
                };
                let message = serde_json::from_str::<BrokerToRunner>(&line).with_context(|| {
                    format!("failed to decode broker message {line:?} (are mcp-register and the broker the same version?)")
                })?;
                match message {
                    BrokerToRunner::Registered => {
                        registration_complete = true;
                        debug_log(format!("registration completed for {}", mode.tool_name()));
                    }
                    BrokerToRunner::Error { message } => break Err(anyhow!(message)),
                    BrokerToRunner::Run { call_id, args, timeout_ms, vt } => {
                        let (cancel_tx, cancel_rx) = oneshot::channel();
                        let handle = tokio::spawn(run_call(
                            mode.clone(),
                            call_id.clone(),
                            RunRequest { args, timeout_ms, vt },
                            cancel_rx,
                            events_tx.clone(),
                        ));
                        active_calls.insert(call_id, ActiveCall { cancel_tx, handle });
                    }
                    BrokerToRunner::Cancel { call_id } => {
                        if let Some(active_call) = active_calls.remove(&call_id) {
                            let _ = active_call.cancel_tx.send(());
                        }
                    }
                }
            }
        }
    };

    // Cancelling only fires each call's oneshot; the SIGTERM happens when the
    // call task is next polled. Wait for the tasks here, otherwise the process
    // can exit (dropping the runtime and aborting them) before the signal is
    // ever sent, leaving the child running as an orphan. The terminate helpers
    // are internally bounded; the timeout only guards a stuck wait.
    for handle in cancel_active_calls(&mut active_calls) {
        let _ = timeout(Duration::from_secs(5), handle).await;
    }

    drop(outbound_tx);
    let _ = writer_task.await;

    outcome?;
    if !registration_complete {
        bail!("registration did not complete for {}", socket_path.display());
    }
    debug_log("connection task finished cleanly");
    Ok(())
}

struct ActiveCall {
    cancel_tx: oneshot::Sender<()>,
    handle: JoinHandle<()>,
}

/// One call as the broker asked for it.
struct RunRequest {
    args: Vec<String>,
    timeout_ms: Option<u64>,
    vt: bool,
}

/// How the call's process ended.
struct Outcome {
    status: std::process::ExitStatus,
    timed_out: bool,
}

async fn run_call(
    mode: RegisteredCommand,
    call_id: String,
    request: RunRequest,
    mut cancel_rx: oneshot::Receiver<()>,
    events_tx: mpsc::UnboundedSender<RunnerToBroker>,
) {
    let report = match run_call_inner(&mode, request, &call_id, &mut cancel_rx, &events_tx).await {
        Ok(Some(outcome)) => RunnerToBroker::Exited {
            call_id,
            code: outcome.status.code(),
            signal: outcome.status.signal(),
            timed_out: outcome.timed_out,
        },
        // Cancelled: nobody is waiting for this call any more.
        Ok(None) => return,
        // Anything else (e.g. the program does not exist) must still answer
        // the call, or the client waits until its own timeout.
        Err(error) => {
            eprintln!("exit: error: {error:#}");
            RunnerToBroker::Failed {
                call_id,
                message: format!("{error:#}"),
            }
        }
    };
    let _ = events_tx.send(report);
}

async fn run_call_inner(
    mode: &RegisteredCommand,
    request: RunRequest,
    call_id: &str,
    cancel_rx: &mut oneshot::Receiver<()>,
    events_tx: &mpsc::UnboundedSender<RunnerToBroker>,
) -> Result<Option<Outcome>> {
    let (program, args) = command_argv(mode, request.args)?;
    eprintln!("exec: {}", format_command_for_log(&program, &args));

    let outcome = if request.vt {
        run_pty_command(&program, &args, request.timeout_ms, call_id, cancel_rx, events_tx).await?
    } else {
        run_piped_command(&program, &args, request.timeout_ms, call_id, cancel_rx, events_tx)
            .await?
    };
    let Some(outcome) = outcome else {
        return Ok(None);
    };

    if let Some(code) = outcome.status.code() {
        eprintln!("exit: code={code}");
    } else if let Some(signal) = outcome.status.signal() {
        eprintln!("exit: signal={signal}");
    } else {
        eprintln!("exit: unknown");
    }
    Ok(Some(outcome))
}

/// What to execute for a call: always this runner's own registered command.
/// The broker only contributes the caller's trailing arguments, and only to a
/// prefix, so it can never make the runner execute anything else.
fn command_argv(mode: &RegisteredCommand, args: Vec<String>) -> Result<(String, Vec<String>)> {
    match mode {
        RegisteredCommand::Shell { command } => {
            if !args.is_empty() {
                bail!("the shell tool takes no arguments");
            }
            Ok(("sh".to_string(), vec!["-c".to_string(), command.clone()]))
        }
        RegisteredCommand::ArgvPrefix { argv } => {
            let (program, fixed_args) = argv.split_first().context("empty command prefix")?;
            Ok((program.clone(), fixed_args.iter().cloned().chain(args).collect()))
        }
    }
}

async fn run_piped_command(
    program: &str,
    args: &[String],
    timeout_ms: Option<u64>,
    call_id: &str,
    cancel_rx: &mut oneshot::Receiver<()>,
    events_tx: &mpsc::UnboundedSender<RunnerToBroker>,
) -> Result<Option<Outcome>> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // `pre_exec` is unsafe by std contract (the closure runs in the forked child);
    // the body uses only async-signal-safe calls. Irreducible.
    #[allow(unsafe_code)]
    unsafe {
        command.pre_exec(|| {
            setpgid(Pid::from_raw(0), Pid::from_raw(0)).map_err(io::Error::other)?;
            signal(Signal::SIGTTOU, SigHandler::SigIgn).map_err(io::Error::other)?;
            signal(Signal::SIGTTIN, SigHandler::SigIgn).map_err(io::Error::other)?;
            signal(Signal::SIGTSTP, SigHandler::SigIgn).map_err(io::Error::other)?;
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to spawn {program}"))?;
    let process_group_id = child.id().context("missing child pid")? as i32;

    let stdout = child.stdout.take().context("missing child stdout")?;
    let stderr = child.stderr.take().context("missing child stderr")?;
    let (output_tx, mut output_rx) = mpsc::unbounded_channel::<OutputEvent>();

    let _stdout_handle = tokio::spawn(read_output_stream(
        stdout,
        OutputStream::Stdout,
        output_tx.clone(),
    ));
    let _stderr_handle = tokio::spawn(read_output_stream(
        stderr,
        OutputStream::Stderr,
        output_tx,
    ));

    collect_command_output(
        &mut child,
        process_group_id,
        timeout_ms,
        call_id,
        cancel_rx,
        events_tx,
        &mut output_rx,
    )
    .await
}

async fn run_pty_command(
    program: &str,
    args: &[String],
    timeout_ms: Option<u64>,
    call_id: &str,
    cancel_rx: &mut oneshot::Receiver<()>,
    events_tx: &mpsc::UnboundedSender<RunnerToBroker>,
) -> Result<Option<Outcome>> {
    let pty = openpty(None, None).context("failed to allocate PTY")?;
    // Keep the PTY fds out of unrelated concurrently spawned children: a leaked
    // slave fd would hold EOF back until that child exits. The intended child
    // still receives the slave via dup2, which clears CLOEXEC on its stdio.
    for fd in [&pty.master, &pty.slave] {
        fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))
            .context("failed to set CLOEXEC on PTY fd")?;
    }
    let master = File::from(pty.master);
    let slave = File::from(pty.slave);
    let slave_stdout = slave.try_clone().context("failed to clone PTY slave")?;
    let slave_stdin = slave.try_clone().context("failed to clone PTY slave")?;

    let mut command = StdCommand::new(program);
    command
        .args(args)
        .stdin(Stdio::from(slave_stdin))
        .stdout(Stdio::from(slave_stdout))
        .stderr(Stdio::from(slave));
    // `pre_exec` is unsafe by std contract (the closure runs in the forked child);
    // the body uses only async-signal-safe calls. Irreducible.
    #[allow(unsafe_code)]
    unsafe {
        command.pre_exec(|| {
            setpgid(Pid::from_raw(0), Pid::from_raw(0)).map_err(io::Error::other)?;
            Ok(())
        });
    }
    let child = command
        .spawn()
        .with_context(|| format!("failed to spawn {program}"))?;
    let process_group_id = child.id() as i32;
    let child_pid = Pid::from_raw(process_group_id);
    // Close the parent's copies of the PTY slave (held by `command`'s Stdio
    // handles): the master only reports EOF once every slave fd is closed, and
    // EOF is what tells us the output has been fully drained.
    drop(command);
    let (status_tx, mut status_rx) =
        mpsc::unbounded_channel::<io::Result<std::process::ExitStatus>>();
    let (output_tx, mut output_rx) = mpsc::unbounded_channel::<OutputEvent>();

    let wait_handle = thread::spawn(move || {
        let _ = status_tx.send(wait_for_pid(child_pid));
    });
    let _output_handle = thread::spawn(move || read_pty_stream(master, output_tx));
    let mut exit_status = None;
    let mut output_closed = false;
    let mut timed_out = false;
    let timeout_sleep =
        timeout_ms.map(|ms| Box::pin(tokio::time::sleep(Duration::from_millis(ms))));
    let mut timeout_sleep = timeout_sleep;
    // Armed when the child exits. EOF normally follows right after (the parent
    // holds no slave fds), so this only fires when something else — an orphaned
    // grandchild — still holds the PTY slave open after the child exited.
    let mut eof_fallback = None;

    while !(output_closed && exit_status.is_some()) {
        tokio::select! {
            maybe_status = status_rx.recv(), if exit_status.is_none() => {
                let status = maybe_status
                    .ok_or_else(|| anyhow!("PTY child wait channel closed unexpectedly"))?
                    .context("failed to wait for PTY child")?;
                exit_status = Some(status);
                eof_fallback = Some(Box::pin(tokio::time::sleep(EOF_FALLBACK)));
            }
            maybe_output = output_rx.recv(), if !output_closed => {
                match maybe_output {
                    Some(OutputEvent::Chunk(bytes)) => {
                        let _ = events_tx.send(RunnerToBroker::PtyOutput {
                            call_id: call_id.to_string(),
                            bytes,
                        });
                    }
                    Some(OutputEvent::Line { .. }) => {}
                    Some(OutputEvent::Closed) | None => {
                        output_closed = true;
                    }
                }
            }
            _ = async {
                if let Some(sleep) = eof_fallback.as_mut() {
                    sleep.await;
                }
            }, if eof_fallback.is_some() => {
                break;
            }
            _ = &mut *cancel_rx => {
                let _ = terminate_process_group_and_wait(process_group_id, &mut status_rx).await;
                eprintln!("exit: cancelled");
                let _ = wait_handle.join();
                return Ok(None);
            }
            _ = async {
                if let Some(sleep) = timeout_sleep.as_mut() {
                    sleep.await;
                }
            }, if timeout_sleep.is_some() => {
                timed_out = true;
                exit_status = Some(terminate_process_group_and_wait(process_group_id, &mut status_rx).await?);
                timeout_sleep = None;
                eof_fallback = Some(Box::pin(tokio::time::sleep(EOF_FALLBACK)));
            }
        }
    }

    let _ = wait_handle.join();
    Ok(Some(Outcome {
        status: exit_status.context("PTY child exited without status")?,
        timed_out,
    }))
}

async fn terminate_process_group_and_wait(
    process_group_id: i32,
    status_rx: &mut mpsc::UnboundedReceiver<io::Result<std::process::ExitStatus>>,
) -> Result<std::process::ExitStatus> {
    let _ = kill_process_group(process_group_id, Signal::SIGTERM);
    let term_status =
        if let Ok(Some(status)) = timeout(Duration::from_millis(1500), status_rx.recv()).await {
            Some(status.context("failed to wait for PTY child after SIGTERM")?)
        } else {
            None
        };

    let _ = kill_process_group(process_group_id, Signal::SIGKILL);
    if let Some(status) = term_status {
        return Ok(status);
    }

    let status = timeout(Duration::from_millis(1500), status_rx.recv())
        .await
        .context("timed out waiting for PTY child after SIGKILL")?
        .ok_or_else(|| anyhow!("PTY child wait channel closed unexpectedly"))?;
    status.context("failed to wait for PTY child after SIGKILL")
}

fn wait_for_pid(pid: Pid) -> io::Result<std::process::ExitStatus> {
    loop {
        match waitpid(pid, None).map_err(io::Error::other)? {
            WaitStatus::Exited(_, code) => {
                return Ok(std::process::ExitStatus::from_raw(code << 8));
            }
            WaitStatus::Signaled(_, signal, core_dumped) => {
                let raw = (signal as i32) | if core_dumped { 0x80 } else { 0 };
                return Ok(std::process::ExitStatus::from_raw(raw));
            }
            WaitStatus::Stopped(_, _)
            | WaitStatus::Continued(_)
            | WaitStatus::PtraceEvent(_, _, _)
            | WaitStatus::PtraceSyscall(_) => continue,
            WaitStatus::StillAlive => continue,
        }
    }
}

async fn collect_command_output(
    child: &mut tokio::process::Child,
    process_group_id: i32,
    timeout_ms: Option<u64>,
    call_id: &str,
    cancel_rx: &mut oneshot::Receiver<()>,
    events_tx: &mpsc::UnboundedSender<RunnerToBroker>,
    output_rx: &mut mpsc::UnboundedReceiver<OutputEvent>,
) -> Result<Option<Outcome>> {
    let mut exit_status = None;
    // Both stdout and stderr must reach EOF before the result is built:
    // breaking on the first stream's EOF can drop the other stream's
    // still-queued lines under load.
    let mut closed_streams = 0usize;
    let mut timed_out = false;
    let timeout_sleep =
        timeout_ms.map(|ms| Box::pin(tokio::time::sleep(Duration::from_millis(ms))));
    let mut timeout_sleep = timeout_sleep;
    // Armed when the child exits. Both pipes normally reach EOF right after,
    // so this only fires when an orphaned grandchild still holds a pipe open
    // past the child's exit.
    let mut eof_fallback = None;

    while !(closed_streams >= 2 && exit_status.is_some()) {
        tokio::select! {
            status = child.wait(), if exit_status.is_none() => {
                exit_status = Some(status.context("failed to wait for child")?);
                eof_fallback = Some(Box::pin(tokio::time::sleep(EOF_FALLBACK)));
            }
            maybe_output = output_rx.recv(), if closed_streams < 2 => {
                match maybe_output {
                    Some(OutputEvent::Line { stream, line }) => {
                        // Echo locally, so the runner's terminal shows the call.
                        match stream {
                            OutputStream::Stdout => println!("{line}"),
                            OutputStream::Stderr => eprintln!("{line}"),
                        }
                        let _ = events_tx.send(RunnerToBroker::Output {
                            call_id: call_id.to_string(),
                            stream,
                            line,
                        });
                    }
                    Some(OutputEvent::Chunk(_)) => {}
                    Some(OutputEvent::Closed) => {
                        closed_streams += 1;
                    }
                    None => {
                        closed_streams = 2;
                    }
                }
            }
            _ = async {
                if let Some(sleep) = eof_fallback.as_mut() {
                    sleep.await;
                }
            }, if eof_fallback.is_some() => {
                break;
            }
            _ = &mut *cancel_rx => {
                terminate_child(child, process_group_id).await;
                eprintln!("exit: cancelled");
                return Ok(None);
            }
            _ = async {
                if let Some(sleep) = timeout_sleep.as_mut() {
                    sleep.await;
                }
            }, if timeout_sleep.is_some() => {
                timed_out = true;
                terminate_child(child, process_group_id).await;
                exit_status = Some(child.wait().await.context("failed to wait for timed out child")?);
                timeout_sleep = None;
                eof_fallback = Some(Box::pin(tokio::time::sleep(EOF_FALLBACK)));
            }
        }
    }

    Ok(Some(Outcome {
        status: exit_status.context("child exited without status")?,
        timed_out,
    }))
}

fn format_command_for_log(program: &str, args: &[String]) -> String {
    std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .map(shell_escape)
        .collect::<Vec<_>>()
        .join(" ")
}

fn shell_escape(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"@%_-+=:,./".contains(&byte))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

#[derive(Debug)]
enum OutputEvent {
    /// A line from one of a plain call's pipes.
    Line { stream: OutputStream, line: String },
    /// Raw bytes from a VT call's PTY.
    Chunk(Vec<u8>),
    Closed,
}

async fn read_output_stream<T: tokio::io::AsyncRead + Unpin>(
    stream: T,
    kind: OutputStream,
    output_tx: mpsc::UnboundedSender<OutputEvent>,
) {
    let mut reader = BufReader::new(stream);
    loop {
        // Bytes, not `read_line`: that fails on invalid UTF-8, which ended the
        // stream, lost the rest and left the command to die of SIGPIPE.
        let mut line = Vec::new();
        match reader.read_until(b'\n', &mut line).await {
            Ok(0) => {
                let _ = output_tx.send(OutputEvent::Closed);
                break;
            }
            Ok(_) => {
                let _ = output_tx.send(OutputEvent::Line {
                    stream: kind,
                    line: String::from_utf8_lossy(&line)
                        .trim_end_matches(['\r', '\n'])
                        .to_string(),
                });
            }
            Err(_) => {
                let _ = output_tx.send(OutputEvent::Closed);
                break;
            }
        }
    }
}

fn read_pty_stream(mut master: File, output_tx: mpsc::UnboundedSender<OutputEvent>) {
    let mut buffer = [0u8; 4096];
    loop {
        match master.read(&mut buffer) {
            Ok(0) => {
                let _ = output_tx.send(OutputEvent::Closed);
                break;
            }
            Ok(read) => {
                let _ = output_tx.send(OutputEvent::Chunk(buffer[..read].to_vec()));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                let _ = output_tx.send(OutputEvent::Closed);
                break;
            }
        }
    }
}

async fn read_line<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<String>> {
    let mut line = String::new();
    let read = reader
        .read_line(&mut line)
        .await
        .context("failed to read line")?;
    if read == 0 {
        Ok(None)
    } else {
        Ok(Some(line.trim_end().to_string()))
    }
}

fn cancel_active_calls(active_calls: &mut HashMap<String, ActiveCall>) -> Vec<JoinHandle<()>> {
    active_calls
        .drain()
        .map(|(_, active_call)| {
            let _ = active_call.cancel_tx.send(());
            active_call.handle
        })
        .collect()
}

async fn terminate_child(child: &mut tokio::process::Child, process_group_id: i32) {
    let _ = kill(Pid::from_raw(process_group_id), Signal::SIGTERM);
    let _ = timeout(Duration::from_millis(1500), child.wait()).await;

    let _ = kill_process_group(process_group_id, Signal::SIGKILL);
    if timeout(Duration::from_millis(1500), child.wait())
        .await
        .is_ok()
    {
        return;
    }

    let _ = child.kill().await;
    let _ = child.wait().await;
}

fn kill_process_group(process_group_id: i32, signal: Signal) -> nix::Result<()> {
    kill(Pid::from_raw(-process_group_id), signal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// What a call reported, gathered from the events it sent.
    struct Collected {
        outcome: Outcome,
        stdout: String,
        stderr: String,
    }

    fn collect(outcome: Outcome, mut events_rx: mpsc::UnboundedReceiver<RunnerToBroker>) -> Collected {
        let (mut stdout, mut stderr, mut pty) = (Vec::new(), Vec::new(), Vec::new());
        while let Ok(event) = events_rx.try_recv() {
            match event {
                RunnerToBroker::Output { stream: OutputStream::Stdout, line, .. } => stdout.push(line),
                RunnerToBroker::Output { stream: OutputStream::Stderr, line, .. } => stderr.push(line),
                RunnerToBroker::PtyOutput { bytes, .. } => pty.extend(bytes),
                _ => {}
            }
        }
        let stdout = if pty.is_empty() {
            stdout.join("\n")
        } else {
            String::from_utf8_lossy(&pty).into_owned()
        };
        Collected { outcome, stdout, stderr: stderr.join("\n") }
    }

    async fn run_pty_script(script: &str) -> Collected {
        let (_cancel_tx, mut cancel_rx) = oneshot::channel();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let outcome = run_pty_command(
            "sh",
            &["-c".to_string(), script.to_string()],
            None,
            "test-call",
            &mut cancel_rx,
            &events_tx,
        )
        .await
        .expect("pty command should run")
        .expect("pty command was not cancelled");
        collect(outcome, events_rx)
    }

    // Regression for the mcp-bridge CI flake: output that reaches the PTY reader
    // only after the child's exit status was processed must not be dropped. The
    // backgrounded subshell outlives `sh` and writes 300ms after it exits — far
    // beyond the old fixed 50ms drain window.
    #[tokio::test]
    async fn pty_output_arriving_after_child_exit_is_captured() {
        let output = run_pty_script("(sleep 0.3; echo late-line) &").await;
        assert!(output.outcome.status.success());
        assert!(
            output.stdout.contains("late-line"),
            "output written after the child exited must be captured, got {:?}",
            output.stdout
        );
    }

    // The read loop must end via PTY EOF (all slave fds closed), not by burning
    // the whole fallback: if the parent's slave fds leak again, EOF never comes
    // and this takes EOF_FALLBACK.
    #[tokio::test]
    async fn pty_read_ends_via_eof_without_fallback_delay() {
        let started = Instant::now();
        let output = run_pty_script("echo hi").await;
        assert!(output.stdout.contains("hi"));
        assert!(
            started.elapsed() < EOF_FALLBACK,
            "a plain command must finish via EOF, not the fallback timer (took {:?})",
            started.elapsed()
        );
    }

    // A grandchild that keeps the PTY slave open must not stall the result
    // forever: the fallback returns the output collected so far.
    #[tokio::test]
    async fn pty_fallback_bounds_a_held_open_pty() {
        let started = Instant::now();
        let output = run_pty_script("echo hi; sleep 10 &").await;
        let elapsed = started.elapsed();
        assert!(output.outcome.status.success());
        assert!(output.stdout.contains("hi"));
        assert!(
            elapsed >= EOF_FALLBACK,
            "EOF cannot arrive while the grandchild holds the PTY (took {elapsed:?})"
        );
        assert!(
            elapsed < Duration::from_secs(8),
            "the fallback must bound the wait (took {elapsed:?})"
        );
    }

    async fn run_piped_script(script: &str) -> Collected {
        let (_cancel_tx, mut cancel_rx) = oneshot::channel();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let outcome = run_piped_command(
            "sh",
            &["-c".to_string(), script.to_string()],
            None,
            "test-call",
            &mut cancel_rx,
            &events_tx,
        )
        .await
        .expect("piped command should run")
        .expect("piped command was not cancelled");
        collect(outcome, events_rx)
    }

    // Regression: with two independent pipes, EOF on one stream while the
    // other still has data in flight must not end collection. The grandchild
    // closes its stdout copy 200ms after the parent exited (so the stdout EOF
    // is processed with the exit status already known) and only then writes
    // to stderr — breaking on the first stream's EOF would drop the line.
    #[tokio::test]
    async fn piped_stderr_arriving_after_stdout_eof_is_captured() {
        let output =
            run_piped_script("( sleep 0.2; exec >&-; sleep 0.3; echo late-err >&2 ) &").await;
        assert!(output.outcome.status.success());
        assert!(
            output.stderr.contains("late-err"),
            "stderr written after stdout closed must be captured, got {:?}",
            output.stderr
        );
    }

    // The collection loop must end via EOF on both pipes, not by burning the
    // whole fallback.
    #[tokio::test]
    async fn piped_read_ends_via_eof_without_fallback_delay() {
        let started = Instant::now();
        let output = run_piped_script("echo out; echo err >&2").await;
        assert!(output.stdout.contains("out"));
        assert!(output.stderr.contains("err"));
        assert!(
            started.elapsed() < EOF_FALLBACK,
            "a plain command must finish via EOF, not the fallback timer (took {:?})",
            started.elapsed()
        );
    }

    // A grandchild that keeps the pipes open must not stall the result
    // forever: the fallback returns the output collected so far.
    #[tokio::test]
    async fn piped_fallback_bounds_held_open_pipes() {
        let started = Instant::now();
        let output = run_piped_script("echo hi; sleep 10 &").await;
        let elapsed = started.elapsed();
        assert!(output.outcome.status.success());
        assert!(output.stdout.contains("hi"));
        assert!(
            elapsed >= EOF_FALLBACK,
            "EOF cannot arrive while the grandchild holds the pipes (took {elapsed:?})"
        );
        assert!(
            elapsed < Duration::from_secs(8),
            "the fallback must bound the wait (took {elapsed:?})"
        );
    }

    // The broker only ever contributes trailing arguments to a prefix: a shell
    // command runs exactly as registered and refuses extra arguments.
    #[test]
    fn argv_is_built_from_the_registered_command_only() {
        let shell = RegisteredCommand::shell("echo a && echo b".into()).unwrap();
        assert_eq!(
            command_argv(&shell, Vec::new()).unwrap(),
            ("sh".to_string(), vec!["-c".to_string(), "echo a && echo b".to_string()])
        );
        assert!(command_argv(&shell, vec!["; rm -rf /".into()]).is_err());

        let prefix = RegisteredCommand::argv_prefix(vec!["git".into(), "log".into()]).unwrap();
        assert_eq!(
            command_argv(&prefix, vec!["-n".into(), "1".into()]).unwrap(),
            ("git".to_string(), vec!["log".to_string(), "-n".to_string(), "1".to_string()])
        );
    }
}
