use rusqlite::{
    functions::{Context, FunctionFlags},
    types::{Value, ValueRef},
    Result,
};

/// Pins this shared library into the process.
///
/// SQLite unloads a loadable extension (`dlclose` / `FreeLibrary`) when its
/// last connection closes. Anything the extension registered in process-wide
/// state - the `enc` / `comp` VFSes, which SQLite keeps by pointer - would then
/// point into unmapped memory and the next `load_extension` crashes inside
/// `sqlite3_vfs_find`. Pinning keeps the code and its statics alive.
///
/// Also avoids re-running static initialisation (and re-allocating TLS keys)
/// on every reload.
pub fn pin_self() {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        const FROM_ADDRESS: u32 = 0x4;
        const PIN: u32 = 0x1;
        extern "system" {
            fn GetModuleHandleExW(flags: u32, address: *const u16, module: *mut *mut c_void)
                -> i32;
        }
        let mut module: *mut c_void = std::ptr::null_mut();
        // SAFETY: the address of this function is inside our own module, and
        // `module` is a valid out pointer.
        unsafe {
            GetModuleHandleExW(FROM_ADDRESS | PIN, pin_self as *const u16, &mut module);
        }
    }
    #[cfg(unix)]
    {
        use std::ffi::{c_char, c_int, c_void};
        #[repr(C)]
        struct DlInfo {
            dli_fname: *const c_char,
            dli_fbase: *mut c_void,
            dli_sname: *const c_char,
            dli_saddr: *mut c_void,
        }
        extern "C" {
            fn dladdr(address: *const c_void, info: *mut DlInfo) -> c_int;
            fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        }
        // glibc: RTLD_NOW = 2, RTLD_NODELETE = 0x1000; macOS: RTLD_NOW = 2,
        // RTLD_NODELETE = 0x80.
        #[cfg(target_os = "macos")]
        const FLAGS: c_int = 2 | 0x80;
        #[cfg(not(target_os = "macos"))]
        const FLAGS: c_int = 2 | 0x1000;
        let mut info = DlInfo {
            dli_fname: std::ptr::null(),
            dli_fbase: std::ptr::null_mut(),
            dli_sname: std::ptr::null(),
            dli_saddr: std::ptr::null_mut(),
        };
        // SAFETY: the address belongs to this module and `info` is a valid
        // out pointer; dlopen only reads the returned file name.
        unsafe {
            if dladdr(pin_self as *const c_void, &mut info) != 0 && !info.dli_fname.is_null() {
                dlopen(info.dli_fname, FLAGS);
            }
        }
    }
}

/// An integer from any SQLite value by numeric affinity.
///
/// Virtual tables receive values as the application bound them: Node's
/// `better-sqlite3` binds every JavaScript number as REAL, so a `vec_id` of 4
/// arrives as `4.0`. Text is parsed when it looks numeric, like SQLite's own
/// INTEGER affinity.
pub fn int_like(value: Value) -> Option<i64> {
    match value {
        Value::Integer(i) => Some(i),
        Value::Real(r) if r.is_finite() && r.fract() == 0.0 => Some(r as i64),
        Value::Text(t) => t.trim().parse().ok(),
        _ => None,
    }
}

/// [`int_like`] for a borrowed value (xUpdate's delete argument).
pub fn int_like_ref(value: ValueRef<'_>) -> Option<i64> {
    match value {
        ValueRef::Integer(i) => Some(i),
        ValueRef::Real(r) if r.is_finite() && r.fract() == 0.0 => Some(r as i64),
        ValueRef::Text(t) => std::str::from_utf8(t).ok()?.trim().parse().ok(),
        _ => None,
    }
}

/// Common flags for all deterministic scalar functions.
pub fn flags() -> FunctionFlags {
    FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC
}

pub fn err(msg: &str) -> rusqlite::Error {
    rusqlite::Error::UserFunctionError(Box::new(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        msg.to_string(),
    )))
}

/// TEXT argument, required.
pub fn s(ctx: &Context<'_>, i: usize) -> Result<String> {
    ctx.get::<Option<String>>(i)?
        .ok_or_else(|| err("expected a text argument"))
}

/// TEXT argument, nullable.
#[allow(dead_code)]
pub fn opt_s(ctx: &Context<'_>, i: usize) -> Result<Option<String>> {
    ctx.get(i)
}

/// INTEGER argument, required.
pub fn int(ctx: &Context<'_>, i: usize) -> Result<i64> {
    ctx.get::<Option<i64>>(i)?
        .ok_or_else(|| err("expected an integer argument"))
}

/// REAL (or INTEGER) argument, required.
pub fn num(ctx: &Context<'_>, i: usize) -> Result<f64> {
    ctx.get::<Option<f64>>(i)?
        .ok_or_else(|| err("expected a numeric argument"))
}
