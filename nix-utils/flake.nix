{
  description = "nix-utils: sandboxed tool wrappers (scripts-env) and their NixOS VM tests";

  # The ONLY place package sets come from; ./lib.nix and ./tests take them as
  # explicit arguments. Bumped nightly by .github/workflows/update-flake.yml.
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
    unstable.url = "github:NixOS/nixpkgs/nixos-unstable";
    # Imported as plain Nix (default.nix), not as a flake: its flake only adds its
    # own nixpkgs + flake-utils inputs on top of the same file.
    nixgl = {
      url = "github:nix-community/nixGL";
      flake = false;
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      unstable,
      nixgl,
    }:
    let
      inherit (nixpkgs) lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      importPkgs =
        system: src:
        import src {
          inherit system;
          config.allowUnfree = true;
          overlays = [ ];
        };
      # Everything lib.nix needs for one system.
      envArgs =
        system:
        let
          pkgs = importPkgs system nixpkgs;
          isAarch64 = pkgs.stdenv.hostPlatform.isAarch64;
        in
        {
          inherit pkgs;
          unstable = importPkgs system unstable;
          # nixGL provides x86-only Intel/nvidia GL wrappers; nothing to wrap on
          # aarch64, so pass null (chromium/vkquake fall back to the unwrapped binary).
          nixgl = if isAarch64 then null else import nixgl { inherit pkgs; };
          # Only tor-browser is genuinely x86-only in nixpkgs; keep everything else
          # that builds on aarch64.
          skip = lib.optional isAarch64 "tor-browser";
        };
      forAllSystems = f: lib.genAttrs systems (system: f system (envArgs system));
    in
    {
      #   nix build ./nix-utils        # -> ./result (the env only, no VM tests)
      packages = forAllSystems (
        _system: args:
        let
          scripts-env = import ./lib.nix args;
        in
        {
          inherit scripts-env;
          default = scripts-env;
          # Just the runner, for a remote box that only registers commands:
          #   nix build ./nix-utils#mcp-register
          mcp-register = import ./host-tools-mcp/mcp-register.nix { inherit (args) pkgs; };
        }
      );

      # The env plus every NixOS VM test. CI builds each one on its own runner:
      #   nix build ./nix-utils#checks.x86_64-linux.sandbox
      #   nix flake check ./nix-utils             # all of them, current system
      checks = forAllSystems (
        system:
        { pkgs, unstable, ... }:
        let
          scripts-env = self.packages.${system}.scripts-env;
        in
        { inherit scripts-env; }
        # The already-built env, so the tools-smoke test launches every tool
        # without rebuilding it (and with the same nixgl as the real env).
        // import ./tests {
          inherit pkgs unstable;
          fullEnv = scripts-env;
        }
      );
    };
}
