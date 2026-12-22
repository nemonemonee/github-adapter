#!/usr/bin/env bash
# Check the model only. A self-hosted Bazel build is the implementation verdict.
set -euo pipefail
root=$(cd "${1:?Supply the local Anthropic Rattle checkout}" && pwd -P)
here=$(cd "$(dirname "$0")" && pwd -P)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
export ANTT_CACHE_DIR="$work/cache"
cp -R "$here/specs" "$work/src"
cd "$work"
python3 - "$root/antt/lib" >antt-project.json <<'PY'
import json, sys
lib = sys.argv[1]
print(json.dumps({'name': 'Turn', 'native-extensions': ['nat'],
                  'mounts': {'std': lib, 'native': lib + '/native'}}))
PY
"${ANTT:-$root/antt/target/release/antt}" check src
"${ANTT_CORE:-$root/antt/target/release/antt-core}" --kernel both --allow-native-ext nat \
  --show Turn.publication --show Turn.cancelled --show Turn.authoritative \
  --show Turn.recover_exactly --show Turn.exchange --show Turn.duplicate \
  --show Turn.coverage "$ANTT_CACHE_DIR"
