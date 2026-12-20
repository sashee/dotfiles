# Remote side of ssh-mcp: runs on the remote under `sh -c` (sent inline, never copied
# there) once the reverse forward is bound.
#   $1  the forwarded broker socket, at its unique flat path under /tmp
#   $2  the command to run; empty for an interactive login shell
# POSIX sh, and keep it free of backslashes: it travels inside single quotes, which a
# fish login shell on the remote would read differently.
set -eu
fwd=$1
cmd=$2

# Move the socket to where mcp-register looks. A rename keeps the bound socket live at
# its new path, now inside the dir a sandboxed mcp-register sees. `mv -f` replaces any
# stale broker.sock, so setup is idempotent and self-healing: no exit-cleanup trap
# needed (a trap wouldn't fire on SIGKILL/power loss anyway; the next connection just
# overwrites the leftover). mv is a plain rename as long as the flat path and the
# broker dir share a filesystem, which holds when both are under /tmp.
dir="${TMPDIR:-/tmp}/host-tools-mcp"
mkdir -p "$dir"
mv -f "$fwd" "$dir/broker.sock"

# A command runs in a login shell too, so it sees the same PATH as an interactive
# session (plain ssh would use a non-login shell, which can miss profile-added dirs).
shell="${SHELL:-/bin/sh}"
if [ -n "$cmd" ]; then
	exec "$shell" -lc "$cmd"
fi
exec "$shell" -l
