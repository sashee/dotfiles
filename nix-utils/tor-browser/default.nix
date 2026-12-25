{
	pkgs,
}:
let
	launcher = import ../launcher.nix { inherit pkgs; };
	sandbox_restrictions = {
		fs = {
			"/tmp/.X11-unix" = { perm = "ro"; };
			"$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" = { perm = "ro"; };
			"$HOME/.Xauthority" = { perm = "ro"; };
			"$HOME/.XCompose" = { perm = "ro"; };
			"$HOME/.config/torbrowser" = { perm = "rw"; mkdir = true; };
			"$HOME/.cache/torbrowser" = { perm = "rw"; mkdir = true; };
			"$HOME/.local/share/torbrowser" = { perm = "rw"; mkdir = true; };
		};
		network = true;
		dev = true;
		share_user = true;
		# X11: libxcb tries @/tmp/.X11-unix/X<n> first and won't fall back to the path
		# socket on the default block's EPERM (see runner scope_abstract_unix_sockets).
		# Only takes effect when launched from outside a blocked sandbox (e.g. xmonad).
		share_abstract_sockets = true;
	};
	bin = launcher.mkLauncher {
		name = "tor-browser";
		target = "${pkgs.tor-browser}/bin/tor-browser";
	};
in
{
	scripts = (import ../_wrapper/default.nix {
		name = "tor-browser";
		inherit pkgs bin sandbox_restrictions;
		restrict_to_current_folder = false;
	}).scripts;
	inherit sandbox_restrictions;
}
