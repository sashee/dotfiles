//! The `mcp-register` command line: parse argv / read the command, then hand it
//! to the runner. A library module (not the bin's body) so the parent crate can
//! ship the very same CLI as its own `mcp-register` bin for its integration tests.

use std::io::{IsTerminal, Read, Write};

use anyhow::{bail, Context, Result};

use crate::{register::run_register, RegisteredCommand};

const USAGE: &str = "usage:
  mcp-register                                read a shell command from stdin (or a prompt)
                                              and register it; the caller cannot add arguments
  mcp-register --prefix <command> [args...]   register an argv prefix; the caller appends
                                              arguments of its choosing";

/// What the command line asks for. A prefix lets the caller append arbitrary arguments,
/// so it takes an explicit flag rather than being inferred from "any arguments given".
enum Invocation {
    Help,
    Stdin,
    Prefix(Vec<String>),
}

fn parse_args(args: &[String]) -> Result<Invocation> {
    match args {
        [] => Ok(Invocation::Stdin),
        [flag] if flag == "-h" || flag == "--help" => Ok(Invocation::Help),
        [flag] if flag == "--prefix" => bail!("--prefix needs a command\n{USAGE}"),
        // Everything after --prefix is the prefix verbatim, like `env`/`exec`.
        [flag, prefix @ ..] if flag == "--prefix" => Ok(Invocation::Prefix(prefix.to_vec())),
        [first, ..] => bail!(
            "unexpected argument {first:?}: to register a fixed command, pipe it on stdin or \
             paste it at the prompt (the shell would split `&&`, pipes etc. out of argv)\n{USAGE}"
        ),
    }
}

// The command is read from stdin, not argv: the interactive shell would parse
// `&&`, pipes, redirects etc. out of an argv invocation before we ever see them.
fn read_command() -> Result<String> {
    let mut stdin = std::io::stdin();
    let mut input = String::new();
    if stdin.is_terminal() {
        eprint!("command: ");
        std::io::stderr().flush()?;
        stdin.read_line(&mut input).context("failed to read command")?;
    } else {
        stdin
            .read_to_string(&mut input)
            .context("failed to read command")?;
    }
    Ok(input.trim().to_string())
}

// Single-threaded on purpose: one thread instead of one worker per core, and a
// smaller binary, which matters on the small boxes this runs on. It works because
// nothing blocks the runtime — the blocking `waitpid` and PTY reads run on their
// own `std::thread`s (see `register`). Keep it that way: on this runtime a
// blocking call in async code stalls every call (and Ctrl-C), and
// `block_in_place` panics.
#[tokio::main(flavor = "current_thread")]
pub async fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let mode = match parse_args(&args)? {
        Invocation::Help => {
            println!("{USAGE}");
            return Ok(());
        }
        Invocation::Stdin => {
            let command = read_command()?;
            if command.is_empty() {
                bail!("no command given");
            }
            RegisteredCommand::shell(command).context("invalid command")?
        }
        Invocation::Prefix(argv) => {
            RegisteredCommand::argv_prefix(argv).context("invalid command prefix")?
        }
    };
    run_register(mode).await
}
