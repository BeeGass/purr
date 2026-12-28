//! The Lua 5.4 C API. Only two text chunks are compiled, the adapter and the
//! administrator's script. Request fields are pushed as values, never evaluated.

use std::ffi::{c_char, c_int, c_void};
use std::ptr::NonNull;

use purr_plugin::Value;

type State = *mut c_void;
type Continuation = unsafe extern "C" fn(State, c_int, isize) -> c_int;

// Debian and Ubuntu ship the versioned shared object with the runtime.
#[cfg_attr(
    target_os = "linux",
    link(name = "liblua5.4.so.0", kind = "dylib", modifiers = "+verbatim")
)]
#[cfg_attr(not(target_os = "linux"), link(name = "lua5.4"))]
unsafe extern "C" {
    fn luaL_newstate() -> State;
    fn luaL_openlibs(state: State);
    fn lua_close(state: State);
    fn luaL_loadbufferx(
        state: State,
        buf: *const c_char,
        len: usize,
        name: *const c_char,
        mode: *const c_char,
    ) -> c_int;
    fn lua_pcallk(
        state: State,
        args: c_int,
        results: c_int,
        error: c_int,
        ctx: isize,
        k: Option<Continuation>,
    ) -> c_int;
    fn lua_checkstack(state: State, count: c_int) -> c_int;
    fn lua_settop(state: State, index: c_int);
    fn lua_pushvalue(state: State, index: c_int);
    fn lua_pushlstring(state: State, value: *const c_char, len: usize) -> *const c_char;
    fn lua_pushboolean(state: State, value: c_int);
    fn lua_pushinteger(state: State, value: i64);
    fn lua_pushnumber(state: State, value: f64);
    fn lua_pushnil(state: State);
    fn lua_createtable(state: State, array: c_int, map: c_int);
    fn lua_rawset(state: State, index: c_int);
    fn lua_tolstring(state: State, index: c_int, len: *mut usize) -> *const c_char;
}

pub(super) struct Lua(NonNull<c_void>);

impl Drop for Lua {
    fn drop(&mut self) {
        // SAFETY: this is the unique owner, and no borrowed Lua objects escape it.
        unsafe { lua_close(self.0.as_ptr()) };
    }
}

impl Lua {
    pub(super) fn new(kind: &str, path: &str, source: &[u8]) -> Result<Self, String> {
        const ADAPTER: &[u8] = include_bytes!("adapter.lua");
        // SAFETY: creates a private state with the standard allocator.
        let state = unsafe { luaL_newstate() };
        let mut lua = Self(NonNull::new(state).ok_or("cannot create Lua state")?);
        // SAFETY: the state is live. The static slice and C strings outlive this call.
        let failed = unsafe {
            luaL_openlibs(state);
            luaL_loadbufferx(
                state,
                ADAPTER.as_ptr().cast(),
                ADAPTER.len(),
                c"adapter".as_ptr(),
                c"t".as_ptr(),
            )
        };
        if failed != 0 {
            return Err(lua.text()?);
        }
        lua.bytes(kind.as_bytes());
        lua.bytes(path.as_bytes());
        lua.bytes(source);
        // SAFETY: the chunk is followed by its three arguments. Its result, the
        // dispatcher, remains at stack index 1 for the lifetime of this state.
        if unsafe { lua_pcallk(state, 3, 1, 0, 0, None) } != 0 {
            return Err(lua.text()?);
        }
        Ok(lua)
    }

    fn bytes(&mut self, bytes: &[u8]) {
        // SAFETY: Lua copies exactly the supplied slice. Stack space is reserved by call().
        unsafe { lua_pushlstring(self.0.as_ptr(), bytes.as_ptr().cast(), bytes.len()) };
    }

    fn text(&self) -> Result<String, String> {
        let mut len = 0;
        // SAFETY: both protected calls leave one result or error object on the stack.
        let bytes = unsafe { lua_tolstring(self.0.as_ptr(), -1, &raw mut len) };
        if bytes.is_null() {
            return Err("Lua returned a non-text result".into());
        }
        // SAFETY: copy this many bytes from the Lua-owned string before changing the stack.
        let slice = unsafe { std::slice::from_raw_parts(bytes.cast::<u8>(), len) };
        std::str::from_utf8(slice)
            .map(str::to_owned)
            .map_err(|e| e.to_string())
    }

    fn push(&mut self, value: &Value) -> Result<(), String> {
        let state = self.0.as_ptr();
        // SAFETY: a table plus its current key and value fit in three stack slots.
        // Each nested call pushes one value and rawset pops a key and its value.
        unsafe {
            if lua_checkstack(state, 3) == 0 {
                return Err("no Lua stack space".into());
            }
            match value {
                Value::Null => lua_pushnil(state),
                Value::Bool(v) => lua_pushboolean(state, i32::from(*v)),
                Value::Int(v) => lua_pushinteger(state, *v),
                Value::Float(v) => lua_pushnumber(state, *v),
                Value::Str(v) => self.bytes(v.as_bytes()),
                Value::Obj(fields) => {
                    lua_createtable(state, 0, fields.len() as i32);
                    for (key, item) in fields {
                        self.bytes(key.as_bytes());
                        self.push(item)?;
                        lua_rawset(state, -3);
                    }
                }
                Value::Arr(items) => {
                    lua_createtable(state, items.len() as i32, 0);
                    for (i, item) in items.iter().enumerate() {
                        lua_pushinteger(state, (i + 1) as i64);
                        self.push(item)?;
                        lua_rawset(state, -3);
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn call(&mut self, question: &Value) -> Result<String, String> {
        let state = self.0.as_ptr();
        // SAFETY: new() kept the dispatcher in slot 1. Discard any previous answer.
        unsafe {
            lua_settop(state, 1);
            lua_pushvalue(state, 1);
        }
        self.push(question)?;
        // SAFETY: the dispatcher copy is followed by the single question.
        let rc = unsafe { lua_pcallk(state, 1, 1, 0, 0, None) };
        let text = self.text()?;
        if rc == 0 { Ok(text) } else { Err(text) }
    }
}
