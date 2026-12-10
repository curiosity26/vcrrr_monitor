#!/usr/bin/env bash
# Build, lint and test the Rust workspace (crates/) on the Parallels VM, as the
# desktop user, with that user's rustup toolchain (~/.cargo/bin). The macOS
# host has no Linux linker, so all Rust building happens on the VM.
#
# Usage: tools/vm-cargo.sh [install]
#   Syncs the workspace to $VCRRR_VM_DAEMON_DIR, runs `cargo clippy -D warnings`,
#   `cargo test` and `cargo build --release`, and copies Cargo.lock back to
#   the host. With "install": also installs the binary to ~/.local/bin and
#   the D-Bus activation file to ~/.local/share/dbus-1/services.
# Env:   VCRRR_VM             VM name (default "Ubuntu 24.04.3 ARM64")
#        VCRRR_VM_USER        desktop user (default parallels)
#        VCRRR_VM_DAEMON_DIR  source dir on the VM (default /tmp/vcrrr_daemon)
set -euo pipefail

vm=${VCRRR_VM:-"Ubuntu 24.04.3 ARM64"}
user=${VCRRR_VM_USER:-parallels}
dir=${VCRRR_VM_DAEMON_DIR:-/tmp/vcrrr_daemon}
root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
install=${1:-}
eof=VCRRR_EOF_7f3c9a
sentinel=VCRRR_CARGO_DONE

sq() { printf "'%s'" "${1//\'/\'\\\'\'}"; }

send_file() { # $1 host path, $2 path relative to $dir
	if grep -qx "$eof" "$1"; then
		echo "vm-cargo: $1 contains heredoc marker $eof" >&2
		exit 2
	fi
	printf "mkdir -p %s\ncat > %s <<'%s'\n" "$(sq "$(dirname "$2")")" "$(sq "$2")" "$eof"
	cat "$1"
	if [ -n "$(tail -c1 "$1")" ]; then echo; fi
	echo "$eof"
}

script() {
	# The user's script, run through runuser below.
	{
		printf 'set -e\nrm -rf %s\nmkdir -p %s\ncd %s\n' "$(sq "$dir")" "$(sq "$dir")" "$(sq "$dir")"
		(cd "$root" && git ls-files --cached --others --exclude-standard -- Cargo.toml Cargo.lock crates) | while read -r f; do
			[ -f "$root/$f" ] && send_file "$root/$f" "$f"
		done
		cat <<'SH'
export PATH="$HOME/.cargo/bin:$PATH"
# Keep build artifacts on disk (/tmp is a small tmpfs) and across runs.
export CARGO_TARGET_DIR="$HOME/.cache/vcrrr-daemon-target"
rc=0
cargo clippy --workspace --all-targets -- -D warnings 2>&1 || rc=$?
[ $rc -eq 0 ] && { cargo clippy -p vcrrr --no-default-features --all-targets -- -D warnings 2>&1 || rc=$?; }
[ $rc -eq 0 ] && { cargo test --workspace 2>&1 || rc=$?; }
[ $rc -eq 0 ] && { cargo build --release 2>&1 || rc=$?; }
SH
		if [ "$install" = install ]; then
			cat <<'SH'
if [ $rc -eq 0 ]; then
	mkdir -p "$HOME/.local/bin" "$HOME/.local/share/dbus-1/services" "$HOME/.local/share/systemd/user"
	install -m 755 "$CARGO_TARGET_DIR/release/vcrrr-daemon" "$HOME/.local/bin/vcrrr-daemon"
	sed "s|@BINDIR@|$HOME/.local/bin|" crates/vcrrr-daemon/data/org.vcrrr.Monitor1.service.in \
		> "$HOME/.local/share/dbus-1/services/org.vcrrr.Monitor1.service"
	sed "s|@BINDIR@|$HOME/.local/bin|" crates/vcrrr-daemon/data/vcrrr-daemon.service.in \
		> "$HOME/.local/share/systemd/user/vcrrr-daemon.service"
	echo "vm-cargo: installed $HOME/.local/bin/vcrrr-daemon, the D-Bus service file and the systemd user unit"
	# Reload the user manager if it is running (it is while logged in).
	export XDG_RUNTIME_DIR="/run/user/$(id -u)"
	if [ -S "$XDG_RUNTIME_DIR/systemd/private" ]; then
		systemctl --user daemon-reload && echo "vm-cargo: systemd --user reloaded"
	else
		echo "vm-cargo: no user manager running; the unit loads at next login"
	fi
fi
SH
		fi
		echo 'echo "VCRRR_LOCK_BEGIN"; base64 -w0 Cargo.lock 2>/dev/null; echo; echo "VCRRR_LOCK_END"'
		echo "echo \"$sentinel rc=\$rc\""
	} >"$tmp/user.sh"
	# Root wrapper: hand the user script to the desktop user.
	printf 'chmod 644 %s\nrunuser -u %s -- sh %s\n' "$(sq "$tmp_vm")" "$(sq "$user")" "$(sq "$tmp_vm")"
}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
tmp_vm=/tmp/vcrrr-cargo-$$.sh
script >"$tmp/root.sh"
# Ship the user script, then run the wrapper.
{
	printf "cat > %s <<'%s'\n" "$(sq "$tmp_vm")" "VCRRR_OUTER_EOF"
	cat "$tmp/user.sh"
	echo "VCRRR_OUTER_EOF"
	cat "$tmp/root.sh"
	printf 'rm -f %s\n' "$(sq "$tmp_vm")"
} >"$tmp/all.sh"

out=""
for attempt in 1 2 3; do
	out=$(timeout 1800 prlctl exec "$vm" /bin/sh <"$tmp/all.sh" 2>&1) || true
	printf '%s\n' "$out" | grep -q "^$sentinel rc=" && break
	echo "vm-cargo: attempt $attempt: prlctl exec did not complete: $(printf '%s' "$out" | tail -n 1)" >&2
	out=""
done
[ -n "$out" ] || { echo "vm-cargo: did not complete after 3 attempts" >&2; exit 2; }

lock=$(printf '%s\n' "$out" | sed -n '/^VCRRR_LOCK_BEGIN$/,/^VCRRR_LOCK_END$/p' | sed '1d;$d')
if [ -n "$lock" ]; then printf '%s' "$lock" | base64 -d >"$root/Cargo.lock"; fi
printf '%s\n' "$out" | sed '/^VCRRR_LOCK_BEGIN$/,/^VCRRR_LOCK_END$/d' | grep -v "^$sentinel rc="
rc=$(printf '%s\n' "$out" | sed -n "s/^$sentinel rc=//p" | tail -n 1)
exit "${rc:-1}"
