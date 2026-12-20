#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")"

GMOD_LUA="${GMOD_LUA:-$HOME/.local/share/Steam/steamapps/common/GarrysMod/garrysmod/lua}"
MODULE=gmod_luarest

cargo win64 --release
cargo win32 --release

mkdir -p "$GMOD_LUA/bin" "$GMOD_LUA/autorun"

for realm in gmsv gmcl; do
    install -m644 "target/x86_64-pc-windows-gnu/release/${MODULE}_dll.dll" "$GMOD_LUA/bin/${realm}_${MODULE}_win64.dll"
    install -m644 "target/i686-pc-windows-gnu/release/${MODULE}_dll.dll" "$GMOD_LUA/bin/${realm}_${MODULE}_win32.dll"

    printf "Installed %s for realm %s\n" "$MODULE" "$realm"
done

# Install the shared autorun Lua script
install -m644 "lua/autorun/$MODULE.lua" "$GMOD_LUA/autorun/$MODULE.lua"
printf "Installed shared autorun Lua script for %s\n" "$MODULE"