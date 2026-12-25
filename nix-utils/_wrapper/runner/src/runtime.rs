use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use nix::unistd::{Gid, Uid};
use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};
use signal_hook::iterator::{Handle as SignalHandle, Signals};

use glob::Pattern;
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule,
};

use crate::config::{DbusProxyConfig, DevConfig, LiveDev, MountRule, RunnerConfig};
use crate::error::RunnerError;

static NEXT_PROXY_ID: AtomicU64 = AtomicU64::new(0);
const SECCOMP_FD: i32 = 3;
const MACHINE_ID_FD: i32 = 4;
const DEBUG_LOG_DIR: &str = "/tmp/nix-utils-debug";

struct ProxyHandle {
    socket_path: String,
    source_bus_path: String,
    child: Child,
}

struct ProxyGuard {
    proxies: Vec<ProxyHandle>,
}

struct SignalForwarder {
    handle: SignalHandle,
    thread: Option<JoinHandle<()>>,
}

impl ProxyGuard {
    fn from_vec(proxies: Vec<ProxyHandle>) -> Self {
        Self { proxies }
    }

    fn iter(&self) -> std::slice::Iter<'_, ProxyHandle> {
        self.proxies.iter()
    }
}

impl Drop for ProxyGuard {
    fn drop(&mut self) {
        for proxy in &mut self.proxies {
            let _ = proxy.cleanup();
        }
    }
}

impl Drop for SignalForwarder {
    fn drop(&mut self) {
        self.handle.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl ProxyHandle {
    fn cleanup(&mut self) -> Result<(), RunnerError> {
        let _ = self.child.kill();
        let _ = self.child.wait();

        match fs::remove_file(&self.socket_path) {
            Ok(_) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(RunnerError::RemovePath {
                path: self.socket_path.clone().into(),
                source,
            }),
        }
    }
}

pub fn run(config: RunnerConfig, passthrough_args: Vec<OsString>) -> Result<i32, RunnerError> {
    let host_env = host_env_map();
    let blocked_socket_families = config
        .seccomp
        .as_ref()
        .map(|s| s.blocked_socket_families.clone())
        .unwrap_or_default();
    let use_seccomp = !blocked_socket_families.is_empty();

    let mut proxies = Vec::new();
    for proxy in &config.dbus.proxies {
        proxies.push(start_dbus_proxy(
            proxy,
            &config.dbus.proxy_bin,
            &config.program_name,
            &host_env,
        )?);
    }
    let proxies = ProxyGuard::from_vec(proxies);

    let proxy_pids = Arc::new(Mutex::new(
        proxies
            .iter()
            .map(|p| p.child.id() as i32)
            .collect::<Vec<i32>>(),
    ));

    let mut bwrap_args: Vec<String> = config
        .bwrap
        .args
        .iter()
        .map(|arg| expand_value(arg, &host_env))
        .collect::<Result<Vec<_>, _>>()?;

    for arg in &mut bwrap_args {
        *arg = replace_runtime_tokens(arg);
    }

    if config.bwrap.add_tmpdir_tmpfs {
        let tmpdir = host_env.get("TMPDIR").map(|s| s.as_str()).unwrap_or("");
        if !tmpdir.is_empty() && tmpdir != "/tmp" {
            bwrap_args.push("--tmpfs".to_string());
            bwrap_args.push(tmpdir.to_string());
        }
    }

    if config.restrict_to_git_root {
        let restrict_path = find_git_root_or_cwd();
        if !config.quiet {
            eprintln!(
                "[{}] Restricting to folder: {}",
                config.program_name, restrict_path
            );
        }
        bwrap_args.push("--bind".to_string());
        bwrap_args.push(restrict_path.clone());
        bwrap_args.push(restrict_path);
    }

    let (dev_bind_args, dev_block_mounts) = dev_launch_rules(&config)?;
    bwrap_args.extend(dev_bind_args);

    let mut mounts = config.mounts.clone();
    mounts.extend(dev_block_mounts);

    ensure_mount_targets(&mounts, &host_env, &config.optional_env_vars)?;

    append_mount_args(&mut bwrap_args, &mounts, &host_env, &config.optional_env_vars)?;

    for proxy in proxies.iter() {
        bwrap_args.push("--bind".to_string());
        bwrap_args.push(proxy.socket_path.clone());
        bwrap_args.push(proxy.source_bus_path.clone());
    }

    if use_seccomp {
        bwrap_args.push("--seccomp".to_string());
        bwrap_args.push(SECCOMP_FD.to_string());
    }

    // Unless the tool opts into the real machine-id, give it a fresh random one
    // bound over /etc/machine-id (a deeper path than the base `--ro-bind / /`,
    // so it wins). Data is fed via an inherited fd, like the seccomp filter.
    // Skip it when an ancestor sandbox already bound /etc/machine-id (it's then a
    // separate mount): re-binding over a bwrap bind-data mount fails with ENOENT,
    // and the ancestor's random id is already inherited via `--ro-bind / /`.
    let machine_id_file = if config.real_machine_id || machine_id_already_mounted() {
        None
    } else {
        let file = create_machine_id_fd()?;
        bwrap_args.push("--ro-bind-data".to_string());
        bwrap_args.push(MACHINE_ID_FD.to_string());
        bwrap_args.push("/etc/machine-id".to_string());
        Some(file)
    };

    let command_bin = expand_value(&config.command.bin, &host_env)?;
    let command_args = config
        .command
        .args
        .iter()
        .map(|arg| expand_value(arg, &host_env))
        .collect::<Result<Vec<_>, _>>()?;

    let mut cmd = Command::new(&config.bwrap.bin);
    cmd.args(&bwrap_args);
    cmd.arg(command_bin);
    cmd.args(command_args);
    cmd.args(passthrough_args);

    if config.debug_bwrap {
        let rendered = std::iter::once(config.bwrap.bin.as_str())
            .chain(bwrap_args.iter().map(String::as_str))
            .chain(std::iter::once(config.command.bin.as_str()))
            .chain(config.command.args.iter().map(String::as_str))
            .map(shell_escape)
            .collect::<Vec<_>>()
            .join(" ");
        eprintln!("[{}] bwrap argv: {}", config.program_name, rendered);
    }

    let seccomp_file = if use_seccomp {
        let seccomp_file = build_seccomp_filter_fd(&blocked_socket_families)?;
        let target_fd = SECCOMP_FD;
        let source_fd = seccomp_file.as_raw_fd();
        // `pre_exec` is unsafe by std contract (the closure runs in the forked child);
        // the body uses only async-signal-safe syscalls. Irreducible.
        #[allow(unsafe_code)]
        unsafe {
            cmd.pre_exec(move || {
                let rc = nix::libc::dup2(source_fd, target_fd);
                if rc == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    let flags = nix::libc::fcntl(target_fd, nix::libc::F_GETFD);
                    if flags == -1 {
                        return Err(std::io::Error::last_os_error());
                    }

                    let clear_rc = nix::libc::fcntl(
                        target_fd,
                        nix::libc::F_SETFD,
                        flags & !nix::libc::FD_CLOEXEC,
                    );
                    if clear_rc == -1 {
                        return Err(std::io::Error::last_os_error());
                    }

                    Ok(())
                }
            });
        }

        Some(seccomp_file)
    } else {
        None
    };

    if let Some(file) = &machine_id_file {
        let target_fd = MACHINE_ID_FD;
        let source_fd = file.as_raw_fd();
        // `pre_exec` is unsafe by std contract (the closure runs in the forked child);
        // the body uses only async-signal-safe syscalls. Irreducible.
        #[allow(unsafe_code)]
        unsafe {
            cmd.pre_exec(move || {
                let rc = nix::libc::dup2(source_fd, target_fd);
                if rc == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                let flags = nix::libc::fcntl(target_fd, nix::libc::F_GETFD);
                if flags == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                let clear_rc = nix::libc::fcntl(
                    target_fd,
                    nix::libc::F_SETFD,
                    flags & !nix::libc::FD_CLOEXEC,
                );
                if clear_rc == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let signal_thread = install_signal_forwarders(proxy_pids.clone())?;

    // Last step before spawning: everything started earlier (the dbus proxies, the
    // signal thread) stays outside the Landlock domain, while bwrap and the sandbox
    // inherit it from this thread.
    if !config.share_abstract_sockets {
        scope_abstract_unix_sockets()?;
    }

    let mut child = cmd.spawn().map_err(|source| RunnerError::SpawnProcess {
        program: config.bwrap.bin.clone(),
        source,
    })?;

    if let Ok(mut pids) = proxy_pids.lock() {
        pids.push(child.id() as i32);
    }

    drop(seccomp_file);
    drop(machine_id_file);

    let status = child.wait().map_err(|source| RunnerError::WaitProcess {
        program: config.bwrap.bin.clone(),
        source,
    })?;

    drop(signal_thread);

    if let Some(code) = status.code() {
        Ok(code)
    } else if let Some(signal) = status.signal() {
        Err(RunnerError::TerminatedBySignal {
            program: config.command.bin,
            signal,
        })
    } else {
        Ok(1)
    }
}

/// Puts the calling thread (and so every process it spawns from now on) in a Landlock
/// domain that blocks connecting to abstract-namespace unix sockets created outside it.
/// Abstract sockets have no filesystem path, so the mount rules can't hide them; only a
/// separate netns (`network = false`) or this scope can. A network=true tool otherwise
/// reaches every host listener, e.g. the X server's `@/tmp/.X11-unix/X0` even though
/// `/tmp/.X11-unix` is a protected path.
///
/// Sockets created inside the sandbox stay reachable to it. Side effects of any
/// Landlock domain: connect() to a host abstract socket fails with EPERM (libxcb only
/// falls back to the path socket on ENOENT/ECONNREFUSED, so X11 breaks: hence the
/// opt-out), and ptrace-class access (/proc/<pid>/environ, cwd, ...) to processes
/// outside the domain is denied. A nested sandbox can't undo an ancestor's domain.
///
/// HardRequirement: fails closed on kernels without the scope (Linux < 6.12).
pub(crate) fn scope_abstract_unix_sockets() -> Result<(), RunnerError> {
    use landlock::{CompatLevel, Compatible, Ruleset, RulesetAttr, Scope};

    Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .scope(Scope::AbstractUnixSocket)
        .and_then(|ruleset| ruleset.create())
        .and_then(|ruleset| ruleset.restrict_self())
        .map(|_| ())
        .map_err(|e| RunnerError::Landlock(e.to_string()))
}

/// Compiles a seccomp filter that returns `EACCES` from `socket(family, ..)` for each
/// blocked family and allows everything else. Pure (no fds, no syscalls) so the filter
/// logic and byte layout are unit-testable on their own.
fn compile_socket_filter(blocked_socket_families: &[i32]) -> Result<BpfProgram, RunnerError> {
    let rules = blocked_socket_families
        .iter()
        .map(|family| {
            // socket()'s first argument is the address family (a 32-bit int).
            let cond = SeccompCondition::new(
                0,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::Eq,
                *family as u64,
            )
            .map_err(|e| RunnerError::Seccomp(format!("seccomp condition: {e}")))?;
            SeccompRule::new(vec![cond])
                .map_err(|e| RunnerError::Seccomp(format!("seccomp rule: {e}")))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut rule_map: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    rule_map.insert(nix::libc::SYS_socket, rules);

    let arch = std::env::consts::ARCH
        .try_into()
        .map_err(|e| RunnerError::Seccomp(format!("unsupported seccomp arch: {e}")))?;

    let filter = SeccompFilter::new(
        rule_map,
        SeccompAction::Allow,                           // syscalls with no matching rule
        SeccompAction::Errno(nix::libc::EACCES as u32), // a blocked socket(family)
        arch,
    )
    .map_err(|e| RunnerError::Seccomp(format!("seccomp filter: {e}")))?;

    BpfProgram::try_from(filter)
        .map_err(|e| RunnerError::Seccomp(format!("seccomp compile: {e}")))
}

/// Serializes a compiled cBPF program to the raw `struct sock_filter` byte layout the
/// kernel (and bwrap's `--seccomp`) expect: 8 bytes per instruction — `code` (u16),
/// `jt` (u8), `jf` (u8), `k` (u32), native-endian. Byte-identical to what libseccomp's
/// `seccomp_export_bpf` wrote.
fn serialize_bpf(program: &BpfProgram) -> Vec<u8> {
    program
        .iter()
        .flat_map(|insn| {
            let mut bytes = Vec::with_capacity(8);
            bytes.extend_from_slice(&insn.code.to_ne_bytes());
            bytes.push(insn.jt);
            bytes.push(insn.jf);
            bytes.extend_from_slice(&insn.k.to_ne_bytes());
            bytes
        })
        .collect()
}

fn build_seccomp_filter_fd(blocked_socket_families: &[i32]) -> Result<fs::File, RunnerError> {
    let program = compile_socket_filter(blocked_socket_families)?;
    let bytes = serialize_bpf(&program);

    let mut filter_file = create_memfd("nix-sandbox-seccomp")?;
    filter_file.write_all(&bytes).map_err(|source| {
        RunnerError::Seccomp(format!("failed to write seccomp filter: {source}"))
    })?;
    filter_file.seek(SeekFrom::Start(0)).map_err(|source| {
        RunnerError::Seccomp(format!("failed to rewind seccomp filter file: {source}"))
    })?;

    Ok(filter_file)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum DevEntryKind {
    Dir,
    Symlink,
    Other,
}

/// One top-level /dev entry as seen at launch.
#[derive(Debug, Clone)]
struct DevEntry {
    name: String,
    kind: DevEntryKind,
}

/// The launch-time /dev work for the two pattern modes: bwrap args binding the
/// allowed devices into the private /dev (allowlist), or block mounts masking the
/// rest of the live host /dev (live). Empty for the other modes.
fn dev_launch_rules(
    config: &RunnerConfig,
) -> Result<(Vec<String>, Vec<MountRule>), RunnerError> {
    let baseline: HashSet<&str> = config.fake_dev_entries.iter().map(String::as_str).collect();
    match &config.dev {
        DevConfig::Allowlist(patterns) => Ok((
            dev_allowlist_bind_args(&compile_dev_patterns(patterns)?, &baseline, &read_dev_entries()?),
            Vec::new(),
        )),
        DevConfig::Live(LiveDev { live }) => Ok((
            Vec::new(),
            dev_live_block_mounts(&compile_dev_patterns(live)?, &baseline, &read_dev_entries()?),
        )),
        DevConfig::Disabled | DevConfig::Enabled(_) => Ok((Vec::new(), Vec::new())),
    }
}

fn compile_dev_patterns(patterns: &[String]) -> Result<Vec<Pattern>, RunnerError> {
    patterns
        .iter()
        .map(|pattern| {
            Pattern::new(pattern).map_err(|err| {
                RunnerError::InvalidConfig(format!(
                    "invalid dev allowlist pattern {pattern}: {err}"
                ))
            })
        })
        .collect()
}

fn read_dev_entries() -> Result<Vec<DevEntry>, RunnerError> {
    let open_err = |source| RunnerError::OpenFile {
        path: "/dev".into(),
        source,
    };
    fs::read_dir("/dev")
        .map_err(open_err)?
        .map(|entry| {
            let entry = entry.map_err(open_err)?;
            let file_type = entry.file_type().map_err(open_err)?;
            let kind = if file_type.is_symlink() {
                DevEntryKind::Symlink
            } else if file_type.is_dir() {
                DevEntryKind::Dir
            } else {
                DevEntryKind::Other
            };
            Ok(entry.file_name().to_str().map(|name| DevEntry {
                name: name.to_string(),
                kind,
            }))
        })
        .filter_map(Result::transpose)
        .collect()
}

/// Allowlist mode: `--dev-bind-try` for each matching entry, on top of bwrap's
/// private `--dev /dev`. Baseline names are never bound, even if a pattern matches
/// them: those come from bwrap, and binding the host's would re-import its
/// terminals (pts, ptmx) or shared memory (shm).
fn dev_allowlist_bind_args(
    patterns: &[Pattern],
    baseline: &HashSet<&str>,
    entries: &[DevEntry],
) -> Vec<String> {
    entries
        .iter()
        .filter(|entry| !baseline.contains(entry.name.as_str()))
        .map(|entry| format!("/dev/{}", entry.name))
        .filter(|path| patterns.iter().any(|pattern| pattern.matches(path)))
        .flat_map(|path| ["--dev-bind-try".to_string(), path.clone(), path])
        .collect()
}

/// Live mode: block mounts for each entry of the (whole, live) host /dev that is
/// neither a baseline node nor a match. Symlinks are left alone: they only point
/// at nodes, which are masked themselves.
fn dev_live_block_mounts(
    patterns: &[Pattern],
    baseline: &HashSet<&str>,
    entries: &[DevEntry],
) -> Vec<MountRule> {
    entries
        .iter()
        .filter(|entry| entry.kind != DevEntryKind::Symlink)
        .filter(|entry| !baseline.contains(entry.name.as_str()))
        .map(|entry| (format!("/dev/{}", entry.name), entry.kind))
        .filter(|(path, _)| !patterns.iter().any(|pattern| pattern.matches(path)))
        .map(|(path, kind)| MountRule {
            path,
            perm: "block".to_string(),
            r#type: if kind == DevEntryKind::Dir { "dir" } else { "file" }.to_string(),
            source: None,
            mkdir: false,
        })
        .collect()
}

/// Creates a `MFD_CLOEXEC` anonymous in-memory file and hands back a `File`. The nix
/// wrapper returns an `OwnedFd`, so the fd is tracked safely and closed on drop — no
/// raw `memfd_create`/`from_raw_fd` needed.
fn create_memfd(name: &str) -> Result<fs::File, RunnerError> {
    let fd = nix::sys::memfd::memfd_create(name, nix::sys::memfd::MFdFlags::MFD_CLOEXEC)
        .map_err(|source| RunnerError::Seccomp(format!("memfd_create failed: {source}")))?;
    Ok(fs::File::from(fd))
}

/// Generates a fresh random systemd machine-id (32 lowercase hex chars +
/// newline, the format systemd/D-Bus require) and returns a sealed memfd
/// holding it, rewound to the start, for bwrap's `--ro-bind-data`.
fn create_machine_id_fd() -> Result<fs::File, RunnerError> {
    let mut bytes = [0u8; 16];
    let mut urandom = fs::File::open("/dev/urandom").map_err(|source| RunnerError::OpenFile {
        path: "/dev/urandom".into(),
        source,
    })?;
    urandom
        .read_exact(&mut bytes)
        .map_err(|source| RunnerError::OpenFile {
            path: "/dev/urandom".into(),
            source,
        })?;

    let mut contents = String::with_capacity(33);
    for b in bytes {
        contents.push_str(&format!("{b:02x}"));
    }
    contents.push('\n');

    let mut file = create_memfd("nix-sandbox-machineid")?;
    file.write_all(contents.as_bytes())
        .map_err(|source| RunnerError::OpenFile {
            path: "machine-id memfd".into(),
            source,
        })?;
    file.seek(SeekFrom::Start(0))
        .map_err(|source| RunnerError::OpenFile {
            path: "machine-id memfd".into(),
            source,
        })?;
    Ok(file)
}

/// True if `/etc/machine-id` is already a separate mount (different device than
/// its parent `/etc`) — i.e. an ancestor sandbox already randomized it. Re-binding
/// over a bwrap bind-data mount fails, and the ancestor's id is already visible
/// via `--ro-bind / /`, so a nested sandbox should inherit rather than re-mask.
fn machine_id_already_mounted() -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata("/etc/machine-id"), fs::metadata("/etc")) {
        (Ok(machine_id), Ok(etc)) => machine_id.dev() != etc.dev(),
        _ => false,
    }
}

fn start_dbus_proxy(
    cfg: &DbusProxyConfig,
    proxy_bin: &str,
    program_name: &str,
    host_env: &HashMap<String, String>,
) -> Result<ProxyHandle, RunnerError> {
    let mut proxy_cmd = Command::new(if proxy_bin.is_empty() {
        "xdg-dbus-proxy"
    } else {
        proxy_bin
    });

    let source_bus_path = expand_path_value(&cfg.source_bus_path, host_env)?;
    let socket_path = cfg
        .proxy_socket_path
        .as_deref()
        .map(|path| expand_path_value(path, host_env))
        .transpose()?
        .unwrap_or_else(default_proxy_socket_path);

    proxy_cmd.arg(format!("unix:path={source_bus_path}"));
    proxy_cmd.arg(&socket_path);
    proxy_cmd.arg("--filter");
    proxy_cmd.stdin(Stdio::null());

    if cfg.log {
        proxy_cmd.arg("--log");

        fs::create_dir_all(DEBUG_LOG_DIR).map_err(|source| RunnerError::CreateDir {
            path: DEBUG_LOG_DIR.into(),
            source,
        })?;

        let log_path = dbus_log_path(program_name, &source_bus_path);
        let log_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_path)
            .map_err(|source| RunnerError::OpenFile {
                path: log_path.clone().into(),
                source,
            })?;

        let log_file_for_stdout = log_file
            .try_clone()
            .map_err(|source| RunnerError::OpenFile {
                path: log_path.clone().into(),
                source,
            })?;

        proxy_cmd.stdout(Stdio::from(log_file_for_stdout));
        proxy_cmd.stderr(Stdio::from(log_file));
    } else {
        proxy_cmd.stdout(Stdio::null());
        proxy_cmd.stderr(Stdio::null());
    }

    for name in &cfg.talk {
        proxy_cmd.arg(format!("--talk={name}"));
    }

    for name in &cfg.own {
        proxy_cmd.arg(format!("--own={name}"));
    }

    for name in &cfg.see {
        proxy_cmd.arg(format!("--see={name}"));
    }

    for (name, iface) in &cfg.call {
        proxy_cmd.arg(format!("--call={name}={iface}"));
    }

    for (name, iface) in &cfg.broadcast {
        proxy_cmd.arg(format!("--broadcast={name}={iface}"));
    }

    let child = proxy_cmd
        .spawn()
        .map_err(|source| RunnerError::SpawnProcess {
            program: if proxy_bin.is_empty() {
                "xdg-dbus-proxy".to_string()
            } else {
                proxy_bin.to_string()
            },
            source,
        })?;

    wait_for_socket(&socket_path)?;

    Ok(ProxyHandle {
        socket_path,
        source_bus_path,
        child,
    })
}

fn wait_for_socket(socket_path: &str) -> Result<(), RunnerError> {
    let max_tries = 500;
    for _ in 0..max_tries {
        if Path::new(socket_path).exists() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }

    Err(RunnerError::InvalidConfig(format!(
        "timed out waiting for dbus proxy socket: {socket_path}"
    )))
}

fn host_env_map() -> HashMap<String, String> {
    std::env::vars().collect()
}

fn append_mount_args(
    args: &mut Vec<String>,
    mounts: &[MountRule],
    host_env: &HashMap<String, String>,
    optional_env_vars: &[String],
) -> Result<(), RunnerError> {
    for mount in mounts {
        if references_missing_optional_env_var(&mount.path, host_env, optional_env_vars) {
            continue;
        }

        let path = expand_path_value(&mount.path, host_env)?;
        match mount.perm.as_str() {
            "rw" => {
                if let Some(source) = &mount.source {
                    args.push("--bind-try".to_string());
                    args.push(expand_path_value(source, host_env)?);
                    args.push(path);
                } else {
                    args.push("--bind-try".to_string());
                    args.push(path.clone());
                    args.push(path);
                }
            }
            "ro" => {
                if let Some(source) = &mount.source {
                    args.push("--ro-bind-try".to_string());
                    args.push(expand_path_value(source, host_env)?);
                    args.push(path);
                } else {
                    args.push("--ro-bind-try".to_string());
                    args.push(path.clone());
                    args.push(path);
                }
            }
            "block" => {
                if !Path::new(&path).exists() {
                    continue;
                }

                if mount.r#type == "file" {
                    args.push("--ro-bind".to_string());
                    args.push("/dev/null".to_string());
                    args.push(path);
                } else {
                    args.push("--tmpfs".to_string());
                    args.push(path);
                }
            }
            _ => {}
        }
    }

    Ok(())
}

fn ensure_mount_targets(
    mounts: &[MountRule],
    host_env: &HashMap<String, String>,
    optional_env_vars: &[String],
) -> Result<(), RunnerError> {
    for mount in mounts {
        if !mount.mkdir || mount.source.is_some() {
            continue;
        }

        if references_missing_optional_env_var(&mount.path, host_env, optional_env_vars) {
            continue;
        }

        let path = expand_path_value(&mount.path, host_env)?;
        match mount.r#type.as_str() {
            "dir" => {
                fs::create_dir_all(&path).map_err(|source| RunnerError::CreateDir {
                    path: path.into(),
                    source,
                })?;
            }
            "file" => {
                if let Some(parent) = Path::new(&path).parent() {
                    fs::create_dir_all(parent).map_err(|source| RunnerError::CreateDir {
                        path: parent.into(),
                        source,
                    })?;
                }
                // touch: create if missing, never truncate an existing file
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .map_err(|source| RunnerError::OpenFile {
                        path: path.into(),
                        source,
                    })?;
            }
            _ => {}
        }
    }

    Ok(())
}

fn expand_path_value(
    input: &str,
    env_map: &HashMap<String, String>,
) -> Result<String, RunnerError> {
    expand_value(input, env_map)
}

fn references_env_var(input: &str, name: &str) -> bool {
    [format!("${name}"), format!("${{{name}}}")]
        .iter()
        .any(|needle| input.contains(needle))
}

/// Variables that are allowed to be unset: a mount referencing one of these is
/// skipped entirely rather than erroring (headless session has no
/// `WAYLAND_DISPLAY`, a session with no ssh-agent has no `SSH_AUTH_SOCK`).
/// The list comes from `optionalEnvVars` in `consts.nix`. Every other referenced
/// variable must be defined; see `expand_value`.
fn references_missing_optional_env_var(
    input: &str,
    env_map: &HashMap<String, String>,
    optional_env_vars: &[String],
) -> bool {
    optional_env_vars
        .iter()
        .any(|name| references_env_var(input, name) && !env_map.contains_key(name.as_str()))
}

fn lookup_var<'a>(
    name: &str,
    env_map: &'a HashMap<String, String>,
) -> Result<&'a str, RunnerError> {
    env_map
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| RunnerError::UndefinedVariable {
            name: name.to_string(),
        })
}

/// Substitutes `$VAR` / `${VAR}` from `env_map`. A reference to an undefined
/// variable is a hard error (fail-closed) rather than an empty string. `$$`
/// escapes a literal `$`.
fn expand_value(input: &str, env_map: &HashMap<String, String>) -> Result<String, RunnerError> {
    let mut out = String::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }

        if i + 1 >= chars.len() {
            out.push('$');
            i += 1;
            continue;
        }

        // `$$` escapes a literal `$`.
        if chars[i + 1] == '$' {
            out.push('$');
            i += 2;
            continue;
        }

        if chars[i + 1] == '{' {
            let mut j = i + 2;
            while j < chars.len() && chars[j] != '}' {
                j += 1;
            }
            if j >= chars.len() {
                out.push('$');
                i += 1;
                continue;
            }
            let key: String = chars[(i + 2)..j].iter().collect();
            out.push_str(lookup_var(&key, env_map)?);
            i = j + 1;
            continue;
        }

        let mut j = i + 1;
        while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
            j += 1;
        }

        if j == i + 1 {
            out.push('$');
            i += 1;
            continue;
        }

        let key: String = chars[(i + 1)..j].iter().collect();
        out.push_str(lookup_var(&key, env_map)?);
        i = j;
    }

    Ok(out)
}

fn replace_runtime_tokens(input: &str) -> String {
    match input {
        "__CURRENT_UID__" => Uid::current().as_raw().to_string(),
        "__CURRENT_GID__" => Gid::current().as_raw().to_string(),
        _ => input.to_string(),
    }
}

fn default_proxy_socket_path() -> String {
    let next_id = NEXT_PROXY_ID.fetch_add(1, Ordering::Relaxed);
    format!(
        "/tmp/dbus-proxy-{}-{}-{}.sock",
        process::id(),
        thread_id_fragment(),
        next_id
    )
}

fn thread_id_fragment() -> String {
    format!("{:?}", thread::current().id()).replace(['(', ')', ' '], "")
}

fn current_dir_fallback() -> String {
    std::env::current_dir()
        .ok()
        .and_then(|p| p.to_str().map(|s| s.to_string()))
        .unwrap_or_else(|| "/".to_string())
}

fn find_git_root_or_cwd() -> String {
    let cwd = match std::env::current_dir() {
        Ok(path) => path,
        Err(_) => return "/".to_string(),
    };

    resolve_restrict_path(&cwd)
}

/// Walks up from `cwd` to the nearest ancestor containing a `.git` entry and
/// returns it; if none is found, returns `cwd` unchanged.
fn resolve_restrict_path(cwd: &Path) -> String {
    let mut current = cwd;
    loop {
        if current.join(".git").exists() {
            return current
                .to_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| current_dir_fallback());
        }

        match current.parent() {
            Some(parent) => current = parent,
            None => {
                return cwd
                    .to_str()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| current_dir_fallback());
            }
        }
    }
}

fn install_signal_forwarders(
    proxy_pids: Arc<Mutex<Vec<i32>>>,
) -> Result<SignalForwarder, RunnerError> {
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP, SIGQUIT])
        .map_err(|source| RunnerError::SignalSetup { source })?;
    let handle = signals.handle();

    let thread = thread::spawn(move || {
        for signal_num in signals.forever() {
            let signal = match Signal::try_from(signal_num) {
                Ok(signal) => signal,
                Err(_) => continue,
            };

            let pids = match proxy_pids.lock() {
                Ok(pids) => pids.clone(),
                Err(_) => Vec::new(),
            };

            for pid in pids {
                if pid > 0 {
                    let _ = kill(Pid::from_raw(pid), signal);
                }
            }
        }
    });

    Ok(SignalForwarder {
        handle,
        thread: Some(thread),
    })
}

fn dbus_log_path(program_name: &str, source_bus_path: &str) -> String {
    format!(
        "{}/{}-dbus-{}.log",
        DEBUG_LOG_DIR,
        sanitize_for_filename(program_name),
        sanitize_for_filename(source_bus_path)
    )
}

fn sanitize_for_filename(input: &str) -> String {
    input
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn shell_escape(input: &str) -> String {
    if !input.is_empty()
        && input
            .bytes()
            .all(|b| matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'_' | b'-' | b':' | b'='))
    {
        return input.to_string();
    }

    let escaped = input.replace('\'', "'\"'\"'");
    format!("'{}'", escaped)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::error::RunnerError;

    use super::*;

    // Each cBPF instruction is exactly one `struct sock_filter` = 8 bytes.
    const SOCK_FILTER_LEN: usize = 8;

    #[test]
    fn compiles_filter_for_blocked_families() {
        let program = compile_socket_filter(&[nix::libc::AF_INET, nix::libc::AF_INET6])
            .expect("filter should compile");
        assert!(
            !program.is_empty(),
            "blocking families must yield a non-empty program"
        );
    }

    #[test]
    fn compiles_allow_only_filter_for_empty_families() {
        // No blocked families: still a valid (allow-everything) program. Guards the edge
        // case so an empty list never panics or produces garbage.
        let program = compile_socket_filter(&[]).expect("empty filter should compile");
        let bytes = serialize_bpf(&program);
        assert_eq!(bytes.len() % SOCK_FILTER_LEN, 0);
    }

    #[test]
    fn serialized_filter_is_a_valid_sock_filter_array() {
        let program =
            compile_socket_filter(&[nix::libc::AF_INET]).expect("filter should compile");
        let bytes = serialize_bpf(&program);
        assert!(!bytes.is_empty(), "filter bytes must be non-empty");
        assert_eq!(
            bytes.len() % SOCK_FILTER_LEN,
            0,
            "filter bytes must be a whole number of sock_filter records"
        );
        assert_eq!(
            bytes.len() / SOCK_FILTER_LEN,
            program.len(),
            "one 8-byte record per instruction"
        );
    }

    #[test]
    fn serialize_preserves_instruction_fields() {
        let program =
            compile_socket_filter(&[nix::libc::AF_INET]).expect("filter should compile");
        let bytes = serialize_bpf(&program);
        // Re-read the first record and confirm the round-trip packing matches the source
        // instruction (code/jt/jf/k), i.e. the layout bwrap reads back.
        let first = &program[0];
        assert_eq!(&bytes[0..2], &first.code.to_ne_bytes());
        assert_eq!(bytes[2], first.jt);
        assert_eq!(bytes[3], first.jf);
        assert_eq!(&bytes[4..8], &first.k.to_ne_bytes());
    }

    fn env_map() -> HashMap<String, String> {
        HashMap::from([
            ("HOME".to_string(), "/home/test".to_string()),
            ("XDG_RUNTIME_DIR".to_string(), "/run/user/123".to_string()),
            (
                "SSH_AUTH_SOCK".to_string(),
                "/tmp/ssh-agent.sock".to_string(),
            ),
        ])
    }

    fn optional_env_vars() -> Vec<String> {
        vec!["WAYLAND_DISPLAY".to_string(), "SSH_AUTH_SOCK".to_string()]
    }

    #[test]
    fn expands_xdg_runtime_dir_path() {
        assert_eq!(
            expand_path_value("$XDG_RUNTIME_DIR/bus", &env_map()).unwrap(),
            "/run/user/123/bus"
        );
    }

    #[test]
    fn expands_braced_xdg_runtime_dir_path() {
        assert_eq!(
            expand_path_value("${XDG_RUNTIME_DIR}/bus", &env_map()).unwrap(),
            "/run/user/123/bus"
        );
    }

    #[test]
    fn expands_home_path() {
        assert_eq!(
            expand_path_value("$HOME/.config", &env_map()).unwrap(),
            "/home/test/.config"
        );
    }

    #[test]
    fn expands_other_runtime_path_vars() {
        assert_eq!(
            expand_path_value("$SSH_AUTH_SOCK", &env_map()).unwrap(),
            "/tmp/ssh-agent.sock"
        );
    }

    #[test]
    fn detects_missing_optional_wayland_display_path() {
        assert!(references_missing_optional_env_var(
            "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY",
            &env_map(),
            &optional_env_vars()
        ));
    }

    #[test]
    fn detects_missing_optional_ssh_auth_sock_path() {
        let mut env = env_map();
        env.remove("SSH_AUTH_SOCK");
        assert!(references_missing_optional_env_var(
            "$SSH_AUTH_SOCK",
            &env,
            &optional_env_vars()
        ));
        // Present means not "missing optional" -> caller proceeds to expand it.
        assert!(!references_missing_optional_env_var(
            "$SSH_AUTH_SOCK",
            &env_map(),
            &optional_env_vars()
        ));
    }

    #[test]
    fn var_not_in_optional_list_is_not_treated_as_optional() {
        let mut env = env_map();
        env.remove("SSH_AUTH_SOCK");
        // With an empty optional list, a missing var is required (not skipped).
        assert!(!references_missing_optional_env_var(
            "$SSH_AUTH_SOCK",
            &env,
            &[]
        ));
    }

    #[test]
    fn errors_when_referenced_variable_is_undefined() {
        let err = expand_path_value("$NOPE/bus", &env_map()).unwrap_err();
        assert!(matches!(err, RunnerError::UndefinedVariable { name } if name == "NOPE"));
    }

    #[test]
    fn errors_when_xdg_runtime_dir_is_missing() {
        let err = expand_path_value("$XDG_RUNTIME_DIR/bus", &HashMap::new()).unwrap_err();
        assert!(
            matches!(err, RunnerError::UndefinedVariable { name } if name == "XDG_RUNTIME_DIR")
        );
    }

    #[test]
    fn double_dollar_escapes_literal_dollar() {
        assert_eq!(
            expand_value("$$HOME/$HOME", &env_map()).unwrap(),
            "$HOME//home/test"
        );
    }

    // --- append_mount_args: the mount rule -> bwrap arg translation ---

    fn mount(path: &str, perm: &str, ty: &str, source: Option<&str>) -> MountRule {
        MountRule {
            path: path.to_string(),
            perm: perm.to_string(),
            r#type: ty.to_string(),
            source: source.map(|s| s.to_string()),
            mkdir: false,
        }
    }

    fn run_mounts(mounts: &[MountRule]) -> Result<Vec<String>, RunnerError> {
        let mut args = Vec::new();
        append_mount_args(&mut args, mounts, &env_map(), &optional_env_vars())?;
        Ok(args)
    }

    #[test]
    fn rw_mount_without_source_binds_path_to_itself() {
        assert_eq!(
            run_mounts(&[mount("/data", "rw", "dir", None)]).unwrap(),
            vec!["--bind-try", "/data", "/data"]
        );
    }

    #[test]
    fn rw_mount_with_source_binds_source_to_path() {
        assert_eq!(
            run_mounts(&[mount("/data", "rw", "dir", Some("/src"))]).unwrap(),
            vec!["--bind-try", "/src", "/data"]
        );
    }

    #[test]
    fn ro_mount_uses_ro_bind_try() {
        assert_eq!(
            run_mounts(&[mount("/data", "ro", "dir", None)]).unwrap(),
            vec!["--ro-bind-try", "/data", "/data"]
        );
        assert_eq!(
            run_mounts(&[mount("/data", "ro", "dir", Some("/src"))]).unwrap(),
            vec!["--ro-bind-try", "/src", "/data"]
        );
    }

    #[test]
    fn block_dir_on_existing_path_uses_tmpfs() {
        assert_eq!(
            run_mounts(&[mount("/", "block", "dir", None)]).unwrap(),
            vec!["--tmpfs", "/"]
        );
    }

    #[test]
    fn block_file_on_existing_path_binds_dev_null() {
        // /dev/null exists and is a non-directory node.
        assert_eq!(
            run_mounts(&[mount("/dev/null", "block", "file", None)]).unwrap(),
            vec!["--ro-bind", "/dev/null", "/dev/null"]
        );
    }

    #[test]
    fn block_on_nonexistent_path_is_skipped() {
        assert!(run_mounts(&[mount("/nonexistent-zzz-12345", "block", "dir", None)])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn mount_referencing_missing_optional_var_is_skipped() {
        // env_map() has no WAYLAND_DISPLAY, which is in the optional list.
        assert!(
            run_mounts(&[mount("$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY", "rw", "file", None)])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn mount_path_is_expanded_from_env() {
        assert_eq!(
            run_mounts(&[mount("$XDG_RUNTIME_DIR/wl", "rw", "dir", None)]).unwrap(),
            vec!["--bind-try", "/run/user/123/wl", "/run/user/123/wl"]
        );
    }

    #[test]
    fn mount_with_undefined_required_var_errors() {
        let err = run_mounts(&[mount("$NOPE/x", "rw", "dir", None)]).unwrap_err();
        assert!(matches!(err, RunnerError::UndefinedVariable { name } if name == "NOPE"));
    }

    // --- /dev allowlist (private /dev + binds) and live (host /dev + masks) ---

    fn dev_entry(name: &str, kind: DevEntryKind) -> DevEntry {
        DevEntry {
            name: name.to_string(),
            kind,
        }
    }

    fn dev_entries() -> Vec<DevEntry> {
        vec![
            dev_entry("null", DevEntryKind::Other),
            dev_entry("pts", DevEntryKind::Dir),
            dev_entry("ptmx", DevEntryKind::Other),
            dev_entry("shm", DevEntryKind::Dir),
            dev_entry("kvm", DevEntryKind::Other),
            dev_entry("ttyUSB0", DevEntryKind::Other),
            dev_entry("ttyS0", DevEntryKind::Other),
            dev_entry("mem", DevEntryKind::Other),
            dev_entry("input", DevEntryKind::Dir),
            dev_entry("rtc", DevEntryKind::Symlink),
        ]
    }

    fn baseline() -> HashSet<&'static str> {
        HashSet::from(["null", "pts", "ptmx", "shm"])
    }

    fn patterns(globs: &[&str]) -> Vec<Pattern> {
        compile_dev_patterns(&globs.iter().map(|g| g.to_string()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn allowlist_binds_only_matching_entries() {
        assert_eq!(
            dev_allowlist_bind_args(&patterns(&["/dev/ttyUSB*", "/dev/kvm"]), &baseline(), &dev_entries()),
            vec![
                "--dev-bind-try", "/dev/kvm", "/dev/kvm",
                "--dev-bind-try", "/dev/ttyUSB0", "/dev/ttyUSB0",
            ]
        );
    }

    #[test]
    fn allowlist_never_binds_host_baseline_nodes() {
        // "/dev/pt*" matches pts and ptmx, but those must stay bwrap's private ones.
        assert!(
            dev_allowlist_bind_args(&patterns(&["/dev/pt*", "/dev/sh*", "/dev/null"]), &baseline(), &dev_entries())
                .is_empty()
        );
    }

    #[test]
    fn live_masks_everything_but_baseline_matches_and_symlinks() {
        let masked: Vec<(String, String)> =
            dev_live_block_mounts(&patterns(&["/dev/ttyUSB*", "/dev/kvm"]), &baseline(), &dev_entries())
                .into_iter()
                .inspect(|m| assert_eq!(m.perm, "block"))
                .map(|m| (m.path, m.r#type))
                .collect();
        assert_eq!(
            masked,
            vec![
                ("/dev/ttyS0".to_string(), "file".to_string()),
                ("/dev/mem".to_string(), "file".to_string()),
                ("/dev/input".to_string(), "dir".to_string()),
            ]
        );
    }

    #[test]
    fn invalid_dev_pattern_is_rejected() {
        assert!(matches!(
            compile_dev_patterns(&["/dev/[".to_string()]),
            Err(RunnerError::InvalidConfig(_))
        ));
    }

    // --- pure helpers ---

    #[test]
    fn replace_runtime_tokens_replaces_uid_and_gid() {
        assert_eq!(
            replace_runtime_tokens("__CURRENT_UID__"),
            Uid::current().as_raw().to_string()
        );
        assert_eq!(
            replace_runtime_tokens("__CURRENT_GID__"),
            Gid::current().as_raw().to_string()
        );
    }

    #[test]
    fn replace_runtime_tokens_only_matches_whole_string() {
        assert_eq!(
            replace_runtime_tokens("uid=__CURRENT_UID__"),
            "uid=__CURRENT_UID__"
        );
        assert_eq!(replace_runtime_tokens("plain"), "plain");
    }

    #[test]
    fn shell_escape_leaves_simple_strings_unquoted() {
        assert_eq!(shell_escape("/nix/store/abc-1.2.3"), "/nix/store/abc-1.2.3");
        assert_eq!(shell_escape("KEY=value_1"), "KEY=value_1");
    }

    #[test]
    fn shell_escape_quotes_and_escapes_special_strings() {
        assert_eq!(shell_escape("a b"), "'a b'");
        assert_eq!(shell_escape("it's"), "'it'\"'\"'s'");
        assert_eq!(shell_escape(""), "''");
    }

    #[test]
    fn sanitize_for_filename_replaces_disallowed_chars() {
        assert_eq!(sanitize_for_filename("a-b_c1"), "a-b_c1");
        assert_eq!(sanitize_for_filename("unix:path=/run/bus"), "unix_path__run_bus");
    }

    // --- Tier 2: filesystem-touching helpers (tempdirs) ---

    fn unique_temp_dir() -> String {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir()
            .join(format!("nsr-test-{}-{}", std::process::id(), n))
            .to_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn ensure_mount_targets_creates_dir_when_mkdir_set() {
        let base = unique_temp_dir();
        let target = format!("{base}/sub/dir");
        let mut m = mount(&target, "rw", "dir", None);
        m.mkdir = true;
        ensure_mount_targets(&[m], &env_map(), &optional_env_vars()).unwrap();
        assert!(Path::new(&target).is_dir());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ensure_mount_targets_creates_file_and_parent_when_mkdir_set() {
        let base = unique_temp_dir();
        let target = format!("{base}/.ssh/known_hosts");
        let mut m = mount(&target, "rw", "file", None);
        m.mkdir = true;
        ensure_mount_targets(&[m], &env_map(), &optional_env_vars()).unwrap();
        assert!(Path::new(&target).is_file());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ensure_mount_targets_does_not_truncate_existing_file() {
        let base = unique_temp_dir();
        let target = format!("{base}/known_hosts");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(&target, b"github.com ssh-ed25519 AAAA\n").unwrap();
        let mut m = mount(&target, "rw", "file", None);
        m.mkdir = true;
        ensure_mount_targets(&[m], &env_map(), &optional_env_vars()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "github.com ssh-ed25519 AAAA\n"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ensure_mount_targets_skips_when_mkdir_unset() {
        let base = unique_temp_dir();
        let target = format!("{base}/nope");
        ensure_mount_targets(&[mount(&target, "rw", "dir", None)], &env_map(), &optional_env_vars())
            .unwrap();
        assert!(!Path::new(&target).exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_restrict_path_finds_git_root() {
        let base = unique_temp_dir();
        let repo = format!("{base}/a/b");
        let nested = format!("{repo}/c/d");
        std::fs::create_dir_all(format!("{repo}/.git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(resolve_restrict_path(Path::new(&nested)), repo);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_restrict_path_without_git_returns_input() {
        let base = unique_temp_dir();
        let leaf = format!("{base}/x/y");
        std::fs::create_dir_all(&leaf).unwrap();
        assert_eq!(resolve_restrict_path(Path::new(&leaf)), leaf);
        let _ = std::fs::remove_dir_all(&base);
    }

    // --- machine-id generation ---

    fn read_machine_id_fd() -> String {
        use std::io::Read;
        let mut file = create_machine_id_fd().unwrap();
        let mut contents = String::new();
        file.read_to_string(&mut contents).unwrap();
        contents
    }

    #[test]
    fn machine_id_fd_has_valid_systemd_format() {
        let contents = read_machine_id_fd();
        // systemd machine-id: 32 lowercase hex chars + trailing newline.
        assert_eq!(contents.len(), 33, "expected 32 hex chars + newline");
        assert!(contents.ends_with('\n'));
        let id = contents.trim_end();
        assert_eq!(id.len(), 32);
        assert!(
            id.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "machine-id must be 32 lowercase hex chars, got {id}"
        );
    }

    #[test]
    fn machine_id_fd_is_random_each_call() {
        assert_ne!(read_machine_id_fd(), read_machine_id_fd());
    }
}
