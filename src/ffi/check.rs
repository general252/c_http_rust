//! FFI 模块共用的指针 / 长度 / 字符串校验辅助函数。

use std::os::raw::c_char;

/// 将以 NUL 结尾的 `C` 字符串借用为字节。指针必须在调用期间有效
/// （由 ABI 约定保证）。
pub unsafe fn bytes<'a>(ptr: *const c_char) -> Option<&'a [u8]> {
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { std::ffi::CStr::from_ptr(ptr) }.to_bytes())
    }
}

/// 将以 NUL 结尾的 `C` 字符串借用为 UTF-8；当为 NULL 或 UTF-8 无效时为 `None`。
pub unsafe fn text<'a>(ptr: *const c_char) -> Option<&'a str> {
    std::str::from_utf8(unsafe { bytes(ptr) }?).ok()
}

/// `buf == NULL && len == 0` 选择两阶段读取的探测模式。
pub fn is_probe(buf: *const u8, len: usize) -> bool {
    buf.is_null() && len == 0
}

/// NULL 缓冲区配非零长度属于无效参数。
pub fn null_buf_with_len(buf: *const u8, len: usize) -> bool {
    buf.is_null() && len != 0
}

/// 将 `text` 加上结尾的 NUL 写入调用方缓冲区。若缓冲区太小，
/// 所需长度（不含 NUL）会通过 `Err` 返回。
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
