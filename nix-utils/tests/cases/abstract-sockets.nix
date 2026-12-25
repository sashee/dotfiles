# Machinery case: abstract-namespace unix sockets. They have no filesystem path, so
# the mount rules (protectedPaths, --ro-bind / /) can't hide them. Two mechanisms do:
# --unshare-net (network = false: a private abstract namespace) and the runner's
# Landlock scope (every tool unless share_abstract_sockets = true). So:
#   A. a host listener is unreachable from network=false (ECONNREFUSED: not in its
#      netns) and from network=true (EPERM: the scope), and reachable only with the
#      share_abstract_sockets opt-out. The errno pins WHICH mechanism blocked it.
#   B. a sandbox can still use abstract sockets it creates itself (the scope only
#      covers sockets created outside the sandbox).
#   C. no host abstract listener on the machine under test (X11's @/tmp/.X11-unix/X0,
#      ksmserver's @/tmp/.ICE-unix/<pid>, ...) is reachable from a network=true sandbox.
# Probed under ../probe-tools profiles, run by store path (see seccomp.nix).
{ pkgs }:
let
  probes = import ./probes.nix { inherit pkgs; };
  probeTools = import ../probe-tools { inherit pkgs; };
  node = "${pkgs.nodejs}/bin/node";
  python = "${pkgs.python3}/bin/python3";
  under = tool: cmd: "${probeTools.shell tool} -c '${cmd}'";
  connectHost = tool: under tool "${node} ${probes.abstractConnect} nsr-abs";
  selfConnect = tool: under tool "${node} ${probes.abstractSelfConnect} nsr-self";
  audit = tool: under tool "${python} -I ${probes.auditAbstractReachable}";
in
{
  testScript = ''
    import json

    # Plant a listener in the HOST netns (skip-sandbox node = unsandboxed).
    run_user("(__NIX_UTILS_SKIP_SANDBOX=true ${node} ${probes.abstractServer} nsr-abs >/tmp/nsr-abs.log 2>&1 & echo $! > /tmp/nsr-abs.pid)")
    machine.wait_until_succeeds("grep -q '@nsr-abs' /proc/net/unix")

    # --- A: which profiles reach the host listener, and what blocks the others ---
    out = run_user("${connectHost "probe-net-abstract"}").strip()
    assert out == "connected", f"share_abstract_sockets should reach the host abstract socket: {out!r}"
    out = run_user("${connectHost "probe-net"}").strip()
    assert out == "ERR:EPERM", f"network=true should be blocked by the Landlock scope (EPERM): {out!r}"
    out = run_user("${connectHost "probe-default"}").strip()
    assert out == "ERR:ECONNREFUSED", f"network=false should not even see it (own netns): {out!r}"

    # --- B: the sandbox's own abstract sockets still work ---
    out = run_user("${selfConnect "probe-net"}").strip()
    assert out == "connected", f"network=true sandbox should reach its own abstract socket: {out!r}"
    out = run_user("${selfConnect "probe-default"}").strip()
    assert out == "connected", f"network=false sandbox should reach its own abstract socket: {out!r}"

    # --- C: nothing on the host is reachable from a network=true sandbox ---
    # The opt-out reaching @nsr-abs proves the audit can see and reach host listeners,
    # so an empty `reachable` under probe-net is the scope, not a blind audit.
    ref = json.loads(run_user("${audit "probe-net-abstract"}"))
    assert "@nsr-abs" in ref["reachable"], f"audit should reach @nsr-abs with the opt-out: {ref}"
    res = json.loads(run_user("${audit "probe-net"}"))
    assert "@nsr-abs" in res["listeners"], f"a network=true sandbox should still SEE host listeners: {res}"
    assert not res["reachable"], (
        "network=true sandbox can reach host abstract-namespace listeners "
        f"(Landlock scope not applied?): {res['reachable']}"
    )

    run_user("kill $(cat /tmp/nsr-abs.pid) 2>/dev/null || true")
    run_user("rm -f /tmp/nsr-abs.pid /tmp/nsr-abs.log")
    machine.wait_until_succeeds("! grep -q '@nsr-abs' /proc/net/unix")
  '';
}
