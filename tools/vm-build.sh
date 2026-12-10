#!/usr/bin/env bash
# Build the kernel module on the Parallels Ubuntu VM (the macOS host has no
# kernel headers). Copies driver/ and tests/ sources into a fresh directory on
# the VM, laid out like the repo so stale objects can't mask errors, then runs
# kbuild in driver/ and gcc on each tests/*.c, all with warnings as errors.
# Exit status is the build's exit status. The module ends up at
# $VCRRR_VM_DIR/driver/vcrrr_monitor.ko, test programs in $VCRRR_VM_DIR/tests.
#
# After a successful build it also generates compile_commands.json on the VM
# (for tools/vm-clang-tidy.sh) and a host copy with paths mapped to the repo,
# written to $VCRRR_COMPDB_DIR, so check.sh can find the translation units.
#
# Everything is sent as one shell script on stdin: prlctl exec re-splits its
# arguments on spaces, so `sh -c "<cmd>"` does not survive intact.
#
# Usage: tools/vm-build.sh            (run from anywhere inside the repo)
# Env:   VCRRR_VM          VM name (default "Ubuntu 24.04.3 ARM64")
#        VCRRR_VM_DIR      build dir on the VM (default /tmp/vcrrr_guardrails)
#        VCRRR_COMPDB_DIR  host dir for compile_commands.json
#                          (default build/guardrails/compdb)
set -euo pipefail

vm=${VCRRR_VM:-"Ubuntu 24.04.3 ARM64"}
dir=${VCRRR_VM_DIR:-/tmp/vcrrr_guardrails}
root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
compdb_dir=${VCRRR_COMPDB_DIR:-$root/build/guardrails/compdb}
eof=VCRRR_EOF_7f3c9a
test_flags="-std=gnu11 -Wall -Wextra -Werror"

# Single-quote for /bin/sh (dash): printf %q can emit bash-only $'..' forms.
sq() { printf "'%s'" "${1//\'/\'\\\'\'}"; }

if ! prlctl list "$vm" 2>/dev/null | grep -q running; then
	echo "vm-build: VM '$vm' is not running (prlctl start \"$vm\")" >&2
	exit 2
fi

send_file() { # $1 = host path, $2 = name on the VM
	if grep -qx "$eof" "$1"; then
		echo "vm-build: $1 contains heredoc marker $eof" >&2
		exit 2
	fi
	printf "cat > %s <<'%s'\n" "$(sq "$2")" "$eof"
	cat "$1"
	# Guarantee the marker starts on its own line.
	if [ -n "$(tail -c1 "$1")" ]; then echo; fi
	echo "$eof"
}

script() {
	printf 'set -e\nrm -rf %s\nmkdir -p %s/driver %s/tests\ncd %s\n' "$(sq "$dir")" "$(sq "$dir")" "$(sq "$dir")" "$(sq "$dir")"
	shopt -s nullglob
	for f in "$root"/driver/Makefile "$root"/driver/*.[ch]; do
		send_file "$f" "driver/$(basename "$f")"
	done
	for f in "$root"/tests/*.c; do
		send_file "$f" "tests/$(basename "$f")"
	done
	if [ -f "$root/.clang-tidy" ]; then send_file "$root/.clang-tidy" .clang-tidy; fi
	echo 'echo "vm-build: building in $(pwd)/driver"'
	echo 'rc=0; make -C driver KDIR=/lib/modules/$(uname -r)/build KCFLAGS=-Werror 2>&1 || rc=$?'
	echo 'if [ $rc -ne 0 ]; then echo "VCRRR_BUILD_DONE rc=$rc"; exit 0; fi'
	# Userspace tests: same flags as recorded in the compile DB below.
	echo 'for t in tests/*.c; do [ -e "$t" ] || continue; echo "vm-build: building $t"; gcc '"$test_flags"' -O2 -o "${t%.c}" "$t" 2>&1 || rc=$?; done'
	echo 'if [ $rc -ne 0 ]; then echo "VCRRR_BUILD_DONE rc=$rc"; exit 0; fi'
	# Compilation database for clang-tidy: own sources only, minus GCC-only
	# flags clang rejects (each listed one was a clang-diagnostic-error).
	echo 'python3 /lib/modules/$(uname -r)/build/scripts/clang-tools/gen_compile_commands.py -d driver -o compile_commands.json.gcc'
	printf 'VCRRR_TEST_FLAGS=%s\nexport VCRRR_TEST_FLAGS\n' "$(sq "$test_flags")"
	cat <<'PY'
python3 -I - <<'VCRRR_PY'
import glob, json, os, shlex
drop_exact = {"-fconserve-stack", "-fno-allow-store-data-races",
              "-fzero-init-padding-bits=all", "-mabi=lp64",
              "-fsanitize=bounds-strict",
              # The build already enforces -Werror with GCC. For lint, clang
              # warnings should surface as findings, not as compile failures.
              "-Werror"}
drop_prefix = ("-fmin-function-alignment=",)
top = os.getcwd()
here = os.path.join(top, "driver")
out = []
for e in json.load(open("compile_commands.json.gcc")):
    f = os.path.join(e["directory"], e["file"])
    if os.path.dirname(f) != here or f.endswith(".mod.c"):
        continue
    args = e["arguments"] if "arguments" in e else shlex.split(e["command"])
    args = [a for a in args if a not in drop_exact and not a.startswith(drop_prefix)]
    # clang names files in diagnostics as the command line spells them; make
    # the source absolute so vm-clang-tidy.sh can map it back to the host.
    args = [f if os.path.join(e["directory"], a) == f else a for a in args]
    # GCC-only -W options (e.g. -Wimplicit-fallthrough=5) are unknown to clang.
    args.insert(1, "-Wno-unknown-warning-option")
    out.append({"directory": e["directory"], "file": f, "arguments": args})
for f in sorted(glob.glob(os.path.join(top, "tests", "*.c"))):
    out.append({"directory": top, "file": f,
                "arguments": ["cc"] + shlex.split(os.environ["VCRRR_TEST_FLAGS"])
                             + ["-c", "-o", "/dev/null", f]})
json.dump(out, open("compile_commands.json", "w"), indent=1)
print("vm-build: compile_commands.json has %d entries" % len(out))
VCRRR_PY
echo "VCRRR_BUILD_DONE rc=0"
PY
}

# prlctl exec sometimes fails on its own ("PrlJob_GetRetCode: Invalid
# argument") with no output. The VM side prints a sentinel when it finishes, so
# a missing sentinel means a transport failure (retry), while a build error
# still prints it with make's status (no retry). Each attempt starts from an
# empty directory, so retrying is safe.
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
script >"$tmp/script.sh"

rc=""
for attempt in 1 2 3; do
	out=$(timeout 300 prlctl exec "$vm" /bin/sh <"$tmp/script.sh" 2>&1) || true
	rc=$(printf '%s\n' "$out" | sed -n 's/^VCRRR_BUILD_DONE rc=//p' | tail -n 1)
	[ -n "$rc" ] && break
	echo "vm-build: attempt $attempt: prlctl exec did not complete: $(printf '%s' "$out" | tail -n 1)" >&2
done
printf '%s\n' "$out" | grep -v '^VCRRR_BUILD_DONE rc='
if [ -z "$rc" ]; then
	echo "vm-build: VM build did not complete after 3 attempts" >&2
	exit 2
fi
[ "$rc" = 0 ] || exit "$rc"

# Host copy: same entries, paths mapped from the VM dir to the repo root. check.sh
# only uses it to find translation units; the VM copy is what clang-tidy reads.
mkdir -p "$compdb_dir"
for attempt in 1 2 3; do
	if printf 'cat %s\n' "$(sq "$dir/compile_commands.json")" |
		timeout 30 prlctl exec "$vm" /bin/sh >"$tmp/db.json" 2>&1 &&
		python3 -I -c '
import json, sys
vm, host = sys.argv[1].rstrip("/") + "/", sys.argv[2].rstrip("/") + "/"
fix = lambda s: host + s[len(vm):] if s.startswith(vm) else s
db = json.load(open(sys.argv[3]))
for e in db:
    e["directory"] = fix(e["directory"] + "/").rstrip("/")
    e["file"] = fix(e["file"])
json.dump(db, sys.stdout, indent=1)
' "$dir" "$root" "$tmp/db.json" >"$compdb_dir/compile_commands.json.tmp" 2>/dev/null; then
		mv "$compdb_dir/compile_commands.json.tmp" "$compdb_dir/compile_commands.json"
		exit 0
	fi
	echo "vm-build: attempt $attempt: fetching compile_commands.json failed: $(tail -n 1 "$tmp/db.json")" >&2
done
rm -f "$compdb_dir/compile_commands.json" "$compdb_dir/compile_commands.json.tmp"
echo "vm-build: could not fetch compile_commands.json" >&2
exit 2
