#!/usr/bin/env bash
# Offline reference build, not a proof. Requires the upstream checkout at
# 3237c1496bb7566637d2bacf51c67d8c984d4e56 and its release antt executable.
set -euo pipefail
root=$(cd "${1:?Supply the local Anthropic Rattle checkout}" && pwd -P)
here=$(cd "$(dirname "$0")" && pwd -P)
compiler=$root/rattle
export ANTT=${ANTT:-$root/antt/target/release/antt}
[[ -x "$ANTT" ]] || { echo 'Build antt first or set ANTT.' >&2; exit 1; }
mkdir -- "${2:?Supply a new output directory}"
out=$(cd "$2" && pwd -P)
if [[ "$compiler$here$out" =~ [[:space:]] ]]; then
    echo 'The stage-zero manifest requires paths without spaces.' >&2
    exit 1
fi

# Resolving all of std alone takes more than 16 GiB. Keep the upstream
# declarations of the only two I/O functions we call and their dependencies.
# Recreate the module boundaries in a scratch tree, never in the checkout.
mkdir "$out/std"
std=$compiler/library/std/src
{
    echo '#![total]'
    echo 'mod intrinsics {'
    sed -n '/^#\[intrinsic = "with_addr"\]/,+1p' "$std/intrinsics.rt"
    echo '}'
    echo 'mod io {'
    echo 'use crate::intrinsics;'
    sed -n '/^pub(crate) fn start_for(/,/^}/p' "$std/io.rt"
    echo '}'
    echo 'pub mod os { pub mod linux {'
    for name in read write; do
        grep -B2 -m1 -F "pub fn $name(number_1:" "$std/os/linux.rt"
        sed -n "/^pub fn $name(number_1:/,/^}/p" "$std/os/linux.rt" | tail -n +2
        if [[ $name == read ]]; then echo; fi
    done
    sed -n '/^mod raw {/,/pub unsafe fn write(number_1:/p' "$std/os/linux.rt"
    printf '}\n}\n}\n'
} > "$out/std/lib.rt"
cd "$out"
echo '05ff19caf90c749eeaf10f4d8bb19cc3751d5ce248c9f1e2fec02ef5c4f95db5  std/lib.rt' | sha256sum -c -
cat >crates <<LIST
core $compiler/library/core/src/lib.rt
replay $here/../src/lib.rt
std $out/std/lib.rt
worker $here/src/main.rt replay std
LIST
export WORK=$out/work ANTT_CACHE_DIR=$out/cache
export JOBS=${JOBS:-4} JOB_MEMORY=${JOB_MEMORY:-2}
export UNCOMPILED=$compiler/bootstrap/uncompiled SKIPPED=$compiler/bootstrap/skipped
cd "$compiler"
bash reference/stage0/stage0.sh --unproved "$out/crates" "$out/program"
# Upstream skips unused parts of core. Reject any missing application or
# projected std definition, and any executable linked with a stub.
if [[ ! -f $WORK/stubs || -s $WORK/stubs || ! -f $WORK/skipped ]] ||
    grep -Eq '^skipped [0-9]+ (worker|replay|std)::' "$WORK/skipped"; then
    echo 'Inspect the reference compiler skip and stub lists.' >&2
    exit 1
fi
mv "$out/program" "$out/worker"
echo "Built $out/worker (unproved; synthetic fixtures only)."
