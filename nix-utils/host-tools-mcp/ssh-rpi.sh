# ssh-rpi — ssh-mcp to the rpi, over dumbpipe (iroh) instead of a direct TCP dial.
#
# The Pi runs `dumbpipe listen-tcp` in front of sshd, so this works from any network
# and needs no ~/.ssh/config entry: the user is fixed here, and since the ProxyCommand
# carries the connection, `rpi` is never resolved — it's only the known_hosts key.
#
# Extra args follow the destination (ssh accepts options there), so ssh-mcp's
# `-- command` works too, e.g.:
#   ssh-rpi -L 8080:8080
#   ssh-rpi -v
#   ssh-rpi -- mcp-register --prefix journalctl
set -euo pipefail

# The ticket is stable (the Pi pins its IROH_SECRET); env overrides the file.
ticket_file="${XDG_CONFIG_HOME:-$HOME/.config}/ssh-rpi/dumbpipe-ticket"
ticket="${RPI_DUMBPIPE_TICKET:-$(cat "$ticket_file")}"

exec ssh-mcp -o "ProxyCommand=dumbpipe connect $ticket" nixos@rpi "$@"
