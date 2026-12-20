#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")"

GMOD_LUA="${GMOD_LUA:-$HOME/.local/share/Steam/steamapps/common/GarrysMod/garrysmod/lua}"
CLAUDE_SKILLS="${CLAUDE_SKILLS:-$HOME/.claude/skills}"
MODULE=gmod_luarest

cargo win64
cargo win32

mkdir -p "$GMOD_LUA/bin" "$GMOD_LUA/autorun"

for realm in gmsv gmcl; do
    install -m644 "target/x86_64-pc-windows-gnu/release/${MODULE}_dll.dll" "$GMOD_LUA/bin/${realm}_${MODULE}_win64.dll"
    install -m644 "target/i686-pc-windows-gnu/release/${MODULE}_dll.dll" "$GMOD_LUA/bin/${realm}_${MODULE}_win32.dll"
done

# The server-only autorun from earlier deploys would require the module a second time.
rm -f "$GMOD_LUA/autorun/server/$MODULE.lua"
install -m644 "lua/autorun/$MODULE.lua" "$GMOD_LUA/autorun/$MODULE.lua"