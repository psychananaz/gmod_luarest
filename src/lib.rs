mod bridge;
mod http;

use std::borrow::Cow;
use std::cell::RefCell;
use std::ffi::c_char;
use std::sync::Mutex;

use gmod::lua::{LUA_MULTRET, LUA_OK, LuaFunction, State};
use gmod::{gmod13_close, gmod13_open, lua_function, lua_string};

use bridge::{Bridge, Event, JobOutcome};

const VERSION: &str = env!("CARGO_PKG_VERSION");

// Separate ports let the server and client modules both load on a listen server.
const SERVER_PORT: u16 = 27420;
const CLIENT_PORT: u16 = 27421;

static BRIDGE: Mutex<Option<Bridge>> = Mutex::new(None);

thread_local! {
    // Only Some while a job runs, so hooks and timers that print later stay out of its reply.
    static CAPTURED: RefCell<Option<String>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy)]
enum Console {
    Print,
    Msg,
    MsgN,
    MsgC,
}

const CONSOLE_FUNCTIONS: [(*const c_char, LuaFunction); 4] = [
    (lua_string!("print"), capture_print),
    (lua_string!("Msg"), capture_msg),
    (lua_string!("MsgN"), capture_msgn),
    (lua_string!("MsgC"), capture_msgc),
];

unsafe fn print(lua: State, message: &str) {
    unsafe {
        lua.get_global(lua_string!("print"));
        lua.push_string(&format!("[gmod_luarest] {message}"));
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

/// Records what a console function was called with, then forwards the call to the original
/// function held in the closure's upvalue so the game console still shows it.
unsafe fn capture(lua: State, kind: Console) -> i32 {
    unsafe {
        let args = lua.get_top();

        if CAPTURED.with_borrow(Option::is_some) {
            let mut text = String::new();
            for index in 1..=args {
                // MsgC takes Color tables between its strings.
                if matches!(kind, Console::MsgC) && lua.is_table(index) {
                    continue;
                }
                if matches!(kind, Console::Print) && index > 1 {
                    text.push('\t');
                }
                text.push_str(&to_display_string(lua, index));
            }
            if matches!(kind, Console::Print | Console::MsgN) {
                text.push('\n');
            }
            CAPTURED.with_borrow_mut(|captured| {
                if let Some(captured) = captured {
                    captured.push_str(&text);
                }
            });
        }

        lua.push_closure_arg(1);
        lua.insert(1);
        lua.call(args, 0);
    }
    0
}

#[lua_function]
unsafe fn capture_print(lua: State) -> i32 {
    unsafe { capture(lua, Console::Print) }
}

#[lua_function]
unsafe fn capture_msg(lua: State) -> i32 {
    unsafe { capture(lua, Console::Msg) }
}

#[lua_function]
unsafe fn capture_msgn(lua: State) -> i32 {
    unsafe { capture(lua, Console::MsgN) }
}

#[lua_function]
unsafe fn capture_msgc(lua: State) -> i32 {
    unsafe { capture(lua, Console::MsgC) }
}

/// Swaps each console function for a capturing closure. Leaves the original and the closure on
/// the stack, in that order, for `restore_console`.
unsafe fn install_console_capture(lua: State) {
    unsafe {
        for (name, capture) in CONSOLE_FUNCTIONS {
            lua.get_global(name);
            if lua.is_function(-1) {
                lua.push_value(-1);
                lua.push_closure(capture, 1);
                lua.push_value(-1);
                lua.set_global(name);
            } else {
                lua.push_nil();
            }
        }
    }
}

unsafe fn restore_console(lua: State, first: i32) {
    unsafe {
        for (slot, (name, _)) in CONSOLE_FUNCTIONS.into_iter().enumerate() {
            let original = first + 2 * slot as i32;
            let closure = original + 1;
            lua.get_global(name);
            // The chunk may have replaced the function itself, and that replacement should stay.
            let untouched = !lua.is_nil(closure) && lua.raw_equal(-1, closure);
            lua.pop();
            if untouched {
                lua.push_value(original);
                lua.set_global(name);
            }
        }
    }
}

unsafe fn run_lua(lua: State, code: &str) -> JobOutcome {
    unsafe {
        let base = lua.get_top();
        install_console_capture(lua);
        let saved = lua.get_top();

        lua.get_global(lua_string!("debug"));
        if lua.is_table(-1) {
            lua.get_field(-1, lua_string!("traceback"));
            lua.remove(-2);
        }
        let handler = if lua.is_function(-1) { saved + 1 } else { 0 };

        CAPTURED.set(Some(String::new()));

        let result =
            if let Err(err) = lua.load_buffer(code.as_bytes(), lua_string!("=gmod_luarest")) {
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
                let values: Vec<String> = ((saved + 2)..=lua.get_top())
                    .map(|index| to_display_string(lua, index))
                    .collect();
                Ok(values.join("\t"))
            };

        let output = CAPTURED.take().unwrap_or_default();
        restore_console(lua, base + 1);
        lua.set_top(base);
        JobOutcome { result, output }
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
            Event::Job(job) if job.is_cancelled() => {}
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
        let (port, realm) = if lua.is_client() {
            (CLIENT_PORT, "client")
        } else {
            (SERVER_PORT, "server")
        };
        if let Ok(mut bridge) = BRIDGE.lock() {
            *bridge = Some(Bridge::start(port, realm));
        }

        lua.new_table();
        lua.push_string(VERSION);
        lua.set_field(-2, lua_string!("version"));
        lua.push_function(ping);
        lua.set_field(-2, lua_string!("ping"));
        lua.set_global(lua_string!("gmod_luarest"));

        lua.get_global(lua_string!("hook"));
        if lua.is_table(-1) {
            lua.get_field(-1, lua_string!("Add"));
            lua.push_string("Think");
            lua.push_string("gmod_luarest");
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
        lua.set_global(lua_string!("gmod_luarest"));
    }

    0
}
