// SPDX-License-Identifier: Apache-2.0

//! A directory too broad for a session: bare `atomic` and `atomic exec`
//! work in the directory they are started in, or the project's, which their
//! commands may write and read, so neither starts in one that holds far more
//! than a project, nor in atomic's own state (see
//! [`atomic_core::codex::too_broad_to_work_in`]).

use crate::failure::Failure;
use atomic_core::codex::StateGuard;
use std::path::{Path, PathBuf};

/// `dir` resolved, or the refusal of it when it is too broad to work in,
/// as `kind` (`bare` or `exec`) says it, before any state is made for it.
/// `no_manifest` says the session works in a directory that is no
/// project's. The places denied are the user-wide ones every project's
/// guard holds, whichever project.
pub fn refuse(dir: &Path, kind: &str, no_manifest: bool) -> anyhow::Result<PathBuf> {
    // First with no guard, which makes nothing: a directory that is, or
    // holds, the home or the atomic home is refused before the atomic home
    // is made. Then with the guard, which makes the user-wide private
    // places it denies, for the places themselves.
    // `scripts/controls/too-broad-before-guard.row` switches this off.
    let first =
        atomic_core::codex::too_broad_to_work_in(dir, &StateGuard::NoProjectState, no_manifest)?;
    let checked = match first {
        (_, Some(_)) => first,
        _ => {
            let guard =
                StateGuard::deny_state_dir(atomic_core::state::base_dir()?.join("projects"))?;
            atomic_core::codex::too_broad_to_work_in(dir, &guard, no_manifest)?
        }
    };
    match checked {
        (_, Some(why)) => Err(Failure::new(
            &format!("{kind}.too_broad"),
            format!("{} is too broad to work in: {why}", dir.display()),
            "cd into a project directory, or a directory of its own for the session",
        )
        .into()),
        (resolved, None) => Ok(resolved),
    }
}
