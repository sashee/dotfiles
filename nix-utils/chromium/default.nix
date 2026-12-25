{
	pkgs,
	nixgl,
}:
let
	launcher = import ../launcher.nix { inherit pkgs; };
	chromiumTarget = "${pkgs.ungoogled-chromium}/bin/chromium";
	# nixGLIntel is the plain Mesa wrapper (Intel and AMD). Not auto.nixGLDefault:
	# its nvidia detection reads builtins.currentTime, which flakes reject.
	wrappedChromium = pkgs.writeShellScript "chromium-with-nixgl" ''
		exec ${nixgl.nixGLIntel}/bin/nixGLIntel ${chromiumTarget} "$@"
	'';
	target = if nixgl == null then chromiumTarget else "${wrappedChromium}";
	sandbox_restrictions = {
		fs = {
			"/tmp/.X11-unix" = { perm = "ro"; };
			"$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" = { perm = "ro"; };
			"$HOME/.Xauthority" = { perm = "ro"; };
			"$HOME/.XCompose" = { perm = "ro"; };
			"$HOME/.config/chromium" = { perm = "rw"; mkdir = true; };
			"$HOME/Downloads" = { perm = "rw"; };
			"$HOME/.cache/chromium" = { perm = "rw"; mkdir = true; };
			"$HOME/.local/share/chromium" = { perm = "rw"; mkdir = true; };
			"$XDG_RUNTIME_DIR" = { perm = "ro"; };
			"$XDG_RUNTIME_DIR/bus" = { perm = "ro"; };
			"$XDG_RUNTIME_DIR/pipewire-0" = { perm = "ro"; };
			"$XDG_RUNTIME_DIR/pipewire-0-manager" = { perm = "ro"; };
			"$XDG_RUNTIME_DIR/pulse" = { perm = "ro"; };
			# Opt back into CUPS (blocked in consts.nix for everyone else) so printing
			# works. ro is enough — connect() to the socket needs no fs write.
			"/run/cups" = { perm = "ro"; };
			"/tmp" = { perm = "rw"; };
		};
		network = true;
		dev = true;
		share_user = true;
		share_ipc = true;
		# X11: libxcb tries @/tmp/.X11-unix/X<n> first and won't fall back to the path
		# socket on the default block's EPERM (see runner scope_abstract_unix_sockets).
		# Only takes effect when launched from outside a blocked sandbox (e.g. xmonad).
		share_abstract_sockets = true;
	};
	bin = launcher.mkLauncher {
		name = "chromium";
		inherit target;
	};
in
{
	scripts = (import ../_wrapper/default.nix {
		name = "chromium";
		inherit pkgs bin sandbox_restrictions;
		restrict_to_current_folder = false;
	}).scripts;
	inherit sandbox_restrictions;
}
