// SPDX-License-Identifier: Apache-2.0

//! A directory too broad for a session with no manifest: bare `atomic` and
//! `atomic exec` outside any project work in the directory they are started
//! in, which its commands may write and read, so neither starts in one
//! that holds far more than a project (see
//! [`atomic_core::codex::too_broad_to_work_in`]).

use crate::failure::Failure;
use atomic_core::codex::StateGuard;
use std::path::Path;

/// Refuse `dir` when it is too broad to work in, as `kind` (`bare` or
/// `exec`) says it, before any state is made for it. The places denied are
/// the user-wide ones every project's guard holds, whichever project.
pub fn refuse(dir: &Path, kind: &str) -> anyhow::Result<()> {
    let guard = StateGuard::deny_state_dir(atomic_core::state::base_dir()?.join("projects"))?;
    match atomic_core::codex::too_broad_to_work_in(dir, &guard)? {
        Some(why) => Err(Failure::new(
            &format!("{kind}.too_broad"),
            format!("{} is too broad to work in: {why}", dir.display()),
            "cd into a project directory, or a directory of its own for the session",
        )
        .into()),
        None => Ok(()),
    }
}
