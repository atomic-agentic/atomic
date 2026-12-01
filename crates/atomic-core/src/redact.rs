// SPDX-License-Identifier: Apache-2.0

//! Redaction and safe terminal output from the shared redaction crate.

pub use atomic_redact::redact::{
    Line, Lines, MAX_TEXT, REDACTED, UNREDACTED_PANIC, bounded, excerpt, install_panic_hook,
    is_secret_name, keep_panic_hook, lines_to, log, log_console_link, log_sign_in_address,
    panic_message, stderr_is_terminal, stderr_lines, tail, take_panic_location, text, value,
    write_no_panics_on_this_thread,
};
pub(crate) use atomic_redact::redact::{gives_a_key_twice, reads_as_json};

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) use atomic_redact::redact::sign_in_line;

#[cfg(test)]
mod tests;
