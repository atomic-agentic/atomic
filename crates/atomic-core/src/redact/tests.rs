// SPDX-License-Identifier: Apache-2.0

use super::{install_panic_hook, keep_panic_hook};

/// Keeping atomic's panic hook puts it in place of any other, a hook that
/// wraps atomic's among them, which then sees no panic.
#[test]
fn a_hook_that_wraps_atomics_is_replaced() {
    crate::testing::run_test_in_own_process(
        "redact::tests::a_hook_that_wraps_atomics_is_replaced_alone",
        &[],
    );
}

#[test]
#[ignore = "sets the process's panic hook: run by a_hook_that_wraps_atomics_is_replaced"]
fn a_hook_that_wraps_atomics_is_replaced_alone() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WRAPPER_SAW: AtomicBool = AtomicBool::new(false);
    install_panic_hook();
    let atomics = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        WRAPPER_SAW.store(true, Ordering::SeqCst);
        atomics(info)
    }));
    keep_panic_hook();
    let _ = std::panic::catch_unwind(|| panic!("a panic after the hook was kept"));
    assert!(
        !WRAPPER_SAW.load(Ordering::SeqCst),
        "the wrapping hook saw the panic"
    );
}
