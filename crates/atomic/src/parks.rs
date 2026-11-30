// SPDX-License-Identifier: Apache-2.0

//! `atomic parks`: list the runs parked on a budget cap, and release one,
//! raising its cap, as the local operator with their credential.
//!
//! The release goes through `atomic_durable::release::release_park`, which
//! checks the credential against the one the operator enrolled, raises the
//! cap, marks the park released and journals who did it, in one transaction.

use anyhow::Context;
use atomic_core::credential;
use atomic_core::state::ProjectState;
use atomic_durable::Durare;
use atomic_durable::release::{self, Raise, ReleaseCommand};
use atomic_durable::usage::Caps;
use clap::{Args, Subcommand};

#[derive(Debug, Subcommand)]
pub enum ParksCommand {
    /// List the parks not yet released.
    List,
    /// Release a park, raising a cap first: the parked turn runs again.
    Release(ReleaseArgs),
}

#[derive(Debug, Args)]
pub struct ReleaseArgs {
    /// The park's id, as `atomic parks list` shows it.
    park: String,
    /// The allowance to raise; by default the one that refused the call.
    #[arg(long)]
    scope: Option<String>,
    /// Raise the token cap to at least this.
    #[arg(long)]
    tokens: Option<i64>,
    /// Raise the active-time cap to at least this many minutes.
    #[arg(long)]
    minutes: Option<f64>,
    /// Raise the dollar cap to at least this.
    #[arg(long)]
    cost_usd: Option<f64>,
    /// A comment to record with the release.
    #[arg(long)]
    comment: Option<String>,
    /// A command id, to send the same release again safely.
    #[arg(long)]
    command_id: Option<String>,
}

/// What `caps` allow, for a person: tokens, active minutes and, when it is
/// capped, dollars.
fn allows(caps: &Caps) -> String {
    let mut said = format!(
        "{} tokens and {} active minutes",
        caps.tokens,
        caps.millis as f64 / 60_000.0
    );
    if let Some(micro) = caps.micro_usd {
        said.push_str(&format!(" and ${:.2}", micro as f64 / 1_000_000.0));
    }
    said
}

/// Why a release was refused before it reached the store: what was asked
/// for, worded for `atomic parks release` and the console alike.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Refused {
    /// An allowance was named with no cap to raise it to.
    #[error(
        "an allowance (--scope, `scope`) names what to raise, and no cap was given: give tokens, \
         minutes or dollars (--tokens, --minutes, --cost-usd; `tokens`, `minutes`, `cost_usd`)"
    )]
    ScopeWithoutCap,
    /// A cap that is no number, below zero or too large.
    #[error("{0} must be a whole number, zero or more")]
    BadAmount(&'static str),
    /// No park of that id.
    #[error("no park {0}; `atomic parks list` lists the runs parked and not yet released")]
    NoSuchPark(String),
    /// A cap to raise, and no allowance named by the park or the request.
    #[error("park {0} names no allowance; say which of its run's to raise (--scope, `scope`)")]
    NoAllowance(String),
}

/// `value`, rounded to a whole number, for the cap `what`: refused when it
/// is not a number, below zero or too large.
fn whole(value: f64, what: &'static str) -> Result<i64, Refused> {
    if !value.is_finite() || value < 0.0 || value > i64::MAX as f64 {
        return Err(Refused::BadAmount(what));
    }
    Ok(value.round() as i64)
}

/// A release of a park, as `atomic parks release` and the console ask for
/// one: the park, the allowance and caps to raise, if any, a comment and a
/// command id.
#[derive(Debug, Default)]
pub(crate) struct Releasing {
    pub park: String,
    pub scope: Option<String>,
    pub tokens: Option<i64>,
    pub minutes: Option<f64>,
    pub cost_usd: Option<f64>,
    pub comment: Option<String>,
    pub command_id: Option<String>,
}

/// Release a park as the local operator, with their enrolled credential,
/// raising a cap first when one is given: the one path `atomic parks
/// release` and the console take. Returns the release and the command id
/// it was sent with, a new one when none was given.
pub(crate) async fn release_as_operator(
    rt: &Durare,
    state: &ProjectState,
    asked: Releasing,
) -> anyhow::Result<(release::Release, String)> {
    let raising = asked.tokens.is_some() || asked.minutes.is_some() || asked.cost_usd.is_some();
    if asked.scope.is_some() && !raising {
        return Err(Refused::ScopeWithoutCap.into());
    }
    if asked.tokens.is_some_and(|t| t < 0) {
        return Err(Refused::BadAmount("tokens (--tokens)").into());
    }
    let caps = Caps {
        tokens: asked.tokens.unwrap_or(0),
        millis: match asked.minutes {
            Some(m) => whole(m * 60_000.0, "minutes (--minutes)")?,
            None => 0,
        },
        micro_usd: match asked.cost_usd {
            Some(d) => Some(whole(d * 1_000_000.0, "dollars (--cost-usd)")?),
            None => None,
        },
    };
    // The park as recorded, released or not, so a repeat of the command
    // raises what the first one did.
    let Some(park) = release::park(rt, &asked.park).await? else {
        return Err(Refused::NoSuchPark(asked.park).into());
    };
    let credential = crate::gates::operator_credential(state)?;
    let raise = if raising {
        let scope = match (&asked.scope, park.scope()) {
            (Some(scope), _) => scope.clone(),
            (None, Some(scope)) => scope.to_owned(),
            (None, None) => return Err(Refused::NoAllowance(asked.park).into()),
        };
        Some(Raise { scope, caps })
    } else {
        None
    };
    let command_id = match asked.command_id {
        Some(id) => id,
        None => format!(
            "cli-{}",
            credential::fresh_secret()?.get(..32).unwrap_or_default()
        ),
    };
    let release = release::release_park(
        rt,
        &credential,
        ReleaseCommand {
            command_id: command_id.clone(),
            park: asked.park,
            raise,
            comment: asked.comment,
        },
    )
    .await?;
    Ok((release, command_id))
}

pub async fn run(command: ParksCommand, state: &ProjectState, json: bool) -> anyhow::Result<()> {
    let database = crate::engine::database(state)?;
    let rt = Durare::open(
        &database,
        None,
        atomic_app::pipeline::LAYOUT_VERSION,
        &crate::engine::store_project(state)?,
    )
    .await
    .with_context(|| format!("open the store at {}", crate::engine::describe(&database)))?;
    match command {
        ParksCommand::List if json => {
            // What a model wrote can be in a park's reason: escaped for the
            // terminal, and still the same JSON.
            let parks = release::waiting(&rt).await?;
            println!("{}", crate::shown::pretty(&parks)?);
            Ok(())
        }
        ParksCommand::List => {
            for park in release::waiting(&rt).await? {
                println!("{}  run {}  {}", park.id, park.run, park.reason);
            }
            Ok(())
        }
        ParksCommand::Release(args) => {
            let (release, command_id) = release_as_operator(
                &rt,
                state,
                Releasing {
                    park: args.park,
                    scope: args.scope,
                    tokens: args.tokens,
                    minutes: args.minutes,
                    cost_usd: args.cost_usd,
                    comment: args.comment,
                    command_id: args.command_id,
                },
            )
            .await?;
            let released = &release.released;
            match &released.raised {
                Some(a) => println!(
                    "{} released by {} ({}); {} now allows {}",
                    released.park.id,
                    released.by,
                    command_id,
                    a.scope,
                    allows(&a.caps)
                ),
                None => println!(
                    "{} released by {} ({})",
                    released.park.id, released.by, command_id
                ),
            }
            if release.raised_nothing {
                atomic_core::log_line!(
                    "warning: the caps given are no higher than {}'s; it was not raised, and the \
                     run may park again",
                    released
                        .raised
                        .as_ref()
                        .map_or("the allowance", |a| a.scope.as_str())
                );
            }
            if let Some(why) = &release.wake_failed {
                atomic_core::redact::Line::new()
                    .plain("warning: the release is recorded, but waking run ")
                    .shown(&released.park.run)
                    .plain(" failed: ")
                    .redacted(why)
                    .plain("; atomic serve or atomic runs resume ")
                    .shown(&released.park.run)
                    .plain(" delivers it")
                    .log();
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::whole;

    #[test]
    fn a_cap_flag_is_a_number_rounded_to_whole_units() {
        assert_eq!(
            whole(1.5 * 60_000.0, "--minutes").expect("a whole number"),
            90_000
        );
        assert_eq!(
            whole(0.0000015 * 1_000_000.0, "--cost-usd").expect("a whole number"),
            2
        );
        assert_eq!(whole(0.4, "--cost-usd").expect("a whole number"), 0);
        for bad in [f64::NAN, f64::INFINITY, -1.0, 1e300] {
            assert!(whole(bad, "--minutes").is_err(), "{bad}");
        }
    }
}
