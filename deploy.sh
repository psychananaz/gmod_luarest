#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")"

GMOD_LUA="${GMOD_LUA:-$HOME/.local/share/Steam/steamapps/common/GarrysMod/garrysmod/lua}"
MODULE=gmod_mcp

cargo win64
cargo win32

mkdir -p "$GMOD_LUA/bin" "$GMOD_LUA/autorun/server"

for realm in gmsv gmcl; do
    install -m644 target/x86_64-pc-windows-gnu/release/gmod_mcp_dll.dll "$GMOD_LUA/bin/${realm}_${MODULE}_win64.dll"
    install -m644 target/i686-pc-windows-gnu/release/gmod_mcp_dll.dll "$GMOD_LUA/bin/${realm}_${MODULE}_win32.dll"
done

install -m644 lua/autorun/server/gmod_mcp.lua "$GMOD_LUA/autorun/server/gmod_mcp.lua"

echo "Deployed to $GMOD_LUA"
