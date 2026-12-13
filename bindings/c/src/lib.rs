//! ABI v1 uses an opaque result. Only the library allocates and frees its bytes.
use std::panic::catch_unwind;
use std::ptr;

pub struct Response(Vec<u8>);

#[no_mangle]
pub extern "C" fn kumosql_abi_version() -> u32 {
    1
}

#[no_mangle]
pub extern "C" fn kumosql_request_limit() -> usize {
    kumosql_protocol::MAX_REQUEST_BYTES
}

/// Return an owned result or null for an invalid pointer/length pair or internal panic.
///
/// # Safety
/// For a non-null pointer and a length within the limit, the caller must provide
/// that many consecutive readable bytes, unchanged for the duration of this call.
#[no_mangle]
pub unsafe extern "C" fn kumosql_request(data: *const u8, len: usize) -> *mut Response {
    if data.is_null() || len > kumosql_request_limit() {
        return ptr::null_mut();
    }
    catch_unwind(|| {
        // SAFETY: the caller supplies the readable range. The limit is below isize::MAX.
        let request = unsafe { std::slice::from_raw_parts(data, len) };
        let bytes = kumosql_protocol::dispatch(request).to_string().into_bytes();
        Box::into_raw(Box::new(Response(bytes)))
    })
    .unwrap_or(ptr::null_mut())
}

/// Borrow the UTF-8 response, without a trailing NUL.
///
/// # Safety
/// Pass null or a live result from this library. Keep it live until all reads finish.
#[no_mangle]
pub unsafe extern "C" fn kumosql_response_data(result: *const Response) -> *const u8 {
    // SAFETY: the caller guarantees a live immutable result or null.
    unsafe { result.as_ref() }.map_or(ptr::null(), |r| r.0.as_ptr())
}

/// # Safety
/// Pass null or a live result from this library.
#[no_mangle]
pub unsafe extern "C" fn kumosql_response_len(result: *const Response) -> usize {
    // SAFETY: the caller guarantees a live immutable result or null.
    unsafe { result.as_ref() }.map_or(0, |r| r.0.len())
}

/// # Safety
/// Pass null or a live result exactly once, after every reader has finished.
#[no_mangle]
pub unsafe extern "C" fn kumosql_response_free(result: *mut Response) {
    if !result.is_null() {
        // SAFETY: the caller returns exclusive ownership of the original Box.
        drop(unsafe { Box::from_raw(result) });
    }
}
