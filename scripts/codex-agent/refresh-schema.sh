#!/usr/bin/env bash
# Regenerate codex-agent's protocol types from the installed `codex`.
# CODEX_COMMON_RS may name a local copy of app-server-protocol/src/protocol/common.rs;
# otherwise the file of the installed version's tag is downloaded.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
schema="$root/crates/codex-agent/schema"
version=$(codex --version | awk '{print $NF}')
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/home" "$work/out"
CODEX_HOME="$work/home" HOME="$work/home" codex app-server generate-json-schema --experimental --out "$work/out" >/dev/null
common=${CODEX_COMMON_RS:-}
if [ -z "$common" ]; then
  common="$work/common.rs"
  curl -fsSL -o "$common" \
    "https://raw.githubusercontent.com/openai/codex/rust-v$version/codex-rs/app-server-protocol/src/protocol/common.rs"
fi
cp "$work/out/codex_app_server_protocol.schemas.json" "$schema/app-server.schema.json"
cd "$root"
cargo run -q -p codex-schema-gen -- table "$common"
cargo run -q -p codex-schema-gen -- generate
echo "$version" > "$schema/VERSION"
