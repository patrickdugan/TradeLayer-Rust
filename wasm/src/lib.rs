//! Raw-ABI WebAssembly binding of `tradelayer-core`.
//!
//! One JSON request per call, one JSON response: `{"ok":true,...}` or
//! `{"ok":false,"code":"...","message":"..."}`. Operations whose name starts with `pg_` go to the
//! economic [`playground`]; all others go to [`codec`]. The same [`handle`] runs natively in
//! tests and benchmarks and inside the browser or Node. `unsafe` exists only in the pointer glue
//! below; the core crate forbids it.
//!
//! ABI (no imports): exports `tl_alloc(len) -> ptr`, `tl_free(ptr, len)` and
//! `tl_call(req_ptr, req_len) -> ptr`, where the result buffer is `[len: u32 LE][json bytes]`
//! and is released with `tl_free(ptr, 4 + len)`.

pub mod codec;
pub mod json;
pub mod playground;

use json::{quote, Obj, OpError};
use tradelayer_core::client::RpcValue;

/// Requests above this size are refused before parsing.
pub const MAX_REQUEST_BYTES: usize = 16 << 20;

/// Handles one JSON request and returns the JSON response bytes.
pub fn handle(request: &[u8]) -> Vec<u8> {
    match run(request) {
        Ok(body) => body.into_bytes(),
        Err(e) => error_response(&e.code, &e.message),
    }
}

fn error_response(code: &str, message: &str) -> Vec<u8> {
    Obj::new()
        .bool("ok", false)
        .raw("code", quote(code))
        .raw("message", quote(message))
        .build()
        .into_bytes()
}

fn run(request: &[u8]) -> json::Res<String> {
    if request.len() > MAX_REQUEST_BYTES {
        return Err(OpError::bad("request too large"));
    }
    let text = core::str::from_utf8(request).map_err(|_| OpError::bad("request is not UTF-8"))?;
    let req = RpcValue::parse(text).map_err(|_| OpError::bad("request is not JSON"))?;
    let op = json::str_field(&req, "op")?;
    // Each handler returns the members of the success object; `ok` is added here.
    let members = if op.starts_with("pg_") {
        playground::handle(&op, &req)?
    } else {
        codec::handle(&op, &req)?
    };
    Ok(members.with_ok().build())
}

#[cfg(any(target_arch = "wasm32", test))]
fn frame_response(body: &[u8]) -> Option<Vec<u8>> {
    let body_len = u32::try_from(body.len()).ok()?;
    let total = 4usize.checked_add(body.len())?;
    if total > isize::MAX as usize {
        return None;
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&body_len.to_le_bytes());
    out.extend_from_slice(body);
    Some(out)
}

#[cfg(target_arch = "wasm32")]
mod abi {
    /// Allocates `len` bytes for a request and returns the pointer, or null if
    /// `len` exceeds [`crate::MAX_REQUEST_BYTES`].
    #[no_mangle]
    pub extern "C" fn tl_alloc(len: usize) -> *mut u8 {
        if len > crate::MAX_REQUEST_BYTES {
            return core::ptr::null_mut();
        }
        Box::into_raw(vec![0u8; len.max(1)].into_boxed_slice()).cast::<u8>()
    }

    /// Releases a buffer from [`tl_alloc`] or [`tl_call`]. Null or oversized
    /// lengths are ignored.
    ///
    /// # Safety
    /// `ptr` must be null or come from `tl_alloc(len)` or a `tl_call` result of total size `len`.
    #[no_mangle]
    pub unsafe extern "C" fn tl_free(ptr: *mut u8, len: usize) {
        if ptr.is_null() || len > isize::MAX as usize {
            return;
        }
        // SAFETY: `ptr` is non-null, `len.max(1) <= isize::MAX`, and the caller passes a pointer
        // and exact length of a boxed slice allocated here.
        drop(unsafe { Box::from_raw(core::ptr::slice_from_raw_parts_mut(ptr, len.max(1))) });
    }

    /// Runs one request and returns `[len: u32 LE][json]`, or null if framing
    /// overflows.
    ///
    /// # Safety
    /// When `ptr` is non-null and `len <= crate::MAX_REQUEST_BYTES`, `ptr` must
    /// be valid for `len` bytes (a buffer from [`tl_alloc`]).
    #[no_mangle]
    pub unsafe extern "C" fn tl_call(ptr: *const u8, len: usize) -> *mut u8 {
        let body = if ptr.is_null() {
            crate::error_response("BadRequest", "null request pointer")
        } else if len > crate::MAX_REQUEST_BYTES {
            crate::error_response("BadRequest", "request too large")
        } else {
            // SAFETY: `ptr` is non-null, `len <= MAX_REQUEST_BYTES <= isize::MAX`, and the caller
            // guarantees `ptr` is valid for `len` bytes.
            let request = unsafe { core::slice::from_raw_parts(ptr, len) };
            crate::handle(request)
        };
        let Some(out) = crate::frame_response(&body) else {
            return core::ptr::null_mut();
        };
        Box::into_raw(out.into_boxed_slice()).cast::<u8>()
    }
}

#[cfg(test)]
mod tests {
    use super::{error_response, frame_response, handle, MAX_REQUEST_BYTES};

    #[test]
    fn frame_response_prefixes_little_endian_length() {
        let body = error_response("BadRequest", "null request pointer");
        let framed = frame_response(&body).expect("framed response");
        assert_eq!(framed.len(), 4 + body.len());
        let len = u32::from_le_bytes(framed[..4].try_into().unwrap()) as usize;
        assert_eq!(len, body.len());
        assert_eq!(&framed[4..], body.as_slice());
    }

    #[test]
    fn handle_rejects_oversized_request_without_parsing() {
        let oversized = vec![b' '; MAX_REQUEST_BYTES + 1];
        let resp = String::from_utf8(handle(&oversized)).expect("utf8 error response");
        assert!(resp.contains(r#""ok":false"#));
        assert!(resp.contains(r#""code":"BadRequest""#));
        assert!(resp.contains("request too large"));
    }
}
