#!/usr/bin/env bash
# clang-tidy front end for check.sh (GUARDRAILS_CLANG_TIDY): runs clang-tidy on
# the Parallels VM against the sources and compile_commands.json that
# tools/vm-build.sh put there, mapping paths host -> VM on the way in and
# VM -> host on the way out. Run vm-build.sh first: the VM copy of the
# sources is what gets linted.
#
# Accepts the arguments check.sh passes: -p DIR, flags, then files.
# -p is replaced with the VM build dir; host-only --extra-arg=-isysroot*
# (macOS SDK) is dropped.
set -euo pipefail

vm=${VCRRR_VM:-"Ubuntu 24.04.3 ARM64"}
dir=${VCRRR_VM_DIR:-/tmp/vcrrr_guardrails}
root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
host_src=$root/driver/

sq() { printf "'%s'" "${1//\'/\'\\\'\'}"; }

args=()
while [ $# -gt 0 ]; do
	case $1 in
	-p) shift ;;                    # its value is dropped below
	-p=* | -p*) ;;
	--extra-arg=-isysroot*) ;;
	*)
		a=$1
		case $a in "$host_src"*) a=$dir/${a#"$host_src"} ;; esac
		args+=("$a")
		;;
	esac
	shift
done

# The VM side ends with a sentinel carrying clang-tidy's exit status. prlctl
# exec sometimes fails with no output (PrlJob_GetRetCode: Invalid argument);
# check.sh reads findings, not exit codes, so empty output would look like a
# clean run. Retry, and if it never completes, emit a clang-diagnostic-error
# per file so check.sh reports the lint as not verified.
sentinel=VCRRR_TIDY_DONE
cmd="cd $(sq "$dir") && clang-tidy -p $(sq "$dir")"
for a in "${args[@]}"; do cmd+=" $(sq "$a")"; done
cmd+=" 2>&1; echo $sentinel rc=\$?"

out=""
for attempt in 1 2 3; do
	out=$(printf '%s\n' "$cmd" | timeout 600 prlctl exec "$vm" /bin/sh 2>&1) || true
	if printf '%s\n' "$out" | grep -q "^$sentinel rc="; then
		break
	fi
	echo "vm-clang-tidy: attempt $attempt did not complete: $(printf '%s' "$out" | tail -n 1)" >&2
	out=""
done

if [ -z "$out" ]; then
	for a in "${args[@]}"; do
		case $a in
		"$dir"/*) echo "$host_src${a#"$dir/"}:1:1: error: clang-tidy did not run on the VM (prlctl exec failed) [clang-diagnostic-error]" ;;
		esac
	done
	exit 1
fi

printf '%s\n' "$out" | grep -v "^$sentinel rc=" | sed "s|$dir/|$host_src|g"
rc=$(printf '%s\n' "$out" | sed -n "s/^$sentinel rc=//p" | tail -n 1)
exit "${rc:-1}"
