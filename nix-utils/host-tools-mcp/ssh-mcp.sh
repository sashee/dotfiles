# ssh-mcp — ssh with this machine's host-tools-mcp broker socket reverse-forwarded,
# so mcp-register on the remote registers tools with the agents running here.
#
#   ssh-mcp [ssh args…] destination [-- command…]
#
# Everything before `--` goes to ssh unchanged (port, key, -J, ProxyCommand, …), so a
# transport is layered on top rather than built in: ssh-rpi is ssh-mcp plus a dumbpipe
# ProxyCommand. With no command you get an interactive login shell; with one, it runs
# instead (no TTY unless you pass -t), e.g. `ssh-mcp host -- mcp-register --prefix cat`.
#
# The broker socket has to end up at the NESTED path ${TMPDIR:-/tmp}/host-tools-mcp/
# broker.sock on the remote, because that's where mcp-register looks (and a sandboxed
# mcp-register only sees that bind-mounted dir). But `ssh -R` binds the forward BEFORE
# the remote command runs, and that dir is gone after a reboot (/tmp is tmpfs). So:
#   - forward to a UNIQUE FLAT path under /tmp — /tmp always exists (no pre-created dir
#     needed) and the unique name never collides with a stale leftover socket;
#   - then the remote setup script (which runs AFTER the bind) makes the dir and MOVES
#     the forwarded socket into the nested path; see ssh-mcp-setup.sh.
# One ssh connection (one agent ack), no ControlMaster, no server-side config.
#
# Remote steps are POSIX sh scripts kept as files beside this one ($setup_script is set
# by the nix wrapper) and sent INLINE as `sh -c '<script>' ssh-mcp args…` via
# remote_sh, so nothing is written to the remote fs. A further trip — e.g. a preflight
# probe that prints key=value facts for this side to decide on before connecting for
# real — is one more `ssh "${ssh_args[@]}" "$(remote_sh "$probe_script")"` ahead of the
# final exec; each trip is its own connection (one more agent ack).
set -euo pipefail
: "${setup_script:?must be set (the nix wrapper sets it)}"

# Quote one word for a POSIX shell: wrap it in '…', turning each ' into '\''.
q() { printf "'%s'" "${1//\'/\'\\\'\'}"; }

# The remote command that runs script file $1 under `sh -c`, with the remaining
# arguments as its $1, $2, …
remote_sh() {
	local script=$1
	shift
	local cmd arg
	cmd="sh -c $(q "$(<"$script")") ssh-mcp"
	for arg in "$@"; do cmd+=" $(q "$arg")"; done
	printf '%s' "$cmd"
}

# Where our broker listens on THIS machine — the -R forward's local target.
local_broker="${TMPDIR:-/tmp}/host-tools-mcp/broker.sock"

# Split our args at `--`: ssh's before it, the remote command after (joined like ssh
# joins its own command words).
ssh_args=()
while (($#)) && [[ $1 != -- ]]; do
	ssh_args+=("$1")
	shift
done
cmd=""
if (($#)); then
	shift
	cmd="$*"
fi

# Unique flat remote bind path (always bindable, collision-free across reconnects).
fwd="/tmp/.htm-fwd-$$-${RANDOM}${RANDOM}.sock"

# An interactive shell needs a TTY; a command gets one only if the caller passes -t.
tty=()
if [[ -z $cmd ]]; then tty=(-t); fi

exec ssh \
	-o ExitOnForwardFailure=yes \
	-o "RemoteForward=$fwd $local_broker" \
	"${tty[@]}" \
	"${ssh_args[@]}" \
	"$(remote_sh "$setup_script" "$fwd" "$cmd")"
