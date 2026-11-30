// SPDX-License-Identifier: Apache-2.0

//! Codex's terminal client, as bare `atomic` opens it for the person at the
//! project's terminal: attached to the app-server at the project's link
//! (`<state>/app-server.sock`), the address a stock `codex --remote` uses,
//! whichever process serves the project there.

use crate::engine::{self, EngineArgs};
use anyhow::Context;
use atomic_core::codex_client::TerminalClient;
use atomic_core::state::ProjectState;
use std::io::IsTerminal;
use std::path::PathBuf;

/// Whether bare `atomic` opens Codex's terminal client: on Linux and macOS,
/// where the project's app-server is reached at its link, when standard
/// input and standard output are both a terminal. Anywhere else it serves
/// the project with the console and no client, as `atomic serve` does.
pub fn wanted() -> bool {
    // `scripts/controls/bare-client-stdin-terminal.row` and
    // `scripts/controls/bare-client-stdout-terminal.row` switch one half each off.
    cfg!(unix) && std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// What bare `atomic` says on a terminal where it does not open the
/// client: on Windows, where the project's app-server has no link for a
/// client to attach to. `None` elsewhere, and off a terminal.
pub fn not_offered() -> Option<&'static str> {
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    (cfg!(windows) && terminal).then_some(
        "atomic: Codex's terminal client does not open on Windows yet; serving this project \
         with no client",
    )
}

/// The client for the project `state` belongs to: a new session on `model`
/// (Codex's own default when `None`) in the directory atomic was started
/// in, or the project's root when that is outside the project, on the
/// app-server at the project's link. What it records is in the project's
/// private state, and what this process writes to its standard error while
/// it is open is set aside there too.
pub fn for_project(state: &ProjectState, model: Option<&str>) -> anyhow::Result<TerminalClient> {
    let link = state.app_server_link();
    let link = link
        .to_str()
        .with_context(|| format!("{} is not valid Unicode", link.display()))?;
    // The session's directory and model, as the client shows them: the
    // server decides both for itself (a directory outside the project is
    // the project's root there, a model it is not given is the project's),
    // and the client draws what it asked for.
    let mut args = vec!["--cd".into(), session_dir(state).into_os_string()];
    if let Some(model) = model {
        args.extend(["--model".into(), model.into()]);
    }
    Ok(TerminalClient {
        args,
        remote: Some(format!("unix://{link}")),
        codex_home: state.codex_home(),
        records: state.private_dir().join("codex-client"),
        // One of this process's own: a holder's client and an attached one's
        // never share it.
        stderr_log: Some(
            state
                .private_dir()
                .join(format!("terminal-client-{}.log", std::process::id())),
        ),
    })
}

/// Where the person's session works: the directory atomic was started in,
/// when it is in the project, else the project's root.
pub fn session_dir(state: &ProjectState) -> PathBuf {
    let root = state.root();
    match std::env::current_dir().and_then(std::fs::canonicalize) {
        Ok(cwd) if cwd.starts_with(root) => cwd,
        _ => root.to_owned(),
    }
}

/// The model the project's settings name here, as `atomic serve` with no
/// flags resolves it, for a client attached to the process that holds the
/// execution lock: the one its app-server most likely uses. When none can be
/// resolved, Codex's client asks for its own default.
pub fn project_model(state: &ProjectState) -> Option<String> {
    let resolved = engine::settings(state, &EngineArgs::default(), true).ok()?;
    let endpoint = engine::endpoint(
        &resolved,
        false,
        Some("`atomic serve` runs whatever the store's runs need"),
    )
    .ok()?;
    Some(endpoint.model)
}
