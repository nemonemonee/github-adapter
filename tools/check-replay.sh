#!/usr/bin/env bash
# Optional developer checks. Never run the research compiler during a Cargo build.
set -euo pipefail

if [[ $# != 2 || ! $2 =~ ^(model|reference|proof)$ ]]; then
    echo "Usage: $0 ANTHROPIC_RATTLE_CHECKOUT {model|reference|proof}" >&2
    exit 2
fi
root=$(cd "$1" && pwd -P)
policy=$(cd "$(dirname "$0")/../crates/adapter-runtime/replay" && pwd -P)
work=$(mktemp -d)
work=$(cd "$work" && pwd -P)
trap 'rm -rf -- "$work"' EXIT
export ANTT=${ANTT:-$root/antt/target/release/antt}
export ANTT_CACHE_DIR="$work/cache"

case $2 in
    model)
        # Recheck the actual specification, not a second model in the test tree.
        mkdir "$work/src"
        cp "$policy/specs/Lib.antt" "$work/src/Lib.antt"
        cd "$work"
        python3 - "$root/antt/lib" > antt-project.json <<'PY'
import json, sys
lib = sys.argv[1]
print(json.dumps({"name": "Replay", "mounts": {"std": lib, "native": lib + "/native"},
                  "native-extensions": ["nat"]}))
PY
        "$ANTT" check src
        "${ANTT_CORE:-$root/antt/target/release/antt-core}" --kernel both \
            --allow-native-ext nat --show Replay.trace_policy --show Replay.eligible --show Replay.split \
            --show Replay.closed --show Replay.output_closes --show Replay.within_budget \
            --show Replay.publication --show Replay.terminal_order --show Replay.capacity \
            --show Replay.oversize --show Replay.eviction --show Replay.strict_priority --show Replay.transitive \
            "$ANTT_CACHE_DIR"
        ;;
    reference)
        # Execution smoke test only. Stage zero cannot prove contracts.
        if [[ $root$policy$work =~ [[:space:]] ]]; then
            echo 'The upstream stage-zero manifest needs paths without whitespace.' >&2
            exit 2
        fi
        cd "$root/rattle"
        export WORK="$work/compiler" SKIPPED="$PWD/bootstrap/skipped" UNCOMPILED="$PWD/bootstrap/uncompiled"
        cat > "$work/crates" <<EOF
core $PWD/library/core/src/lib.rt
replay $policy/src/lib.rt
check $policy/check/main.rt replay
EOF
        bash reference/stage0/stage0.sh --unproved "$work/crates" "$work/check"
        if [[ ! -f $WORK/stubs || -s $WORK/stubs || ! -f $WORK/skipped ]] || grep -Eq '^skipped [0-9]+ (replay|check)::' "$WORK/skipped"; then
            echo 'Incomplete Rattle test executable; refusing to run it.' >&2
            exit 1
        fi
        if [[ $(uname -m) == x86_64 ]]; then
            "$work/check"
        else
            qemu-x86_64-static -cpu max "$work/check"
        fi
        ;;
    proof)
        # The full self-hosted compiler checks the implementation against its contracts.
        if [[ ! -x $root/rattle/build/rattle ]]; then
            echo 'Build the self-hosted compiler first (see docs/development.md).' >&2
            exit 2
        fi
        cp -R "$policy" "$work/replay"
        cd "$work/replay"
        USE_BAZEL_VERSION=$(cat "$root/rattle/.bazelversion") \
            bazel build --override_module="rattle=$root/rattle" //:replay
        ;;
esac
