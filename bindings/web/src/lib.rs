//! Synchronous, single-instance buffers for the JS wrapper. No host imports.
use kumosql_protocol::{dispatch, MAX_REQUEST_BYTES};
use std::cell::RefCell;

thread_local! {
    static INPUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static OUTPUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// JS fills exactly this many bytes before invoking run. The buffer stays owned by Rust.
#[no_mangle]
pub extern "C" fn reserve_input(len: usize) -> *mut u8 {
    if len > MAX_REQUEST_BYTES {
        return std::ptr::null_mut();
    }
    INPUT.with_borrow_mut(|v| {
        v.resize(len, 0);
        v.as_mut_ptr()
    })
}

#[no_mangle]
pub extern "C" fn run() -> usize {
    let response = INPUT.with_borrow(|bytes| dispatch(bytes).to_string().into_bytes());
    OUTPUT.with_borrow_mut(|out| {
        *out = response;
        out.len()
    })
}

#[no_mangle]
pub extern "C" fn response() -> *const u8 {
    OUTPUT.with_borrow(|v| v.as_ptr())
}
