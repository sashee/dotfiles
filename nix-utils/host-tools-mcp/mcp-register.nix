# The standalone runner: just the `mcp-register` binary, for a box that only
# registers commands over a forwarded broker socket (a router, the Pi). Built from
# ./crate/mcp-register alone, with its own Cargo.lock, so it vendors and compiles
# only the runner's few deps (tokio, nix, serde) — no rmcp, vt100 or chrono — and
# runs only the runner's unit tests, not the broker/server suite. Edits to the
# parent crate don't invalidate it either: rustSrc copies just this subdir.
#
# The remote side needs nothing else: the broker and the MCP server run on the
# laptop. Use it from the flake (`#mcp-register`) or import this file with the
# box's own pkgs.
{ pkgs }:
let
	rustSrc = import ../rust-src.nix { inherit pkgs; };
in
pkgs.rustPlatform.buildRustPackage {
	pname = "mcp-register";
	version = "0.1.0";
	src = rustSrc "host-tools-mcp/crate/mcp-register";
	sourceRoot = "nix-utils/host-tools-mcp/crate/mcp-register";
	cargoLock = {
		lockFile = ./crate/mcp-register/Cargo.lock;
	};
	doCheck = true;
	meta.mainProgram = "mcp-register";
}
