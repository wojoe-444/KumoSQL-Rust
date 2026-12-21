//! The panic hook the `kumosql` binary installs, in a test binary of its own: a panic hook is global to
//! the process, so these steps run in one test, in order.

use std::panic::catch_unwind;

use kumosql_core::panic_report::{install, take_location, DEBUG_PANIC_VAR};

#[test]
fn the_hook_records_only_a_location_unless_debugging_is_on() {
    // KUMOSQL_DEBUG_PANIC=1: the default hook stays and nothing is recorded
    std::env::set_var(DEBUG_PANIC_VAR, "1");
    install();
    assert!(catch_unwind(|| panic!("SELECT secret FROM t")).is_err());
    assert_eq!(take_location(), None);

    // by default: the location of the panic, never its message
    std::env::remove_var(DEBUG_PANIC_VAR);
    install();
    let line = line!() + 1;
    assert!(catch_unwind(|| panic!("SELECT secret FROM t")).is_err());
    let recorded = take_location().expect("a recorded location");
    assert!(
        recorded.starts_with("kumosql: panic at ")
            && recorded.contains(&format!("panic_hook.rs:{line}:")),
        "{recorded}"
    );
    assert!(!recorded.contains("secret"), "{recorded}");
    assert_eq!(take_location(), None);
    let _ = std::panic::take_hook();
}
