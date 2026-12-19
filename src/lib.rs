mod bridge;

use std::borrow::Cow;
use std::sync::Mutex;

use gmod::lua::{LUA_MULTRET, LUA_OK, State};
use gmod::{gmod13_close, gmod13_open, lua_function, lua_string};

use bridge::{Bridge, Event, JobResult};

const VERSION: &str = env!("CARGO_PKG_VERSION");

// Separate ports let the server and client modules both load on a listen server.
const SERVER_PORT: u16 = 27420;
const CLIENT_PORT: u16 = 27421;

static BRIDGE: Mutex<Option<Bridge>> = Mutex::new(None);

unsafe fn print(lua: State, message: &str) {
    unsafe {
        lua.get_global(lua_string!("print"));
        lua.push_string(&format!("[gmod_mcp] {message}"));
        lua.call(1, 0);
    }
}

/// Converts the value at `index` with Lua's own `tostring`, so tables and entities read the
/// same as they would in `print`.
unsafe fn to_display_string(lua: State, index: i32) -> String {
    unsafe {
        lua.get_global(lua_string!("tostring"));
        lua.push_value(index);
        let text = if lua.pcall(1, 1, 0) == LUA_OK {
            lua.get_string(-1).map(Cow::into_owned).unwrap_or_default()
        } else {
            format!(
                "<tostring failed: {}>",
                lua.get_string(-1).unwrap_or_default()
            )
        };
        lua.pop();
        text
    }
}

unsafe fn run_lua(lua: State, code: &str) -> JobResult {
    unsafe {
        let base = lua.get_top();

        lua.get_global(lua_string!("debug"));
        if lua.is_table(-1) {
            lua.get_field(-1, lua_string!("traceback"));
            lua.remove(-2);
        }
        let handler = if lua.is_function(-1) { base + 1 } else { 0 };

        let result = if let Err(err) = lua.load_buffer(code.as_bytes(), lua_string!("=gmod_mcp")) {
            Err(lua
                .get_string(-1)
                .map(Cow::into_owned)
                .unwrap_or_else(|| format!("{err:?}")))
        } else if lua.pcall(0, LUA_MULTRET, handler) != LUA_OK {
            Err(lua
                .get_string(-1)
                .map(Cow::into_owned)
                .unwrap_or_else(|| "unknown error".into()))
        } else {
            let values: Vec<String> = ((base + 2)..=lua.get_top())
                .map(|index| to_display_string(lua, index))
                .collect();
            Ok(values.join("\t"))
        };

        lua.set_top(base);
        result
    }
}

#[lua_function]
unsafe fn think(lua: State) -> i32 {
    let events = match BRIDGE.lock() {
        Ok(bridge) => bridge.as_ref().map(Bridge::drain).unwrap_or_default(),
        Err(_) => return 0,
    };

    for event in events {
        match event {
            Event::Log(message) => unsafe { print(lua, &message) },
            Event::Job(job) => {
                let result = unsafe { run_lua(lua, &job.code) };
                job.reply(result);
            }
        }
    }

    0
}

#[lua_function]
unsafe fn ping(lua: State) -> i32 {
    unsafe { lua.push_string("pong") };
    1
}

#[gmod13_open]
fn gmod13_open(lua: State) -> i32 {
    unsafe {
        let port = if lua.is_client() {
            CLIENT_PORT
        } else {
            SERVER_PORT
        };
        if let Ok(mut bridge) = BRIDGE.lock() {
            *bridge = Some(Bridge::start(port));
        }

        lua.new_table();
        lua.push_string(VERSION);
        lua.set_field(-2, lua_string!("version"));
        lua.push_function(ping);
        lua.set_field(-2, lua_string!("ping"));
        lua.set_global(lua_string!("gmod_mcp"));

        lua.get_global(lua_string!("hook"));
        if lua.is_table(-1) {
            lua.get_field(-1, lua_string!("Add"));
            lua.push_string("Think");
            lua.push_string("gmod_mcp");
            lua.push_function(think);
            lua.call(3, 0);
            print(lua, &format!("loaded v{VERSION}"));
        } else {
            print(
                lua,
                "the hook library is missing, so requests will never run",
            );
        }
        lua.pop();
    }

    0
}

#[gmod13_close]
fn gmod13_close(lua: State) -> i32 {
    let bridge = BRIDGE.lock().ok().and_then(|mut bridge| bridge.take());
    drop(bridge);

    unsafe {
        lua.push_nil();
        lua.set_global(lua_string!("gmod_mcp"));
    }

    0
}
