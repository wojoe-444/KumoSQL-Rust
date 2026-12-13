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

/// Return an owned result, or null for a null pointer or internal panic. A length over the
/// limit returns the owned `too_large` error response without reading the bytes.
///
/// # Safety
/// For a non-null pointer and a length within the limit, the caller must provide
/// that many consecutive readable bytes, unchanged for the duration of this call.
#[no_mangle]
pub unsafe extern "C" fn kumosql_request(data: *const u8, len: usize) -> *mut Response {
    if data.is_null() {
        return ptr::null_mut();
    }
    catch_unwind(|| {
        let response = if len > kumosql_request_limit() {
            kumosql_protocol::too_large()
        } else {
            // SAFETY: the caller supplies the readable range. The limit is below isize::MAX.
            kumosql_protocol::dispatch(unsafe { std::slice::from_raw_parts(data, len) })
        };
        let bytes = response.to_string().into_bytes();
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

#[cfg(test)]
mod tests {
    use super::*;

    fn text(result: *mut Response) -> String {
        assert!(!result.is_null());
        // SAFETY: `result` is a live response from `kumosql_request`, freed once below.
        let bytes = unsafe {
            std::slice::from_raw_parts(kumosql_response_data(result), kumosql_response_len(result))
        }
        .to_vec();
        unsafe { kumosql_response_free(result) };
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn oversized_length_is_a_too_large_response_like_other_hosts() {
        let byte = 0u8;
        // Only one byte is readable: an oversized length must be rejected before any read.
        let result = unsafe { kumosql_request(&byte, kumosql_request_limit() + 1) };
        assert_eq!(
            text(result),
            r#"{"code":"too_large","status":"error","version":1}"#
        );
        assert!(unsafe { kumosql_request(ptr::null(), 0) }.is_null());
    }
}
