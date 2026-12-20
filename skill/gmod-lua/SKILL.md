---
name: gmod-lua
description: Run GLua code in a live Garry's Mod session through the gmod_mcp module's local HTTP API. Use whenever a task involves the running game, such as inspecting players, entities or the map, spawning or changing things in-game, testing addon or gamemode code live, debugging hooks and timers, or checking what the player sees.
---

# Garry's Mod live Lua

The `gmod_mcp` module serves an HTTP API from inside the game, one port per Lua realm. Each realm has its own globals, hooks and timers.

| Realm | URL | Use it for |
|---|---|---|
| server | `http://127.0.0.1:27420` | Game logic and authority over every entity and player: `player.GetAll`, `ents.Create`, `TakeDamage`, `timer`. |
| client | `http://127.0.0.1:27421` | The local player's view: `LocalPlayer`, `HUDPaint`, `vgui`, `render`, `surface`, `input`. It sees networked entities but cannot spawn or damage them. |

A connection refusal means no map is loaded or the module is not installed.

## Endpoints

Every endpoint acts on the realm whose port you call.

```bash
# Is the module up, and which realm is this?
curl -s 127.0.0.1:27420/

# Run a chunk. The body is raw Lua.
curl -s 127.0.0.1:27420/lua --data-binary 'return player.GetCount()'

# Longer code from a heredoc or a file.
curl -s 127.0.0.1:27420/lua --data-binary @- <<'LUA'
local p = mcp.ply()
return p:Health(), p:GetPos()
LUA

# Orient yourself before a task and check the result after it. Call both realms.
curl -s 127.0.0.1:27420/snapshot
curl -s 127.0.0.1:27421/snapshot

# Undo a task's hooks, timers, entities and state. Omit task to undo everything.
curl -s -X POST '127.0.0.1:27420/cleanup?task=fireworks'
curl -s -X POST '127.0.0.1:27421/cleanup?task=fireworks'
```

`/lua` answers `{"ok":true,"result":"…","output":"…"}`. `result` holds the chunk's `return` values converted with `tostring` and joined by tabs. `output` holds anything the chunk wrote with `print`, `Msg`, `MsgN`, `MsgC` or `PrintTable` while it ran; output from hooks and timers that fire later is not included. A Lua error still returns HTTP 200, with `"ok":false` and the error and stack traceback in `result`.

A returned table reads as its address, so use `PrintTable(t)` or `return util.TableToJSON(t)` to see its contents.

Other failures come back as `{"error":"…"}` with a status code. A 504 means the game did not run the code within the timeout (10 seconds, change it with `?timeout=<seconds>`), and the code was dropped without running. Singleplayer pauses while the game menu is open, which `"game_menu_open"` in the client snapshot shows.

## How the game runs your code

Each request is a fresh chunk run on the game's main thread. Locals are gone afterwards, but globals persist per realm.

The player keeps moving between requests, so read their position and eye angles in the same chunk that uses them.

Physics, explosions, timers and hooks run after the chunk returns. Make anything longer than a moment a timer, and check its outcome with a later request.

## Task helpers

Many addons are installed, so register everything that outlives the request under a task name (letters, digits and underscores) with the global `mcp` helpers, which exist in both realms:

- `mcp.hook(task, event, fn)` adds hook `mcp_<task>_<event>`.
- `mcp.timer(task, purpose, delay, repetitions, fn)` creates timer `mcp_<task>_<purpose>`.
- `mcp.track(task, ent)` records an entity you spawned and returns it.
- `mcp.state(task)` returns a table that persists between requests.
- `mcp.ply()` returns the human player in either realm.

Call `/cleanup` for the task in both realms when it is finished. Do not create other globals, and if you add a hook or timer without the helpers, prefix its name with `mcp_`.
