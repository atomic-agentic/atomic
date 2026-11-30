// SPDX-License-Identifier: Apache-2.0

//! Make a private-profile worktree usable by PowerShell's filesystem provider.
//! Codex grants the worktree itself to the restricted token. PowerShell also
//! resolves every parent of its initial location, while cmd.exe can operate on
//! the inherited directory handle without resolving those parents. Grant only
//! traverse and attribute access on the parents; never grant listing, data read,
//! write, or inheritable access to the rest of the operator's profile.
//!
//! Codex's update opens each parent for `MAXIMUM_ALLOWED`, which includes
//! delete access, so another handle on it opened without delete sharing (a
//! process's current directory, for one) refuses it with a sharing violation.
//! A parent that already allows all three principals is left alone, without
//! that open. That holds for a turn whose worktree an earlier turn used: the
//! workspace capability is Codex's per worktree path, so a new worktree's
//! first turn still updates every parent. A sharing violation is retried a
//! few times with backoff, then returned as it was.

use anyhow::{Context, Result, bail};
use codex_windows_sandbox::{
    LocalSid, OFFLINE_USERNAME, ONLINE_USERNAME, ensure_allow_mask_aces_with_inheritance,
    path_mask_allows, resolve_sid, workspace_cap_sid_for_cwd,
};
use std::ffi::c_void;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;
use windows_sys::Win32::Security::NO_INHERITANCE;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_TRAVERSE,
};

pub(crate) fn allow_private_profile_cwd_ancestors(cwd: &Path, codex_home: &Path) -> Result<()> {
    let Some(profile) = std::env::var_os("USERPROFILE") else {
        bail!("USERPROFILE is required for the Windows sandbox worktree");
    };
    let profile =
        dunce::canonicalize(Path::new(&profile)).context("resolve Windows operator profile")?;
    let cwd = dunce::canonicalize(cwd).context("resolve Windows sandbox worktree")?;
    if !cwd.starts_with(&profile) {
        return Ok(());
    }

    // Codex's elevated setup has provisioned these principals and the
    // workspace capability before this function runs. Both account and
    // restricted capability ACL checks must succeed for the shell token.
    let mut offline = resolve_sid(OFFLINE_USERNAME).context("resolve offline sandbox account")?;
    let mut online = resolve_sid(ONLINE_USERNAME).context("resolve online sandbox account")?;
    let workspace = LocalSid::from_string(
        &workspace_cap_sid_for_cwd(codex_home, &cwd)
            .context("resolve Windows sandbox workspace capability")?,
    )?;
    // The buffers own valid Windows SIDs through every ACL call below. Codex's
    // ACL API accepts mutable opaque pointers but only reads these SID bytes.
    let sids = [
        offline.as_mut_ptr().cast::<c_void>(),
        online.as_mut_ptr().cast::<c_void>(),
        workspace.as_ptr(),
    ];

    for ancestor in cwd
        .ancestors()
        .skip(1)
        .take_while(|parent| parent.starts_with(&profile))
    {
        let metadata = std::fs::symlink_metadata(ancestor)
            .with_context(|| format!("inspect Windows sandbox ancestor {}", ancestor.display()))?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            bail!(
                "Windows sandbox ancestor is not an ordinary directory: {}",
                ancestor.display()
            );
        }
        retry_sharing_violation(
            SHARING_ATTEMPTS,
            SHARING_FIRST_WAIT,
            std::thread::sleep,
            || {
                if already_allowed(ancestor, &sids)? {
                    return Ok(());
                }
                // SAFETY: Codex resolved the account SIDs into owned buffers and owns
                // both capability SIDs until this call returns. Every ancestor exists
                // and is an ordinary directory. The helper checks existing ACEs and
                // preserves deny entries; NO_INHERITANCE confines the grant to this
                // directory, so unrelated private children do not gain read access.
                #[allow(unsafe_code)]
                unsafe {
                    ensure_allow_mask_aces_with_inheritance(
                        ancestor,
                        &sids,
                        TRAVERSE,
                        NO_INHERITANCE,
                    )
                }
                .map(|_| ())
            },
        )
        .with_context(|| format!("allow sandbox traversal of {}", ancestor.display()))?;
    }
    Ok(())
}

/// What each parent grants the shell's principals.
const TRAVERSE: u32 = FILE_TRAVERSE | FILE_READ_ATTRIBUTES;

/// How many times one parent's grant is tried while it meets sharing
/// violations, and the wait before the second try, doubled before each
/// further one: 0.1 + 0.2 + 0.4 + 0.8 + 1.6 s at most.
const SHARING_ATTEMPTS: u32 = 6;
const SHARING_FIRST_WAIT: Duration = Duration::from_millis(100);

/// `ERROR_SHARING_VIOLATION`: another handle's share mode refuses the access.
const ERROR_SHARING_VIOLATION: i32 = 32;

/// Whether `path`'s DACL already gives every one of `sids` all of
/// [`TRAVERSE`], by the same test Codex's update makes before it adds an
/// entry: an allow ACE for that SID, inherited or not, that is not
/// inherit-only. Codex's update adds nothing then, so skipping it changes no
/// ACL; any SID without such an ACE (a NULL DACL included) leaves the update
/// to Codex, which is what ran before. Reading the DACL opens `path` for
/// `READ_CONTROL` with every share mode, never for `MAXIMUM_ALLOWED`.
fn already_allowed(path: &Path, sids: &[*mut c_void]) -> Result<bool> {
    for sid in sids {
        if !path_mask_allows(path, std::slice::from_ref(sid), TRAVERSE, true)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Runs `attempt` until it succeeds, fails with anything but a sharing
/// violation, or has been tried `attempts` times; returns its last result,
/// so the error after the last try is the error that try met.
fn retry_sharing_violation(
    attempts: u32,
    first_wait: Duration,
    mut sleep: impl FnMut(Duration),
    mut attempt: impl FnMut() -> Result<()>,
) -> Result<()> {
    let mut wait = first_wait;
    let mut tried = 1;
    loop {
        match attempt() {
            Err(error) if tried < attempts && is_sharing_violation(&error) => {
                sleep(wait);
                wait = wait.saturating_mul(2);
                tried += 1;
            }
            result => return result,
        }
    }
}

/// Whether an operating-system sharing violation caused `error`.
fn is_sharing_violation(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error)
            == Some(ERROR_SHARING_VIOLATION)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn sharing() -> anyhow::Error {
        anyhow::Error::new(std::io::Error::from_raw_os_error(ERROR_SHARING_VIOLATION))
            .context("open ACL target for root-only update (MAXIMUM_ALLOWED)")
    }

    #[test]
    fn a_sharing_violation_is_retried_with_backoff_until_it_clears() {
        let waits = RefCell::new(Vec::new());
        let mut calls = 0;
        let result = retry_sharing_violation(
            6,
            Duration::from_millis(100),
            |wait| waits.borrow_mut().push(wait),
            || {
                calls += 1;
                if calls < 4 { Err(sharing()) } else { Ok(()) }
            },
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(calls, 4);
        assert_eq!(
            *waits.borrow(),
            [100, 200, 400].map(Duration::from_millis).to_vec()
        );
    }

    #[test]
    fn a_lasting_sharing_violation_fails_with_the_last_error_after_the_bound() {
        let mut calls = 0;
        let error = retry_sharing_violation(
            6,
            Duration::ZERO,
            |_| {},
            || {
                calls += 1;
                Err(sharing())
            },
        )
        .expect_err("a violation that never clears fails");
        assert_eq!(calls, 6);
        assert!(is_sharing_violation(&error));
        assert_eq!(
            error.to_string(),
            "open ACL target for root-only update (MAXIMUM_ALLOWED)"
        );
    }

    #[test]
    fn any_other_error_is_returned_at_once() {
        let mut calls = 0;
        let error = retry_sharing_violation(
            6,
            Duration::ZERO,
            |_| panic!("no wait"),
            || {
                calls += 1;
                Err(anyhow::Error::new(std::io::Error::from_raw_os_error(5))
                    .context("access denied"))
            },
        )
        .expect_err("access denied is not retried");
        assert_eq!(calls, 1);
        assert!(!is_sharing_violation(&error));
        assert_eq!(error.to_string(), "access denied");
    }
}
