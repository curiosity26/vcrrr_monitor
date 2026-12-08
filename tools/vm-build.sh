#!/usr/bin/env bash
# Build the kernel module on the Parallels Ubuntu VM (the macOS host has no
# kernel headers). Copies driver/ sources into a fresh directory on the VM so
# stale objects can't mask errors, then runs kbuild with warnings as errors.
# Exit status is the build's exit status.
#
# Everything is sent as one shell script on stdin: prlctl exec re-splits its
# arguments on spaces, so `sh -c "<cmd>"` does not survive intact.
#
# Usage: tools/vm-build.sh            (run from anywhere inside the repo)
# Env:   VCRRR_VM      VM name (default "Ubuntu 24.04.3 ARM64")
#        VCRRR_VM_DIR  build dir on the VM (default /tmp/vcrrr_guardrails)
set -euo pipefail

vm=${VCRRR_VM:-"Ubuntu 24.04.3 ARM64"}
dir=${VCRRR_VM_DIR:-/tmp/vcrrr_guardrails}
root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
eof=VCRRR_EOF_7f3c9a

if ! prlctl list "$vm" 2>/dev/null | grep -q running; then
	echo "vm-build: VM '$vm' is not running (prlctl start \"$vm\")" >&2
	exit 2
fi

script() {
	printf 'set -e\nrm -rf %q\nmkdir -p %q\ncd %q\n' "$dir" "$dir" "$dir"
	shopt -s nullglob
	for f in "$root"/driver/Makefile "$root"/driver/*.[ch]; do
		if grep -qx "$eof" "$f"; then
			echo "vm-build: $f contains heredoc marker $eof" >&2
			exit 2
		fi
		printf "cat > %q <<'%s'\n" "$(basename "$f")" "$eof"
		cat "$f"
		# Guarantee the marker starts on its own line.
		[ -n "$(tail -c1 "$f")" ] && echo
		echo "$eof"
	done
	echo "echo \"vm-build: building in \$(pwd)\""
	echo 'exec make KDIR=/lib/modules/$(uname -r)/build KCFLAGS=-Werror 2>&1'
}

script | timeout 300 prlctl exec "$vm" /bin/sh
