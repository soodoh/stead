#!/usr/bin/env bash
# Ensures the current user's systemd user manager is running on Linux CI runners so Seam 3
# transient scope placement tests execute against a real user manager.
set -euo pipefail

uid="$(id -u)"
private_socket="/run/user/${uid}/systemd/private"
if [[ ! -S $private_socket ]]; then
	sudo loginctl enable-linger "$USER"
	sudo systemctl start "user@${uid}.service"
	for _ in $(seq 1 50); do
		if [[ -S $private_socket ]] &&
			env -u DBUS_SESSION_BUS_ADDRESS XDG_RUNTIME_DIR="/run/user/${uid}" \
				systemctl --user show-environment >/dev/null 2>&1; then
			break
		fi
		sleep 0.1
	done
fi

test -S "$private_socket"
env -u DBUS_SESSION_BUS_ADDRESS XDG_RUNTIME_DIR="/run/user/${uid}" \
	systemctl --user show-environment >/dev/null
