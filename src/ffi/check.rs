//! Pointer / length / string validation helpers shared by the FFI modules.

use std::os::raw::c_char;

/// Borrow a NUL-terminated C string as bytes. The pointer must be valid for the
/// duration of the call (guaranteed by the ABI contract).
pub unsafe fn bytes<'a>(ptr: *const c_char) -> Option<&'a [u8]> {
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { std::ffi::CStr::from_ptr(ptr) }.to_bytes())
    }
}

/// Borrow a NUL-terminated C string as UTF-8; `None` when NULL or invalid UTF-8.
pub unsafe fn text<'a>(ptr: *const c_char) -> Option<&'a str> {
    std::str::from_utf8(unsafe { bytes(ptr) }?).ok()
}

/// `buf == NULL && len == 0` selects the probe mode for two-phase reads.
pub fn is_probe(buf: *const u8, len: usize) -> bool {
    buf.is_null() && len == 0
}

/// A NULL buffer with a non-zero length is an invalid argument.
pub fn null_buf_with_len(buf: *const u8, len: usize) -> bool {
    buf.is_null() && len != 0
}

/// Write `text` plus a trailing NUL into the caller's buffer. On a too-small
/// buffer the required length (without NUL) is returned in `Err`.
pub unsafe fn write_cstr(dst: *mut c_char, dst_len: usize, text: &str) -> Result<(), usize> {
    let needed = text.len();
    if dst.is_null() || dst_len < needed + 1 {
        return Err(needed);
    }
    unsafe {
        std::ptr::copy_nonoverlapping(text.as_ptr(), dst.cast::<u8>(), needed);
        *dst.add(needed) = 0;
    }
    Ok(())
}
